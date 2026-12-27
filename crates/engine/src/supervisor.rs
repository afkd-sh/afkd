//! The service supervisor and the shutdown state machine (ADR-0005).
//!
//! ```text
//! Running ──1st interrupt──▶ Graceful ──2nd interrupt──▶ Forced
//! ```
//!
//! Graceful stops the services in run-time bands, slowest first ([`crate::quit`]),
//! letting each in-flight run finish; Forced kills every process group. The engine
//! reports the outcome and the binary maps it to an exit code.

use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;

use afkd_lang::instance_family;

use crate::active_runs::ActiveRuns;
use crate::clock::Clock;
use crate::context::{RunContext, RunToken};
use crate::control::{
    control_channel, fans_out, AckSender, AckWaiter, ControlHandle, ControlRequest, ControlScope,
    ControlSender, LifecycleOutcome, Roster, ServiceControl, QUIT_REFUSAL,
};
use crate::duejournal::DueJournal;
use crate::interrupt::{Interrupt, SignalSource};
use crate::log::{LogSink, LogStream};
use crate::payload::Payload;
use crate::process::ProcessGroups;
use crate::queue::{Lane, QueuedRunner};
use crate::quit::{family_key, typical, Member, NoRunTimes, QuitOrder, RunTimes};
use crate::recover::recovered;
use crate::report::{NoopReporter, ReportHandle, Reporter};
use crate::run::{InFlight, InFlightHold, Retire};
use crate::signal::Signal;
use crate::step::{Body, RunFacts, RunVerdict, StepsRunner};
use crate::sync::StopToken;
use crate::trace::TraceHandle;
use crate::trigger::{DriveOutcome, Trigger};

/// One service the supervisor drives: a trigger loop, its runner and clock, and the
/// once-per-lifetime `init`/`cleanup` bodies bracketing the drive. `Clone` so the wiring
/// can keep a recipe map for a cold reload.
#[derive(Clone)]
pub struct SupervisedService {
    /// A label for the service (used to name its thread).
    pub name: String,
    /// The configuration the name is declared under ([`afkd_lang::Service::configuration`]),
    /// stamped onto every run so `self` and the names a run uses resolve within it; `None`
    /// for a daemon running its own files.
    pub configuration: Option<String>,
    /// Whether the service arms at process boot; `false` parks it `Stopped` without running
    /// `init`. Boot-only: a control `Start` always arms.
    pub autostart: bool,
    /// Whether the first faulted run stops the service, by the same route `afkd_stop self`
    /// takes. Rides the retained runner, so a re-armed service keeps the policy.
    pub stop_on_error: bool,
    /// Whether the service keeps every run's record (`keep_runs Always`); a graceful quit
    /// reads it to choose where the service's typical run time comes from.
    pub keeps_runs: bool,
    /// The trigger owning when this service runs; shared so a re-arm reuses it.
    pub trigger: Arc<dyn Trigger + Send + Sync>,
    /// The step runner the trigger runs each cycle, which also runs `init`/`cleanup`.
    /// `Sync` so a fan-out trigger can share it across its unit threads.
    pub runner: Arc<dyn StepsRunner + Send + Sync>,
    /// The clock the trigger waits on.
    pub clock: Arc<dyn Clock + Send + Sync>,
    /// The `init` body, run once before the trigger arms; empty is an immediate success.
    pub init: Body,
    /// The `cleanup` body, run once on every exit path, including a faulted or panicking
    /// `init` or run.
    pub cleanup: Body,
    /// The `on_fail` body of a compiled-in kind, run once after each run that faults, in
    /// that run's own kept directory; empty when the service writes none, and for a plugin
    /// kind, whose spine runs it.
    pub on_fail: Body,
    /// The base context `init`/`cleanup` derive their per-run context from; the supervisor
    /// stamps this loop's [`StopToken`] onto it so `cleanup`'s waits end early on a drain.
    pub lifecycle_base: RunContext,
    /// The host-readiness requirements this service's constructs declared at build time,
    /// read only by `doctor`; the supervisor ignores them.
    pub host_requirements: Vec<crate::readiness::HostRequirement>,
    /// Where this service's `init`/`cleanup`-fault diagnostics go, so an interactive
    /// front-end can keep them off the alternate screen.
    pub sink: Arc<dyn LogSink>,
    /// The service's trace observer handle, stamped onto every run and lifecycle context.
    pub trace: TraceHandle,
    /// The cross-service lane this service's runs go through (`queue NAME`), already
    /// resolved by the wiring. `init`/`cleanup` do not take it. The lane's slot is shared
    /// with every service on it; the level beside it is this service's own priority.
    pub queue: Option<Lane>,
}

impl std::fmt::Debug for SupervisedService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SupervisedService")
            .field("name", &self.name)
            .field("configuration", &self.configuration)
            .field("autostart", &self.autostart)
            .field("stop_on_error", &self.stop_on_error)
            .field("keeps_runs", &self.keeps_runs)
            .field("init", &self.init)
            .field("cleanup", &self.cleanup)
            .field("on_fail", &self.on_fail)
            .field("lifecycle_base", &self.lifecycle_base)
            .field("host_requirements", &self.host_requirements)
            .field("trace", &self.trace)
            .field("queue", &self.queue)
            .finish_non_exhaustive()
    }
}

/// How a supervised run wound down — the binary maps this to an exit code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shutdown {
    /// First interrupt only: every loop drained and joined cleanly (exit 0).
    Graceful,
    /// Second interrupt during the drain: process groups were killed and the
    /// binary should exit 130. The engine reports the **intent**, not the exit.
    Forced,
}

/// A [`StepsRunner`] decorator that stamps the service's per-run seams (report, control,
/// identity, log sink, trace) onto every run and lifecycle context and emits the
/// run-boundary events. Stamped here rather than on the retained spec's
/// `lifecycle_base` because a run's context is owned by the trigger, not the spec.
pub struct ReportingRunner {
    inner: Arc<dyn StepsRunner + Send + Sync>,
    handle: ReportHandle,
    /// The service's log sink, stamped as [`RunContext::log`] so a per-run diagnostic lands
    /// in the service's scrollback.
    sink: Arc<dyn LogSink>,
    /// The supervisor's own control sender, so a step can reach `dispatch_control`.
    control: ControlHandle,
    /// The service's name, stamped as [`RunContext::service`] so a step can resolve `self`.
    service: String,
    /// The configuration the service's name is declared under, stamped as
    /// [`RunContext::configuration`].
    configuration: Option<String>,
    /// The service's trace observer handle.
    trace: TraceHandle,
    /// When set, the first faulted run enqueues a [`ServiceControl::Stop`] for this
    /// service. Held here because every run of every trigger kind funnels through this
    /// wrapper's run bracket, while `init`/`cleanup` take `run_body`, which has no fault arm.
    stop_on_error: bool,
    /// The arm's in-flight latch: every run holds it, so a reload's restart waits for the
    /// run to end. Shared with the retained spec, which retires and re-arms it.
    in_flight: Arc<InFlight>,
    /// The service's `on_fail` body, run once after each run that faults, before the
    /// `stop_on_error` stop is enqueued; empty when none is written.
    on_fail: Body,
}

impl std::fmt::Debug for ReportingRunner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReportingRunner")
            .field("handle", &self.handle)
            .field("control", &self.control)
            .field("service", &self.service)
            .field("configuration", &self.configuration)
            .field("trace", &self.trace)
            .field("stop_on_error", &self.stop_on_error)
            .field("on_fail", &self.on_fail)
            .field("in_flight", &self.in_flight)
            .finish_non_exhaustive()
    }
}

impl ReportingRunner {
    /// Wraps `inner`, binding the service's report handle, log sink, the supervisor's control
    /// handle, the service name and the configuration it is declared under onto every run. Its
    /// runs hold a latch of their own until [`with_in_flight`](Self::with_in_flight) shares
    /// the spec's.
    #[expect(
        clippy::too_many_arguments,
        reason = "one argument per seam the runner stamps on every run"
    )]
    pub fn new(
        inner: Arc<dyn StepsRunner + Send + Sync>,
        handle: ReportHandle,
        sink: Arc<dyn LogSink>,
        control: ControlHandle,
        service: String,
        configuration: Option<String>,
        trace: TraceHandle,
        stop_on_error: bool,
    ) -> Self {
        let in_flight = Arc::new(InFlight::new(handle.clone()));
        Self {
            inner,
            handle,
            sink,
            control,
            service,
            configuration,
            trace,
            stop_on_error,
            in_flight,
            on_fail: Body::default(),
        }
    }

    /// Runs `on_fail` once after each run that faults, in that run's own directory.
    #[must_use]
    pub fn with_on_fail(mut self, on_fail: Body) -> Self {
        self.on_fail = on_fail;
        self
    }

    /// Holds `in_flight` for every run, the latch the retained spec retires.
    #[must_use]
    pub fn with_in_flight(mut self, in_flight: Arc<InFlight>) -> Self {
        self.in_flight = in_flight;
        self
    }

    /// Derives the per-run context from `base` by stamping every service-bound seam onto it;
    /// shared by both injection sites so they cannot drift.
    fn stamp(&self, base: &RunContext) -> RunContext {
        RunContext {
            report: self.handle.clone(),
            trace: self.trace.clone(),
            log: Arc::clone(&self.sink),
            control: self.control.clone(),
            service: Some(self.service.clone()),
            configuration: self.configuration.clone(),
            ..base.clone()
        }
    }

    /// The run bracket both entries share. `parks` is the trigger's verdict, handed down to
    /// the innermost runner, which takes it before it records the run's end; a run it parks
    /// is reported as parked, not failed, and never stops a `stop_on_error` service. A run a
    /// stop cut while it waited for a lane or a lock is reported as stopped, the same way: it
    /// runs no `on_fail` and sends no `stop_on_error` stop, for it is no fault.
    fn bracket(&self, base: &RunContext, parks: &dyn Fn(&RunFacts) -> bool) -> RunFacts {
        // The run is in flight for its whole bracket. A reload's restart that already wound
        // the arm refuses it, so nothing starts on a recipe that is going.
        let Some(_hold) = self.in_flight.enter() else {
            return RunFacts::none();
        };
        // Every run, through either entry, funnels through this one bracket, so the completion
        // event is emitted exactly once.
        let base = self.stamp(base);
        self.handle.run_started();
        // Name the item a tracker's run claimed, for a front-end that shows what it works on.
        if let Some(Payload::Item(item)) = &base.payload {
            self.handle.run_item(item);
        }
        // A raw `Instant`, not the `Clock` seam: the runner holds no clock and the span never
        // reaches the deterministic model fold.
        let started = std::time::Instant::now();
        let facts = self.inner.run_once_settled(&base, parks);
        let elapsed = started.elapsed();
        // The inner runner leaves `duration` at zero; this is the authoritative span, which
        // the `on_fail` hook's outcome carries too.
        let facts = facts.with_duration(elapsed);
        // Name the run dir before its end, so a front-end can point a failure at the run.
        if let Some(run) = &facts.run_id {
            self.handle.run_named(run);
        }
        match (facts.verdict(), &facts.outcome) {
            (RunVerdict::Parked, _) => self.handle.run_parked(elapsed),
            (RunVerdict::Stopped, _) => self.handle.run_stopped(elapsed),
            (RunVerdict::Failed, Signal::Fault(reason)) => {
                self.handle.run_failed(reason, elapsed);
                self.run_on_fail(&base, &facts);
                if self.stop_on_error {
                    // Enqueue, never re-enter: the drive loop sees the stop at its next
                    // boundary, so the in-flight run is never cut short. A second `Stop` is a
                    // dispatch no-op.
                    fault_line(
                        self.sink.as_ref(),
                        &self.service,
                        &format!("stopped after a faulted run: {reason}"),
                    );
                    self.control
                        .send(ServiceControl::Stop(self.service.clone()));
                }
            }
            _ => self.handle.run_ok(elapsed),
        }
        facts
    }

    /// Runs the service's `on_fail` once for a run that faulted: in that run's own kept
    /// directory and under its token's `-on_fail`, passed the run and its outcome alone.
    /// A fault in it is logged once and goes no further, so `on_fail` never runs again.
    fn run_on_fail(&self, base: &RunContext, facts: &RunFacts) {
        if self.on_fail.is_empty() {
            return;
        }
        let mut hook = base.clone();
        let run_id = facts.run_id.as_deref();
        hook.scratch_dir =
            run_id.map_or_else(|| base.scratch_dir.clone(), |id| base.scratch_dir.join(id));
        hook.run_token = RunToken::new(format!(
            "{}-on_fail",
            run_id.unwrap_or(base.run_token.as_str())
        ));
        if let Signal::Fault(reason) = self.inner.run_hook(&hook.after_fault(facts), &self.on_fail)
        {
            fault_line(
                self.sink.as_ref(),
                &self.service,
                &format!("on_fail failed: {reason}"),
            );
        }
    }
}

impl StepsRunner for ReportingRunner {
    fn run_once(&self, base: &RunContext) -> Signal {
        self.run_once_facts(base).outcome
    }

    fn run_once_facts(&self, base: &RunContext) -> RunFacts {
        self.bracket(base, &|_| false)
    }

    fn run_once_settled(&self, base: &RunContext, parks: &dyn Fn(&RunFacts) -> bool) -> RunFacts {
        self.bracket(base, parks)
    }

    fn run_body(&self, base: &RunContext, body: &Body) -> Signal {
        // `init`/`cleanup` are not runs: stamp the seams but emit no run-boundary events.
        let base = self.stamp(base);
        self.inner.run_body(&base, body)
    }

    fn run_hook(&self, base: &RunContext, body: &Body) -> Signal {
        let base = self.stamp(base);
        self.inner.run_hook(&base, body)
    }

    fn hold(&self) -> Option<InFlightHold> {
        self.in_flight.enter()
    }
}

/// The retained recipe for one service (ADR-0026): what the supervisor keeps so a stopped
/// service can be re-armed on a fresh thread rather than rebuilt.
struct RetainedSpec {
    name: String,
    keeps_runs: bool,
    trigger: Arc<dyn Trigger + Send + Sync>,
    /// Already wrapped in the [`ReportingRunner`], and in a [`QueuedRunner`] outside that
    /// when the service names a `queue`, so a run takes the lane before it is bracketed.
    runner: Arc<dyn StepsRunner + Send + Sync>,
    clock: Arc<dyn Clock + Send + Sync>,
    init: Body,
    cleanup: Body,
    lifecycle_base: RunContext,
    report: ReportHandle,
    /// Where this service's `init`/`cleanup`-fault diagnostics go.
    sink: Arc<dyn LogSink>,
    /// The supervisor's own control sender, so a (re-)arm's thread can post its
    /// [`Crashed`](ServiceControl::Crashed) notice when `init` or the trigger loop faults.
    control: ControlSender,
    /// Whether this arm has a run in flight, held by the runner and a claim-bearing beat;
    /// an [`Adopt`](ServiceControl::Adopt) retires the arm through it.
    in_flight: Arc<InFlight>,
}

impl RetainedSpec {
    /// Arms (or re-arms) the service on a fresh thread with a fresh [`StopToken`]: runs `init`,
    /// drives the trigger, runs `cleanup`. First boot and a control `Start` both come here.
    ///
    /// `started` is a waiter the new thread resolves [`Completed`](LifecycleOutcome::Completed)
    /// once `init` has returned, whether it ended well or not; `None` for an arm nobody waits
    /// on. If the thread dies first, the handle's drop resolves it `Undelivered`.
    fn arm(self: &Arc<Self>, started: Option<AckSender>) -> (thread::JoinHandle<()>, StopToken) {
        self.in_flight.arm();
        let stop = StopToken::new();
        let thread_stop = stop.clone();
        let spec = Arc::clone(self);
        let handle = thread::Builder::new()
            .name(spec.name.clone())
            .stack_size(crate::eval::RUN_STACK)
            .spawn(move || {
                run_service_lifecycle(
                    &spec.name,
                    &*spec.trigger,
                    &*spec.runner,
                    &*spec.clock,
                    &thread_stop,
                    &spec.init,
                    &spec.cleanup,
                    &spec.lifecycle_base,
                    &spec.report,
                    spec.sink.as_ref(),
                    &spec.control,
                    started,
                );
            })
            // A supervision thread that cannot spawn is unrecoverable; `expect` is denied
            // crate-wide, so `panic!` carries the error.
            .unwrap_or_else(|e| panic!("failed to spawn service thread: {e}"));
        (handle, stop)
    }
}

/// One retained service's live control state.
///
/// A control `Stop` hands the join to a short-lived joiner thread, so the select loop is
/// never blocked on `handle.join()` and a global interrupt still escalates while a
/// service is `Stopping`. The joiner's [`Event::Stopped`] ends the transitional states.
enum ServiceState {
    /// Armed: driving on `handle`, drained by flipping `stop`.
    Running {
        stop: StopToken,
        handle: thread::JoinHandle<()>,
    },
    /// A control `Stop` is in flight: its token is wound down and a joiner owns the join.
    /// A racing `Start` is refused because the old thread's `cleanup` has not finished.
    ///
    /// `acks` are the waiters resolved on the terminal edge; a second `Stop` joins them.
    /// The state is unbounded: abandoning a live thread and claiming `Stopped` is worse than
    /// waiting, and only `TimeoutStopSec` bounds an external stop. `stop` is kept so a
    /// [`Force`](ServiceControl::Force) can cancel the in-flight run.
    Stopping {
        acks: Vec<AckSender>,
        stop: StopToken,
    },
    /// A control `Restart` is in flight: as `Stopping`, except the terminal
    /// [`Event::Stopped`] re-arms the service. A `Stop` or a drain landing here downgrades it
    /// to `Stopping` (parking is the safe outcome, and a quit never re-arms a service it is
    /// stopping); a second `Restart` joins its `acks`.
    ///
    /// A reload's [`Adopt`](ServiceControl::Adopt) restart may still wait here for its run
    /// in flight to end, `stop` not yet wound. A `Stop`, a quit and an operator `Restart`
    /// will not wait, so they cut it ([`cut_deferred`]); an `Orphan` parks it after the run.
    Restarting {
        acks: Vec<AckSender>,
        stop: StopToken,
    },
    /// This arm's thread crashed, its `init` or its trigger loop faulted or panicked, and
    /// announced it: its join is off-loaded as `Stopping`'s is, and the terminal
    /// [`Event::Stopped`] parks it `Stopped` while re-announcing `reason` as `service_crashed`,
    /// not `service_paused`. That edge is what folds a front-end's optimistic `Starting` badge
    /// left by a `Start` that raced the crash. Its token is never flipped, so the `cleanup`
    /// after the fault runs uninterrupted.
    Crashing { reason: String },
    /// Stopped via control: the thread has been joined; re-`Start` re-arms it.
    Stopped,
    /// Force-abandoned ([`Force`](ServiceControl::Force)): the supervisor stopped waiting on
    /// the join and settled the service now; the thread is leaked until it exits. A re-`Start`
    /// is refused, because a zombie poller may still hold the trigger's board claim. The
    /// joiner survives the abandon, so the thread's late [`Event::Stopped`] is reclaimed by
    /// [`finish_stop`] and parks the service `Stopped`, lifting the poison.
    Abandoned,
}

/// The poison message a force-abandoned service carries, shown as the `Crashed` reason.
pub(crate) const FORCE_ABANDON_REASON: &str =
    "force-stopped; thread abandoned — it reclaims once the thread finishes (the fix is bounding the trigger I/O)";

/// One supervised service the run loop owns: its retained recipe paired with its live
/// control [`ServiceState`], so one name-keyed map is the single source of truth.
struct Service {
    /// afkd parked this service itself, so its durable due record must be forgotten once its
    /// thread has joined: a `Stop` landing mid-run is followed by the trigger's post-run
    /// `set_due_in`, which would undo a dispatch-time clear. Never set by a drain, so a
    /// graceful shutdown clears nothing.
    forget_due_on_settle: bool,
    /// A reload removed this service's definition while it ran
    /// ([`Orphan`](ServiceControl::Orphan)), so it is never re-armed: a `Restart` is
    /// dispatched as a `Stop` and a recipe-less `Start` is a no-op. Never set on a
    /// `Restarting` entry: an `Orphan` caught there parks it, after its run when a reload's
    /// restart was waiting on one, and an orphan's `Restart` is a stop. A `Restage`, an
    /// `Adopt`, an `Insert` onto the parked entry or a `Start` carrying a recipe lifts it.
    orphan: bool,
    /// The generation the armed thread is actually driving, and so the
    /// [`RunGate`](crate::run::RunGate) it is parked on. Never swapped under a live thread.
    spec: Arc<RetainedSpec>,
    /// The next recipe, parked beside the live one by a [`Restage`](ServiceControl::Restage)
    /// and adopted only by the next [`rearm`], so its `init` never runs before a `Restart`.
    staged: Option<Arc<RetainedSpec>>,
    state: ServiceState,
}

/// Spawns and supervises a set of [`SupervisedService`]s.
pub struct Supervisor {
    services: Vec<SupervisedService>,
    /// The observer every service's runner and lifecycle is decorated with.
    reporter: Arc<dyn Reporter>,
    /// The front-end's control receiver; `None` under headless `run`. [`Supervisor::run`]
    /// also mints an internal channel of its own, seeded onto every run context, so a
    /// lifecycle step reaches the same dispatch headless.
    control: Option<mpsc::Receiver<ControlRequest>>,
    /// The service → active-run-token registry `Force` reads to kill a wedged service's
    /// child group; must be the same `Arc` the runners register into.
    active_runs: Arc<ActiveRuns>,
    /// The durable next-due journal the stop edge clears through. The supervisor only ever
    /// forgets a record, for a service afkd parked itself, so a `Start` begins a fresh period
    /// while afkd merely being down leaves every record standing.
    due: Option<Arc<dyn DueJournal>>,
    /// Where a graceful quit reads the run times it orders the services by.
    run_times: Arc<dyn RunTimes>,
}

impl std::fmt::Debug for Supervisor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Supervisor")
            .field("services", &self.services)
            .field("control", &self.control)
            .field("active_runs", &self.active_runs)
            .finish_non_exhaustive()
    }
}

/// The one event the `run` select loop blocks on. Interrupts and control commands
/// arrive on independent forwarder threads, so neither path can block the other.
enum Event {
    /// An interrupt: either kind begins the quit; only a second [`Interrupt::Signal`] forces it.
    Interrupt(Interrupt),
    /// A control command from the front-end or a lifecycle step.
    Control(ControlRequest),
    /// An off-loaded joiner finished joining the named service's thread, from a control
    /// `Stop` or the drain. The settle is reported only now, after `cleanup` has finished.
    Stopped(String),
    /// The terminal of a drain with nothing left to join, posted by a spawned barrier
    /// through the channel so a racing second interrupt can still escalate to `kill_all`.
    Drained,
}

impl Supervisor {
    /// Builds a supervisor over `services` with the no-op reporter and no control channel.
    #[must_use]
    pub fn new(services: Vec<SupervisedService>) -> Self {
        Self {
            services,
            reporter: Arc::new(NoopReporter),
            control: None,
            active_runs: ActiveRuns::new(),
            due: None,
            run_times: Arc::new(NoRunTimes),
        }
    }

    /// Attaches `reporter` as the observer every service is decorated with.
    #[must_use]
    pub fn with_reporter(mut self, reporter: Arc<dyn Reporter>) -> Self {
        self.reporter = reporter;
        self
    }

    /// Attaches the front-end's control receiver; the internal channel is unaffected.
    #[must_use]
    pub fn with_control(mut self, control: Option<mpsc::Receiver<ControlRequest>>) -> Self {
        self.control = control;
        self
    }

    /// Attaches the shared service → active-run-token registry `Force` kills through; it must
    /// be the same `Arc` every `ServiceRunner` registers into.
    #[must_use]
    pub fn with_active_runs(mut self, active_runs: Arc<ActiveRuns>) -> Self {
        self.active_runs = active_runs;
        self
    }

    /// Attaches the durable next-due journal the stop edge clears through, the same one the
    /// triggers' `DueTracker`s are bound to.
    #[must_use]
    pub fn with_due_journal(mut self, due: Option<Arc<dyn DueJournal>>) -> Self {
        self.due = due;
        self
    }

    /// Attaches the run times a graceful quit orders the services by.
    #[must_use]
    pub fn with_run_times(mut self, run_times: Arc<dyn RunTimes>) -> Self {
        self.run_times = run_times;
        self
    }

    /// Runs every service until shutdown, returning the shutdown outcome.
    ///
    /// The main loop selects over interrupts, control commands and per-service stops. The
    /// first interrupt begins the band-by-band drain; a second [`Interrupt::Signal`] forces
    /// it. `notify` carries the user-facing shutdown and drain lines, keeping the engine
    /// free of direct I/O.
    pub fn run(
        self,
        signals: &Arc<dyn SignalSource + Send + Sync>,
        groups: &dyn ProcessGroups,
        notify: &dyn Fn(&str),
    ) -> Shutdown {
        // The single select channel every forwarder and joiner sends onto.
        let (tx, rx) = mpsc::channel::<Event>();

        // The supervisor's own control channel, minted here because a `Sender` cannot be
        // recovered from the front-end's `Receiver`. It lives for the whole run; when `run`
        // returns, every clone drops and its forwarder exits.
        let (self_tx, self_rx) = control_channel();

        // The names the table holds, which every run's handle judges a name against.
        let roster = Roster::default();
        let due = self.due.as_deref();
        let mut services = arm_all(self.services, &self.reporter, &self_tx, &roster, due);

        spawn_forwarders(&tx, signals, self.control, self_rx);

        // Phase 1, running: dispatch control until the first interrupt.
        let cx = Dispatch {
            tx: &tx,
            reporter: &self.reporter,
            control: &self_tx,
            roster: &roster,
            groups,
            active_runs: &self.active_runs,
            due,
        };
        if run_until_interrupt(&rx, &mut services, &cx).is_none() {
            // Cannot happen while a forwarder holds a sender.
            return Shutdown::Graceful;
        }

        notify(
            "Interrupt received: stopping after current work. \
             Press interrupt again to force quit.",
        );
        // Announced at the one edge every interrupt crosses, so `afk top` reads `Quitting`
        // for every drain, not only an `afkd_quit` one.
        self.reporter.draining();

        // Phase 2, drain: stop the services band by band, racing a second interrupt.
        drain_or_force(&rx, &mut services, &cx, self.run_times.as_ref(), notify)
    }
}

/// Builds the run's single service table. An `autostart false` service is seeded parked
/// `Stopped` with no due record, so its first `Start` anchors a fresh period.
///
/// Every name goes on `roster` before any service is armed: a service armed early can run
/// while later ones are still being armed, and its run must already find each of them, as
/// a command it sends is dispatched only once the whole table is built.
fn arm_all(
    services: Vec<SupervisedService>,
    reporter: &Arc<dyn Reporter>,
    control: &ControlSender,
    roster: &Roster,
    due: Option<&dyn DueJournal>,
) -> HashMap<String, Service> {
    for service in &services {
        roster.insert(service.name.clone());
    }
    let mut table: HashMap<String, Service> = HashMap::new();
    for service in services {
        let name = service.name.clone();
        let autostart = service.autostart;
        let spec = build_retained(service, reporter, control, roster);
        let state = if autostart {
            let (handle, stop) = spec.arm(None);
            ServiceState::Running { stop, handle }
        } else {
            // Announce the parked state so a front-end settles the card `Starting → Stopped`.
            spec.report.service_paused(true);
            // Parked by afkd, not missed by it: forget any record a previous run left.
            clear_due(due, &spec.name);
            ServiceState::Stopped
        };
        table.insert(
            name,
            Service {
                forget_due_on_settle: false,
                orphan: false,
                spec,
                staged: None,
                state,
            },
        );
    }
    table
}

/// Forgets `name`'s durable next-due record, if a journal is attached.
fn clear_due(due: Option<&dyn DueJournal>, name: &str) {
    if let Some(due) = due {
        due.clear(name);
    }
}

/// Wraps one recipe into a retained spec: binds the observer to the service's name and wraps
/// the runner in the [`ReportingRunner`], whose runs judge a name against `roster`. The single
/// home for spec construction, so a reload-inserted service is seeded exactly like a
/// boot-armed one.
fn build_retained(
    service: SupervisedService,
    reporter: &Arc<dyn Reporter>,
    control: &ControlSender,
    roster: &Roster,
) -> Arc<RetainedSpec> {
    #[expect(
        clippy::unneeded_field_pattern,
        reason = "the destructure is exhaustive, so a new field does not build until it is handled"
    )]
    let SupervisedService {
        name,
        configuration,
        autostart: _,
        stop_on_error,
        keeps_runs,
        trigger,
        runner,
        clock,
        init,
        cleanup,
        on_fail,
        lifecycle_base,
        host_requirements: _,
        sink,
        trace,
        queue,
    } = service;
    // The sink is cloned because the spec also keeps it for the init/cleanup-fault path.
    let report = ReportHandle::new(Arc::clone(reporter), name.clone());
    let in_flight = Arc::new(InFlight::new(report.clone()));
    let runner: Arc<dyn StepsRunner + Send + Sync> = Arc::new(
        ReportingRunner::new(
            runner,
            report.clone(),
            Arc::clone(&sink),
            ControlHandle::new(control.clone(), roster.clone()),
            name.clone(),
            configuration,
            trace,
            stop_on_error,
        )
        .with_in_flight(Arc::clone(&in_flight))
        .with_on_fail(on_fail),
    );
    // The lane gates runs outside the reporter wrap, and that order matters: the wait is
    // announced before the run, the run span measures body time only, and a wait the stop
    // cuts short emits no run bracket. The decorator carries its own `report` because the
    // context it is handed has not been stamped yet.
    let runner = match queue {
        Some(lane) => Arc::new(QueuedRunner::new(runner, lane, report.clone()))
            as Arc<dyn StepsRunner + Send + Sync>,
        None => runner,
    };
    Arc::new(RetainedSpec {
        name,
        keeps_runs,
        trigger,
        runner,
        clock,
        init,
        cleanup,
        lifecycle_base,
        report,
        sink,
        control: control.clone(),
        in_flight,
    })
}

/// Spawns the interrupt forwarder, the front-end control forwarder (when attached) and
/// the internal control forwarder, each on its own thread so no path blocks another.
///
/// The interrupt forwarder is detached and parks until process exit: there is one
/// [`Supervisor::run`] per process, so no signal source is reused across runs. The
/// control forwarders exit once every sender has dropped.
fn spawn_forwarders(
    tx: &mpsc::Sender<Event>,
    signals: &Arc<dyn SignalSource + Send + Sync>,
    control: Option<mpsc::Receiver<ControlRequest>>,
    internal: mpsc::Receiver<ControlRequest>,
) {
    // Detached for the process's single run.
    let interrupt_tx = tx.clone();
    let interrupt_signals = Arc::clone(signals);
    let _ = thread::Builder::new()
        .name("supervisor-interrupts".into())
        .spawn(move || loop {
            let kind = interrupt_signals.next_interrupt();
            if interrupt_tx.send(Event::Interrupt(kind)).is_err() {
                return;
            }
        });

    if let Some(rx_control) = control {
        spawn_control_forwarder(tx, rx_control, "supervisor-control");
    }

    spawn_control_forwarder(tx, internal, "supervisor-control-internal");
}

/// Spawns one forwarder thread named `thread_name` turning every [`ControlRequest`] on
/// `control` into one [`Event::Control`] on `tx`, and exiting when either end closes.
///
/// A request the closed select channel hands back is dropped, so its ack resolves
/// [`Undelivered`](LifecycleOutcome::Undelivered) rather than stranding its waiter.
fn spawn_control_forwarder(
    tx: &mpsc::Sender<Event>,
    control: mpsc::Receiver<ControlRequest>,
    thread_name: &str,
) {
    let control_tx = tx.clone();
    let _ = thread::Builder::new()
        .name(thread_name.to_owned())
        .spawn(move || {
            while let Ok(request) = control.recv() {
                if control_tx.send(Event::Control(request)).is_err() {
                    return;
                }
            }
        });
}

/// The collaborators a control dispatch reaches, borrowed from [`Supervisor::run`] for
/// the whole run.
#[derive(Clone, Copy)]
struct Dispatch<'a> {
    tx: &'a mpsc::Sender<Event>,
    reporter: &'a Arc<dyn Reporter>,
    control: &'a ControlSender,
    roster: &'a Roster,
    groups: &'a dyn ProcessGroups,
    active_runs: &'a Arc<ActiveRuns>,
    due: Option<&'a dyn DueJournal>,
}

/// Phase 1: dispatches control until the first interrupt. `Some(())` means an interrupt
/// arrived; `None` means every sender is gone.
fn run_until_interrupt(
    rx: &mpsc::Receiver<Event>,
    services: &mut HashMap<String, Service>,
    cx: &Dispatch<'_>,
) -> Option<()> {
    loop {
        // No deadline: a cooperative stop is unbounded, so a stopping service settles when
        // its joiner posts `Event::Stopped`, however long the run takes.
        match rx.recv() {
            Ok(Event::Control(request)) => dispatch_control(request, services, cx),
            // Phase 1 tracks no count, so the settle's return is ignored.
            Ok(Event::Stopped(name)) => {
                finish_stop(&name, services, cx.due);
            }
            Ok(Event::Interrupt(_)) => return Some(()),
            // `Drained` only arises during the drain.
            Ok(Event::Drained) => {}
            Err(_) => return None,
        }
    }
}

/// Phase 2: stops every still-running service band by band, slowest first
/// ([`crate::quit`]), racing the joins against a second interrupt and settling each card
/// as its own thread joins.
///
/// A quit may change only the order services stop in. A stop already in flight is
/// adopted; a `Restart` in flight is downgraded to `Stopping`, so it parks rather than
/// re-arms, and a reload's restart still waiting for its run is cut first, winding that run
/// as a stop does. Each stage's members are stopped as a control `Stop` stops one service, and
/// the next stage begins once all of them have settled; a later stage keeps running until
/// then. When nothing is left to join, a spawned barrier posts [`Event::Drained`] through
/// the channel so a second interrupt can still reach [`ProcessGroups::kill_all`]. A second
/// [`Interrupt::Request`] changes nothing.
///
/// The drain raises `forget_due_on_settle` on nobody, so a shutdown clears no due record:
/// only afkd not running earns a `run_missed` make-up.
fn drain_or_force(
    rx: &mpsc::Receiver<Event>,
    services: &mut HashMap<String, Service>,
    cx: &Dispatch<'_>,
    run_times: &dyn RunTimes,
    notify: &dyn Fn(&str),
) -> Shutdown {
    let Dispatch {
        tx, groups, due, ..
    } = *cx;
    for service in services.values_mut() {
        // A quit does not wait for a run a reload's restart was waiting on.
        cut_deferred(service);
        // Let the drain win over a pending restart: a quit never re-arms a service it is
        // stopping.
        if let ServiceState::Restarting { .. } = service.state {
            downgrade_restart(service);
        }
    }

    let mut order = plan_quit(services, groups, run_times);
    if advance(&mut order, services, tx, notify) {
        let done_tx = tx.clone();
        let _ = thread::Builder::new()
            .name("supervisor-drain".into())
            .spawn(move || {
                let _ = done_tx.send(Event::Drained);
            });
    }

    loop {
        // A graceful drain is unbounded; a second interrupt still escalates promptly because
        // the loop is always back in `rx.recv()`.
        match rx.recv() {
            // Settle the service's card, then begin the next stage if this one is done. A late or
            // racing `Stopped` is ignored by `finish_stop`.
            Ok(Event::Stopped(name)) => {
                finish_stop(&name, services, due);
                if advance(&mut order, services, tx, notify) {
                    return Shutdown::Graceful;
                }
            }
            Ok(Event::Interrupt(Interrupt::Signal)) => {
                groups.kill_all();
                return Shutdown::Forced;
            }
            // A second graceful request asks for the quit already under way.
            Ok(Event::Interrupt(Interrupt::Request)) => {}
            // A served control can settle a stage (a `Force` abandoning its last member).
            Ok(Event::Control(request)) => {
                quit_control(request, &order, services, cx, notify);
                if advance(&mut order, services, tx, notify) {
                    return Shutdown::Graceful;
                }
            }
            // Drained, or every sender is gone: nothing is left to wait for.
            Ok(Event::Drained) | Err(_) => return Shutdown::Graceful,
        }
    }
}

/// Orders the quit: every `Running` entry, by its typical run time and whether it keeps a
/// detached process alive.
fn plan_quit(
    services: &HashMap<String, Service>,
    groups: &dyn ProcessGroups,
    run_times: &dyn RunTimes,
) -> QuitOrder {
    QuitOrder::plan(
        services
            .values()
            .filter(|service| matches!(service.state, ServiceState::Running { .. }))
            .map(|service| {
                let name = &service.spec.name;
                Member {
                    name: name.clone(),
                    time: typical(run_times, name, service.spec.keeps_runs),
                    keeps_detached: groups.keeps_detached_alive(name),
                }
            }),
    )
}

/// Whether `state` has settled for good; the drain never waits for an abandoned thread.
fn settled(state: &ServiceState) -> bool {
    matches!(state, ServiceState::Stopped | ServiceState::Abandoned)
}

/// Whether every member of the current stage has settled; vacuously so before the first.
fn stage_settled(order: &QuitOrder, services: &HashMap<String, Service>) -> bool {
    let Some(stage) = order.current() else {
        return true;
    };
    services
        .values()
        .filter(|service| stage.keys.contains(&family_key(&service.spec.name)))
        .all(|service| settled(&service.state))
}

/// Begins every stage whose predecessor has settled, and answers whether the quit is over:
/// every stage begun and every entry settled. Beginning a stage logs
/// `quit: stopping <band> - <services>` through `notify`, so the journal says what the
/// quit is waiting on.
fn advance(
    order: &mut QuitOrder,
    services: &mut HashMap<String, Service>,
    tx: &mpsc::Sender<Event>,
    notify: &dyn Fn(&str),
) -> bool {
    while stage_settled(order, services) {
        let Some(stage) = order.next_stage() else {
            return services.values().all(|service| settled(&service.state));
        };
        let mut members: Vec<&mut Service> = services
            .values_mut()
            .filter(|service| stage.keys.contains(&family_key(&service.spec.name)))
            .filter(|service| !settled(&service.state))
            .collect();
        members.sort_by(|a, b| a.spec.name.cmp(&b.spec.name));
        if !members.is_empty() {
            let names: Vec<&str> = members.iter().map(|s| s.spec.name.as_str()).collect();
            notify(&format!(
                "quit: stopping {} - {}",
                stage.label,
                names.join(", ")
            ));
        }
        for service in members {
            match std::mem::replace(&mut service.state, ServiceState::Stopped) {
                ServiceState::Running { stop, handle } => {
                    let thread_name = format!("supervisor-drain-{}", service.spec.name);
                    service.state =
                        begin_stop(&service.spec, stop, handle, Vec::new(), thread_name, tx);
                }
                ServiceState::Restarting { acks, stop } => {
                    service.state = ServiceState::Restarting { acks, stop };
                    cut_deferred(service);
                    downgrade_restart(service);
                }
                prev => service.state = prev,
            }
        }
    }
    false
}

/// Downgrades a `Restarting` entry to `Stopping` for the quit, resolving its waiters
/// `Superseded`. No `service_stopping()`: the restart announced it at its token flip, or
/// [`cut_deferred`] did, which every caller runs first.
fn downgrade_restart(service: &mut Service) {
    if let ServiceState::Restarting { acks, stop } =
        std::mem::replace(&mut service.state, ServiceState::Stopped)
    {
        resolve_acks(acks, LifecycleOutcome::Superseded);
        service.state = ServiceState::Stopping {
            acks: Vec::new(),
            stop,
        };
    }
}

/// Cuts a reload's restart still waiting for its run to end, for a stop, a quit or an
/// operator restart that will not wait: the run's token winds now and `service_stopping` is
/// announced, as [`begin_stop`] does at its flip. A no-op on any entry that is not
/// `Restarting` or `Stopping`, and on one whose token already wound.
fn cut_deferred(service: &Service) {
    let waiting = matches!(
        service.state,
        ServiceState::Restarting { .. } | ServiceState::Stopping { .. }
    );
    if waiting && service.spec.in_flight.cut() {
        service.spec.report.service_stopping();
    }
}

/// Parks a `Restarting` entry instead of re-arming it: its waiters resolve `Superseded`,
/// it turns `Stopping` on the kept token with `acks`, and the join forgets its due record.
/// Shared by a `Stop` and an `Orphan` landing on a restart; neither announces, and the
/// caller has already forgotten the record once.
fn park_restart(service: &mut Service, acks: Vec<AckSender>) {
    if let ServiceState::Restarting {
        acks: restart,
        stop,
    } = std::mem::replace(&mut service.state, ServiceState::Stopped)
    {
        resolve_acks(restart, LifecycleOutcome::Superseded);
        service.state = ServiceState::Stopping { acks, stop };
        service.forget_due_on_settle = true;
    }
}

/// Serves, refuses or drops one control that arrived during the quit, decided per family
/// because a family shares one stage.
///
/// - `Stop`, `Force`, `Crashed`, `Remove` and `Orphan` are always served; none starts work.
///   This holds for a service the quit adopted in no stage, such as one already `Stopping`,
///   which the quit still waits on.
/// - `Start`, `Run` and `Restart` are served while the target's stage has not begun, and
///   refused otherwise: they would start work the quit is stopping.
/// - `Insert`, `Restage` and `Adopt` are refused: the restart reads the config anyway.
/// - Once every stage has begun and settled, a control that would be refused is dropped
///   instead, so its waiter is released `Undelivered` and an `on_stop` that stops another
///   service cannot wedge the quit.
///
/// A refusal with no ack to answer is written on the target's log sink and always to the
/// daemon log, so it is never silent.
fn quit_control(
    request: ControlRequest,
    order: &QuitOrder,
    services: &mut HashMap<String, Service>,
    cx: &Dispatch<'_>,
    notify: &dyn Fn(&str),
) {
    let pending = |name: &str| order.pending(&family_key(name));
    let refused = match &request.command {
        ServiceControl::Start { name, .. } => (!pending(name)).then_some(("start", name)),
        ServiceControl::Run { name } => (!pending(name)).then_some(("run", name)),
        ServiceControl::Restart { name } => (!pending(name)).then_some(("restart", name)),
        ServiceControl::Insert(svc) => Some(("insert", &svc.name)),
        ServiceControl::Restage { name, .. } => Some(("restage", name)),
        ServiceControl::Adopt { name, .. } => Some(("adopt", name)),
        ServiceControl::Stop(_)
        | ServiceControl::Force(_)
        | ServiceControl::Crashed { .. }
        | ServiceControl::Remove(_)
        | ServiceControl::Orphan(_) => None,
    };
    let Some((verb, name)) = refused else {
        dispatch_control(request, services, cx);
        return;
    };
    if order.begun_all() && stage_settled(order, services) {
        return;
    }
    let name = name.clone();
    match request.ack {
        Some(ack) => ack.resolve(LifecycleOutcome::Refused),
        None => {
            if let Some(service) = services.get(&name) {
                fault_line(
                    service.spec.sink.as_ref(),
                    &name,
                    &format!("refused {verb}: {QUIT_REFUSAL}"),
                );
            }
        }
    }
    notify(&format!("quit: refused {verb} {name}: {QUIT_REFUSAL}"));
}

/// Takes the terminal edge an off-loaded joiner reported via [`Event::Stopped`]:
///
/// - `Stopping → Stopped`, emitting `service_paused(true)` only now that `cleanup` has
///   finished;
/// - `Restarting → Running`, re-arming from the retained spec. This is why a step cannot
///   send `Stop` then `Start`: the eager `Start` would land while `Stopping` and be
///   dropped;
/// - `Abandoned → Stopped`, the reclaim that lifts the force-abandon poison.
///
/// Waiters resolve `Completed` after the edge's own work. Returns `true` only for a real
/// stop/restart/crash settle; a racing `Stopped` and the reclaim return `false`.
fn finish_stop(
    name: &str,
    services: &mut HashMap<String, Service>,
    due: Option<&dyn DueJournal>,
) -> bool {
    let Some(service) = services.get_mut(name) else {
        return false;
    };
    // The thread has joined, so its drive loop can no longer re-anchor the due instant:
    // this is the one point where forgetting it is race-free.
    if std::mem::take(&mut service.forget_due_on_settle) {
        clear_due(due, name);
    }
    match std::mem::replace(&mut service.state, ServiceState::Stopped) {
        ServiceState::Stopping { acks, .. } => {
            service.spec.report.service_paused(true);
            resolve_acks(acks, LifecycleOutcome::Completed);
            true
        }
        ServiceState::Restarting { acks, .. } => {
            rearm(service, None);
            resolve_acks(acks, LifecycleOutcome::Completed);
            true
        }
        // Re-announce the crash, never `service_paused(true)`, which would fold the
        // `Crashed` alarm to a plain `stopped`. This edge also folds a front-end's
        // `Starting` badge left by a `Start` that raced the crash window.
        ServiceState::Crashing { reason } => {
            service.spec.report.service_crashed(&reason);
            true
        }
        // The leaked thread joined, so no zombie poller can still hold the trigger's claim;
        // `service_paused(true)` is the edge every carrier of the poison bit clears on.
        // `false`: the abandon already counted as settled.
        ServiceState::Abandoned => {
            service.spec.report.service_paused(true);
            false
        }
        // A late or racing `Stopped`: restore what was there.
        prev => {
            service.state = prev;
            false
        }
    }
}

/// Resolves one optional completion handle, if the request carried one.
fn resolve_ack(ack: Option<AckSender>, outcome: LifecycleOutcome) {
    if let Some(ack) = ack {
        ack.resolve(outcome);
    }
}

/// Resolves every waiter parked on one terminal edge with the same `outcome`.
fn resolve_acks(acks: Vec<AckSender>, outcome: LifecycleOutcome) {
    for ack in acks {
        ack.resolve(outcome);
    }
}

/// Re-arms `service` from its retained spec: adopts a staged recipe if one is parked, reports
/// the un-pause, then spawns a fresh thread that re-runs `init` and arms the trigger.
///
/// Shared by `Start`, a `Restart` of a `Stopped` service and the `Restarting` settle, so
/// all three arm identically; a `Restart` never emits `paused(true)`, so a front-end sees
/// no stop flicker. This is the one place a [`Restage`](ServiceControl::Restage)d recipe
/// is adopted, so its `init` waits for the operator's `Restart`.
///
/// `started` rides the new thread and resolves once its `init` has returned (see
/// [`RetainedSpec::arm`]); the `Restart` and settle callers pass `None` and resolve their
/// own acks at the arm.
fn rearm(service: &mut Service, started: Option<AckSender>) {
    // An arm means no stop is in flight, so the park intent is void.
    service.forget_due_on_settle = false;
    if let Some(next) = service.staged.take() {
        service.spec = next;
    }
    service.spec.report.service_paused(false);
    let (handle, stop) = service.spec.arm(started);
    service.state = ServiceState::Running { stop, handle };
}

/// Begins stopping one `Running` service and returns its `Stopping` state; shared by a
/// control [`Stop`](ServiceControl::Stop) and each quit stage, so a quit stops a service
/// exactly as `afk stop` does.
///
/// The token is wound down, never cancelled: the run in flight finishes and `on_stop`
/// runs in full; only a `Force` cancels. `service_stopping` is announced at the flip, so
/// the badge shows for the whole stop window, and the join is off-loaded so the select
/// loop is never blocked on it. Only a reload's [`Adopt`](ServiceControl::Adopt) defers the
/// flip to the end of the run in flight; a stop that lands on that restart flips it now and
/// announces it the same way ([`cut_deferred`]).
fn begin_stop(
    spec: &RetainedSpec,
    stop: StopToken,
    handle: thread::JoinHandle<()>,
    acks: Vec<AckSender>,
    thread_name: String,
    tx: &mpsc::Sender<Event>,
) -> ServiceState {
    stop.wind_down();
    spec.report.service_stopping();
    spawn_join_notifier(thread_name, handle, spec.name.clone(), tx);
    ServiceState::Stopping { acks, stop }
}

/// Off-loads `handle`'s join to a thread named `thread_name` that posts
/// `Event::Stopped(name)` once the service thread and its `cleanup` have finished.
fn spawn_join_notifier(
    thread_name: String,
    handle: thread::JoinHandle<()>,
    name: String,
    tx: &mpsc::Sender<Event>,
) {
    let done_tx = tx.clone();
    let _ = thread::Builder::new().name(thread_name).spawn(move || {
        let _ = handle.join();
        let _ = done_tx.send(Event::Stopped(name));
    });
}

/// Builds one family member's command from its name.
type Fan = fn(String) -> ServiceControl;

/// The base name a `Family` request fans out over and the command it rebuilds for each
/// member (rebuilt because [`ServiceControl`] is not `Clone`), or `None` for a command that
/// never fans out. Only the five name-addressed verbs fan out; a recipe-bearing or
/// `Crashed` command aimed at a family is dispatched as [`One`](ControlScope::One), since
/// fanning a recipe would arm every copy onto one copy's spec.
fn fanned(command: &ServiceControl) -> Option<(&str, Fan)> {
    match command {
        ServiceControl::Start { name, recipe: None } => {
            Some((name, |name| ServiceControl::Start { name, recipe: None }))
        }
        ServiceControl::Stop(name) => Some((name, ServiceControl::Stop)),
        ServiceControl::Restart { name } => Some((name, |name| ServiceControl::Restart { name })),
        ServiceControl::Run { name } => Some((name, |name| ServiceControl::Run { name })),
        ServiceControl::Force(name) => Some((name, ServiceControl::Force)),
        _ => None,
    }
}

/// Folds the members' outcomes into the strongest thing that happened anywhere in the
/// family; an empty iterator is `NoOp`.
fn fold_outcomes(outcomes: impl Iterator<Item = LifecycleOutcome>) -> LifecycleOutcome {
    fn rank(outcome: LifecycleOutcome) -> u8 {
        match outcome {
            // A quit refuses a whole family at once, so this never mixes with another
            // outcome; ranked first so a refusal is never hidden.
            LifecycleOutcome::Refused => 6,
            LifecycleOutcome::Completed => 5,
            LifecycleOutcome::Superseded => 4,
            LifecycleOutcome::Interrupted => 3,
            LifecycleOutcome::Undelivered => 2,
            LifecycleOutcome::NoOp => 1,
            // Unreachable: only a bounded wait mints `TimedOut`, and every member waits
            // unbounded. Ranked lowest rather than `unreachable!` to keep the fold total.
            LifecycleOutcome::TimedOut => 0,
        }
    }
    outcomes
        .max_by_key(|&outcome| rank(outcome))
        .unwrap_or(LifecycleOutcome::NoOp)
}

/// Dispatches `fan`'s command once per family member as an ordinary `One` request with its
/// own ack, and, when the caller is waiting, folds the members' acks into its one.
fn dispatch_family(
    fan: Fan,
    ack: Option<AckSender>,
    members: Vec<String>,
    services: &mut HashMap<String, Service>,
    cx: &Dispatch<'_>,
) {
    // Taken before the member dispatches; the members are the table's own keys, so a
    // missing entry is impossible and answering `NoOp` only keeps the fn total.
    let clock = services.get(&members[0]).map(|s| Arc::clone(&s.spec.clock));
    let mut dispatch = |command, ack| {
        dispatch_control(
            ControlRequest {
                command,
                ack,
                scope: ControlScope::One,
            },
            services,
            cx,
        );
    };
    let Some(ack) = ack else {
        for name in members {
            dispatch(fan(name), None);
        }
        return;
    };
    let Some(clock) = clock else {
        resolve_ack(Some(ack), LifecycleOutcome::NoOp);
        return;
    };
    // A token only to parent the waits; it is never flipped. Termination is total: every
    // member's ack is resolved on a dispatch edge or dropped, and its `Drop` fills
    // `Undelivered`.
    let token = StopToken::new();
    let base = members[0].clone();
    let mut waiters = Vec::with_capacity(members.len());
    for name in members {
        let (member_ack, waiter) = AckWaiter::pair(&token);
        waiters.push(waiter);
        dispatch(fan(name), Some(member_ack));
    }
    // Fold on a short-lived thread: a member's ack parks until its join lands, and the
    // select loop must never block on that. The step's own `timeout` is enforced by the
    // caller's waiter, so a fan-in outliving the step resolves into an abandoned cell.
    let _ = thread::Builder::new()
        .name(format!("supervisor-family-{base}"))
        .spawn(move || {
            let outcome = fold_outcomes(waiters.into_iter().map(|w| w.wait(&*clock, &token, None)));
            resolve_ack(Some(ack), outcome);
        });
}

/// Dispatches one [`ControlRequest`] against the service table. Every arm acks:
/// immediately for a guard no-op, a `Run` or a re-arm, or by parking the ack on the
/// in-flight `Stopping`/`Restarting` state for [`finish_stop`] to resolve.
///
/// - `Stop`: wind down that one service and off-load its join. A `Stop` of a stopped or
///   unknown service still emits `service_paused(true)`, so an optimistic front-end
///   `Stopping` badge can never strand. On `Restarting` it cancels the pending re-arm, and
///   winds a run a reload's restart was waiting on now.
/// - `Restart`: as `Stop`, but the settle re-arms; a `Stopped` service re-arms at once. An
///   orphan's restart is dispatched as a `Stop`. On a reload's restart still waiting for
///   its run, it winds that run now and re-arms onto the staged recipe.
/// - `Adopt`: stage a recipe and restart a `Running` service onto it as soon as it has no run
///   in flight, announcing `restart_after_run` when one is; on any other entry it stages.
/// - `Start`: only from `Stopped`, so it never double-spawns or races an unfinished
///   `cleanup`, and never on an orphan without a recipe. A carried recipe replaces the
///   retained spec (and any staged one).
/// - `Run`: wake a `Running` service's trigger via
///   [`Trigger::run_now`].
/// - `Force`: settle a service wedged in `Stopping`/`Restarting` as `Abandoned`, killing
///   its in-flight run's child group and resolving its waiters `Undelivered`. A reload's
///   restart waiting on that run is cut silently, so the run's end announces nothing after
///   the abandon.
/// - `Crashed`: join the thread whose `init` or trigger loop faulted or panicked and park
///   it via [`finish_stop`].
///   Guarded on the thread's identity, so a notice that lands after a re-arm is dropped.
/// - `Insert`: park a new service `Stopped` with its recipe, or replace a parked one's.
/// - `Restage`: park a recipe beside the live one; the next re-arm adopts it.
/// - `Orphan`: mark a service whose definition a reload removed, so nothing re-arms it; one
///   caught `Restarting` parks instead, after its run when a reload's restart waited on one.
///
/// A second `Stop` on `Stopping` (or `Restart` on `Restarting`) joins the in-flight
/// waiters rather than answering `NoOp`, since its question is not yet answered. The
/// `mem::replace` placeholder always has empty `acks`, and this request's ack is
/// installed only after `prev` has been matched, so a restore arm can never drop it.
///
/// A [`Family`](ControlScope::Family) request fans out first, re-dispatched once per member
/// as a [`One`](ControlScope::One). One that does not fan out ([`fans_out`]) and names no
/// entry in the table acks `NoOp` and reports nothing, whoever sent it (a run's lifecycle
/// call or the cloud link's stop): a name the daemon has no service by must not read as a
/// service that stopped.
fn dispatch_control(
    request: ControlRequest,
    services: &mut HashMap<String, Service>,
    cx: &Dispatch<'_>,
) {
    let Dispatch {
        tx,
        reporter,
        control: sender,
        roster,
        groups,
        active_runs,
        due,
    } = *cx;
    let ControlRequest {
        command,
        ack,
        scope,
    } = request;
    if scope == ControlScope::Family {
        if let Some((base, fan)) = fanned(&command) {
            let members = instance_family(base, services.keys().map(String::as_str));
            if fans_out(base, &members) {
                dispatch_family(fan, ack, members, services, cx);
                return;
            }
            // A family-scoped name the table has no service by, from a run or the cloud link,
            // is a no-op: nothing is reported or cleared, so it never reads as a service that
            // stopped.
            if !services.contains_key(base) {
                resolve_ack(ack, LifecycleOutcome::NoOp);
                return;
            }
        }
    }
    match command {
        ServiceControl::Stop(name) => {
            // A stop is a park, whoever sent it, so forget the durable due instant before
            // any guard; only `Restart` keeps it. A live thread's drive loop may re-anchor it
            // after this clear, so those branches also raise `forget_due_on_settle` for the
            // join to clear again.
            clear_due(due, &name);
            let Some(service) = services.get_mut(&name) else {
                // The front-end folds only `service_paused(true)`, not the ack, into a
                // `Stopped` settle, so emit it or its optimistic badge strands.
                reporter.service_paused(&name, true);
                resolve_ack(ack, LifecycleOutcome::NoOp);
                return;
            };
            match std::mem::replace(&mut service.state, ServiceState::Stopped) {
                ServiceState::Running { stop, handle } => {
                    // `service_paused(true)` is deliberately not emitted here, only after the
                    // thread and its cleanup have finished.
                    service.state = begin_stop(
                        &service.spec,
                        stop,
                        handle,
                        ack.into_iter().collect(),
                        format!("supervisor-stop-{name}"),
                        tx,
                    );
                    // The wound-down run may still re-anchor the record; the join wins.
                    service.forget_due_on_settle = true;
                }
                // Same question, unanswered so far: join its waiters and settle together. An
                // orphan parked after its run stops now.
                ServiceState::Stopping { mut acks, stop } => {
                    acks.extend(ack);
                    service.state = ServiceState::Stopping { acks, stop };
                    service.forget_due_on_settle = true;
                    cut_deferred(service);
                }
                // Writing `Stopping` cancels the pending re-arm: the restart's joiner now
                // parks it. The restart's waiters are `Superseded`, and its token is kept
                // for an abandon.
                ServiceState::Restarting { acks, stop } => {
                    service.state = ServiceState::Restarting { acks, stop };
                    park_restart(service, ack.into_iter().collect());
                    // A restart that flipped its token announced `stopping` then; one still
                    // waiting for its run is wound and announced now.
                    cut_deferred(service);
                }
                // Emit nothing: `service_paused(true)` is the reclaim edge, so it must mean
                // genuinely parked. Only the leaked thread's own join lifts the poison.
                ServiceState::Abandoned => {
                    service.state = ServiceState::Abandoned;
                    resolve_ack(ack, LifecycleOutcome::NoOp);
                }
                // Already stopped: still emit the idempotent settle so an optimistic
                // `Stopping` badge folds.
                prev => {
                    service.state = prev;
                    service.spec.report.service_paused(true);
                    resolve_ack(ack, LifecycleOutcome::NoOp);
                }
            }
        }
        ServiceControl::Restart { name } => {
            let Some(service) = services.get_mut(&name) else {
                resolve_ack(ack, LifecycleOutcome::NoOp);
                return;
            };
            // An orphan has no definition to re-arm onto, so its restart is the stop `s` sends.
            if service.orphan {
                let stop = ControlRequest {
                    command: ServiceControl::Stop(name),
                    ack,
                    scope: ControlScope::One,
                };
                dispatch_control(stop, services, cx);
                return;
            }
            match std::mem::replace(&mut service.state, ServiceState::Stopped) {
                ServiceState::Running { stop, handle } => {
                    // Wind down, never cancel; `finish_stop` re-arms on the edge.
                    stop.wind_down();
                    // Announced as `Stop` does, so a reconnecting client seeds `Stopping`.
                    service.spec.report.service_stopping();
                    spawn_join_notifier(format!("supervisor-restart-{name}"), handle, name, tx);
                    service.state = ServiceState::Restarting {
                        acks: ack.into_iter().collect(),
                        stop,
                    };
                }
                // Its terminal state is the very re-arm this one asks for: join its waiters.
                // An operator restart does not wait for the run a reload's restart waits on.
                ServiceState::Restarting { mut acks, stop } => {
                    acks.extend(ack);
                    service.state = ServiceState::Restarting { acks, stop };
                    cut_deferred(service);
                }
                // Nothing to drain, so restart is start.
                ServiceState::Stopped => {
                    rearm(service, None);
                    resolve_ack(ack, LifecycleOutcome::Completed);
                }
                // Never race an unfinished `cleanup`: this restart is dropped, not deferred.
                prev => {
                    service.state = prev;
                    resolve_ack(ack, LifecycleOutcome::NoOp);
                }
            }
        }
        ServiceControl::Run { name } => {
            // Only a `Running` entry has a drive loop to wake. `Completed` means delivered
            // to the gate, not that the run finished. `spec` is always the generation the
            // thread drives, so a staged service's `[t]` still reaches its gate.
            let outcome = match services.get(&name) {
                Some(service) if matches!(service.state, ServiceState::Running { .. }) => {
                    service.spec.trigger.run_now();
                    LifecycleOutcome::Completed
                }
                _ => LifecycleOutcome::NoOp,
            };
            resolve_ack(ack, outcome);
        }
        ServiceControl::Force(name) => {
            // Valid only on `Stopping`/`Restarting`; every other state is a gated no-op.
            let Some(service) = services.get_mut(&name) else {
                resolve_ack(ack, LifecycleOutcome::NoOp);
                return;
            };
            match std::mem::replace(&mut service.state, ServiceState::Abandoned) {
                // The waiters lose their join target, so they resolve `Undelivered`. The joiner
                // survives the abandon, so `finish_stop` reclaims the service when the leaked
                // thread exits.
                ServiceState::Stopping { acks, stop } | ServiceState::Restarting { acks, stop } => {
                    resolve_acks(acks, LifecycleOutcome::Undelivered);
                    // A reload's restart still waiting for the run goes silently: the abandon
                    // below is the edge, and the run's end must announce nothing after it.
                    service.spec.in_flight.cut();
                    // Cancel before the kill, so the killed step returns into a cancelled
                    // evaluator and the leaked thread faults at its next statement instead of
                    // carrying on with the run.
                    stop.stop();
                    // The leaked thread cannot be joined, but its agent and tools are a tracked
                    // process group: kill them now, with no grace, so the agent cannot finish
                    // acting on the world after the operator cut it.
                    for token in active_runs.tokens_for(&name) {
                        groups.kill_group_now(&token);
                    }
                    service.spec.report.service_abandoned(FORCE_ABANDON_REASON);
                    resolve_ack(ack, LifecycleOutcome::Completed);
                }
                // Not mid-stop: nothing to force.
                prev => {
                    service.state = prev;
                    resolve_ack(ack, LifecycleOutcome::NoOp);
                }
            }
        }
        ServiceControl::Crashed {
            name,
            reason,
            thread,
        } => {
            // Nothing else ever joins a thread whose `init` or trigger loop faulted, so without
            // this the entry stays `Running` on a dead handle and refuses every `Start`. Its ack
            // is always `None`; resolved only for totality.
            let Some(service) = services.get_mut(&name) else {
                resolve_ack(ack, LifecycleOutcome::NoOp);
                return;
            };
            match std::mem::replace(&mut service.state, ServiceState::Crashing { reason }) {
                // Still armed on the announcing thread: join it. The notice arrives after the
                // crashed arm's `cleanup`, so an operator `[r]` may already have re-armed the
                // service; matching the never-reused `ThreadId` keeps a late notice from
                // parking that healthy thread.
                ServiceState::Running { handle, .. } if handle.thread().id() == thread => {
                    // afkd parked this service itself: forget its due instant, as a hand stop does.
                    clear_due(due, &name);
                    spawn_join_notifier(format!("supervisor-crashed-{name}"), handle, name, tx);
                }
                // Every other state restores itself: `Abandoned` stays poisoned, a racing
                // stop keeps its own settle, and a stale notice is dropped.
                prev => service.state = prev,
            }
            resolve_ack(ack, LifecycleOutcome::NoOp);
        }
        ServiceControl::Start { name, recipe } => {
            let Some(service) = services.get_mut(&name) else {
                resolve_ack(ack, LifecycleOutcome::NoOp);
                return;
            };
            // Only a fully `Stopped` entry re-arms: never double-spawn or race an unfinished
            // cleanup, and never arm beside an abandoned thread that may still hold the
            // trigger's claim. An orphan without a recipe has no definition to arm onto.
            if !matches!(service.state, ServiceState::Stopped)
                || (service.orphan && recipe.is_none())
            {
                resolve_ack(ack, LifecycleOutcome::NoOp);
                return;
            }
            // A supplied recipe replaces the retained spec, so a reloaded service arms onto
            // the current config; it is the newest generation, so it also discards any staged
            // one that `rearm` would otherwise adopt over it, and gives an orphan a definition.
            if let Some(recipe) = recipe {
                service.spec = build_retained(*recipe, reporter, sender, roster);
                service.staged = None;
                service.orphan = false;
            }
            // The ack rides the new thread and resolves once `on_start` has run, whether it
            // ended well or not: a crash shows on the target as its own state, and the
            // caller's step is not faulted by it.
            rearm(service, ack);
        }
        ServiceControl::Insert(svc) => {
            // Park a reload-added service `Stopped`; a later `Start` arms it. A name still
            // held parked (a service a reload dropped, or an orphan that stopped) takes the
            // new recipe, and any staged one goes, so that `Start` arms what the config now
            // says. A live entry is never touched. Its ack is always `None`; resolved only
            // for totality.
            match services.entry(svc.name.clone()) {
                Entry::Vacant(slot) => {
                    roster.insert(svc.name.clone());
                    slot.insert(Service {
                        forget_due_on_settle: false,
                        orphan: false,
                        spec: build_retained(*svc, reporter, sender, roster),
                        staged: None,
                        state: ServiceState::Stopped,
                    });
                }
                Entry::Occupied(mut slot) => {
                    let service = slot.get_mut();
                    if matches!(service.state, ServiceState::Stopped) {
                        service.spec = build_retained(*svc, reporter, sender, roster);
                        service.staged = None;
                        service.orphan = false;
                    }
                }
            }
            resolve_ack(ack, LifecycleOutcome::NoOp);
        }
        ServiceControl::Remove(name) => {
            // Drop a retired pool copy only from `Stopped`, where the thread is joined and
            // the spec inert, so the verb can never race a live thread.
            let removed = matches!(
                services.get(&name).map(|s| &s.state),
                Some(ServiceState::Stopped)
            );
            if removed {
                services.remove(&name);
                roster.remove(&name);
                // Pool copy names are recycled: without this a re-created copy would inherit
                // the retired one's due instant and run at once.
                clear_due(due, &name);
            }
            resolve_ack(
                ack,
                if removed {
                    LifecycleOutcome::Completed
                } else {
                    LifecycleOutcome::NoOp
                },
            );
        }
        ServiceControl::Restage { name, recipe } => {
            // Stage beside the live spec, never over it: `build_retained` mints a fresh
            // trigger and so a fresh `RunGate`, and the running thread is parked on the old
            // one, so overwriting `spec` would drop an operator `Run` until a restart.
            // A returning definition adopts the running orphan, so the mark lifts.
            if let Some(service) = services.get_mut(&name) {
                service.staged = Some(build_retained(*recipe, reporter, sender, roster));
                service.orphan = false;
            }
            resolve_ack(ack, LifecycleOutcome::NoOp);
        }
        ServiceControl::Orphan(name) => {
            // Its ack is always `None`; resolved only for totality.
            if let Some(service) = services.get_mut(&name) {
                service.orphan = true;
                // A restart caught mid-drain would re-arm on the join: park it instead. One
                // still waiting for its run is not cut, so that run ends as it would have.
                if matches!(service.state, ServiceState::Restarting { .. }) {
                    clear_due(due, &name);
                    park_restart(service, Vec::new());
                }
            }
            resolve_ack(ack, LifecycleOutcome::NoOp);
        }
        ServiceControl::Adopt { name, recipe } => {
            let Some(service) = services.get_mut(&name) else {
                resolve_ack(ack, LifecycleOutcome::NoOp);
                return;
            };
            // Staged as `Restage` stages, so the restart's re-arm adopts it. A returning
            // definition adopts the running orphan, so the mark lifts.
            service.staged = Some(build_retained(*recipe, reporter, sender, roster));
            service.orphan = false;
            match std::mem::replace(&mut service.state, ServiceState::Stopped) {
                ServiceState::Running { stop, handle } => {
                    // Wound now with nothing in flight, as `Restart` winds; otherwise the run's
                    // last hold winds it and announces `stopping`, so the run ends on its
                    // own recipe with its token untouched.
                    match service.spec.in_flight.retire(&stop) {
                        Retire::Now => service.spec.report.service_stopping(),
                        Retire::AfterRun => service.spec.report.restart_after_run(),
                    }
                    spawn_join_notifier(format!("supervisor-adopt-{name}"), handle, name, tx);
                    service.state = ServiceState::Restarting {
                        acks: Vec::new(),
                        stop,
                    };
                    // `Completed` means the restart is under way, not that it has re-armed.
                    resolve_ack(ack, LifecycleOutcome::Completed);
                }
                // The restart in flight re-arms onto the recipe just staged.
                ServiceState::Restarting { acks, stop } => {
                    service.state = ServiceState::Restarting { acks, stop };
                    resolve_ack(ack, LifecycleOutcome::Completed);
                }
                // Stopped, stopping or poisoned: nothing to restart, so it only stages.
                prev => {
                    service.state = prev;
                    resolve_ack(ack, LifecycleOutcome::NoOp);
                }
            }
        }
    }
}

/// The per-service lifecycle bracket, run on the service's own thread:
/// `init → trigger.drive(…) → cleanup`.
///
/// An `init` fault or panic skips the drive, and a drive that returns
/// [`DriveOutcome::Faulted`] or panics ends it; either downs only this service, and after
/// `cleanup` the thread posts a [`Crashed`](ServiceControl::Crashed) notice so the supervisor
/// joins it and parks the entry. `cleanup` runs on every exit path, a panic included, and its
/// faults and panics are only logged.
///
/// On a drain `cleanup` runs under this loop's token, already wound down but not
/// cancelled: every statement of `on_stop` runs while its interruptible waits return at
/// once. Only a `Force` cancels it, and a long `cleanup` is hard-cut by the second
/// interrupt's [`ProcessGroups::kill_all`].
///
/// `started` is resolved [`Completed`](LifecycleOutcome::Completed) exactly once, as soon as
/// `init` has returned: after `service_armed` when it ended well, after `service_crashed`
/// when it faulted, and in both cases before the drive. A thread that dies first drops it,
/// which resolves `Undelivered`.
#[expect(
    clippy::too_many_arguments,
    reason = "one argument per seam of the service's loop, each borrowed from its retained spec"
)]
fn run_service_lifecycle(
    name: &str,
    trigger: &dyn Trigger,
    runner: &(dyn StepsRunner + Sync),
    clock: &dyn Clock,
    stop: &StopToken,
    init: &Body,
    cleanup: &Body,
    lifecycle_base: &RunContext,
    report: &ReportHandle,
    sink: &dyn LogSink,
    control: &ControlSender,
    mut started: Option<AckSender>,
) {
    // The same token the trigger waits on and the supervisor flips, so `cleanup`'s
    // waits wake at once on a drain.
    let lifecycle_base = lifecycle_base.clone().with_stop(stop.clone());

    // Each phase runs `recovered`, so a panic takes that phase's fault path: `cleanup` still
    // runs and the service parks crashed rather than staying `Running` on a dead thread.
    // Unwind-safe enough: after a caught panic the thread only runs `cleanup` and posts its
    // notice, and every shared lock goes through `sync::lock`, which recovers a poisoned one.
    let init_signal =
        recovered(|| runner.run_body(&lifecycle_base, init)).unwrap_or_else(Signal::Fault);
    // `Some(reason)` iff this service faulted, from `init` or the drive; kept so the
    // terminal `Crashed` notice can re-announce it on the park.
    let mut fault = match init_signal {
        Signal::Fault(reason) => {
            // Logged, not fatal: only this service goes down.
            fault_line(
                sink,
                name,
                &format!("on_start failed, skipping its work: {reason}"),
            );
            // A terminal crash the front-end shows as an alarm a restart recovers, distinct
            // from a transient run fault.
            report.service_crashed(&reason);
            // `on_start` has run, if badly: the crash is the target's own state.
            resolve_ack(started.take(), LifecycleOutcome::Completed);
            Some(reason)
        }
        // A `Break` can reach here only via a `run_workflow` body, and is not a failure.
        Signal::Proceed | Signal::Break => None,
    };

    if fault.is_none() {
        // Only on this arm, so a service whose `init` faults never reads as armed.
        report.service_armed();
        resolve_ack(started.take(), LifecycleOutcome::Completed);
        // A drive that gives up fails its own service by the same terminal path as an
        // `init` fault; otherwise the trigger looks healthy while doing nothing.
        if let DriveOutcome::Faulted(reason) =
            recovered(|| trigger.drive(runner, clock, stop)).unwrap_or_else(DriveOutcome::Faulted)
        {
            fault_line(
                sink,
                name,
                &format!("trigger failed, stopping this service: {reason}"),
            );
            report.service_crashed(&reason);
            fault = Some(reason);
        }
    }

    // `cleanup` always runs, and its fault changes nothing: nothing runs after it.
    if let Signal::Fault(reason) =
        recovered(|| runner.run_body(&lifecycle_base, cleanup)).unwrap_or_else(Signal::Fault)
    {
        fault_line(
            sink,
            name,
            &format!("on_stop failed (best-effort, ignored): {reason}"),
        );
    }

    if let Some(reason) = fault {
        // Nothing else would ever join this thread, so announce the crash exit for the
        // dispatch to join it (named by id) and park the entry. Posted after `cleanup`:
        // the token is never flipped on a fault path, so `cleanup` still runs in full.
        control.send(ServiceControl::Crashed {
            name: name.to_owned(),
            reason,
            thread: thread::current().id(),
        });
    }
}

/// Emits one supervisor fault diagnostic, `[name] msg\n` on stderr, through `sink`.
fn fault_line(sink: &dyn LogSink, name: &str, msg: &str) {
    sink.write_line(LogStream::Stderr, format!("[{name}] {msg}\n").as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
    use std::sync::Arc as StdArc;
    use std::sync::Mutex;
    use std::sync::PoisonError;
    use std::time::Duration;

    use afkd_lang::ir;
    use afkd_lang::{Agent, DurationSpec, Value, Workflow};

    use crate::action::PostRun;
    use crate::clock::{Clock, WaitOutcome};
    use crate::context::{RunContext, RunToken};
    use crate::control::control_channel;
    use crate::control::{AckWaiter, ControlRequest, LifecycleOutcome};
    use crate::duejournal::DueTracker;
    use crate::log::stdio_sink;
    use crate::payload::Item;
    use crate::queue::{QueueRegistry, QueueSlot};
    use crate::sandbox::{SandboxPolicy, SandboxStack};
    use crate::sync::lock;
    use crate::testutil::RecordingReporter;
    use crate::testutil::RecordingWorker;
    use crate::testutil::ScriptRunner;
    use crate::testutil::{
        call_stmt, code_body, lock_stmt, queue_stmt, shell_line, shell_lines, shell_stmt,
        CountingRunner, FakeClock, MockProcessGroups, RecordingDueJournal, RecordingRunner,
        RecordingSink, ScriptedSignals, Tick,
    };
    use crate::testutil::{
        FakeHost, FakeHttp, FakeRandom, FakeUnixClock, MockCommands, MockFs, MockWorktrees,
    };
    use crate::trigger::{IntervalTrigger, ManualTrigger};

    fn base() -> RunContext {
        RunContext::new("/work", "/scratch/run1", RunToken::new("run1"))
    }

    /// Spins until `runner` has observed at least `n` runs, up to a generous deadline —
    /// the [`CountingRunner`] sibling of [`wait_for`] for a run that lands on the
    /// supervisor thread (a manual `Run` routed into the drive loop).
    fn wait_for_runs(runner: &CountingRunner, n: usize) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while runner.runs() < n {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {n} run(s); saw {}",
                runner.runs()
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn service(name: &str, ticks: Vec<Tick>) -> SupervisedService {
        SupervisedService {
            name: name.to_owned(),
            configuration: None,
            // Boot-arm by default; the autostart tests set this explicitly.
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            runner: Arc::new(CountingRunner::new()),
            clock: Arc::new(FakeClock::new(ticks)),
            // Run no lifecycle body unless a test sets one.
            init: Body::default(),
            cleanup: Body::default(),
            on_fail: Body::default(),
            lifecycle_base: base(),
            // The supervisor ignores readiness data (a `doctor`-only concern).
            host_requirements: Vec::new(),
            sink: stdio_sink(),
            trace: TraceHandle::noop(),
            queue: None,
        }
    }

    #[test]
    fn one_interrupt_drains_gracefully_without_killing() {
        // Each service waits (UntilStop) until the graceful stop, then exits.
        let services = vec![
            service("a", vec![Tick::UntilStop]),
            service("b", vec![Tick::UntilStop]),
        ];
        let supervisor = Supervisor::new(services);
        let signals: Arc<dyn SignalSource + Send + Sync> = Arc::new(ScriptedSignals::new(1));
        let groups = MockProcessGroups::new();
        let messages = Mutex::new(Vec::<String>::new());
        let notify = |m: &str| messages.lock().unwrap().push(m.to_owned());

        let outcome = supervisor.run(&signals, &groups, &notify);

        assert_eq!(outcome, Shutdown::Graceful);
        assert!(!groups.killed(), "graceful shutdown must not kill_all");
        // The user is told once; the daemon log then names the one band (no run times
        // known, so both services stop together).
        assert_eq!(
            *messages.lock().unwrap(),
            [
                "Interrupt received: stopping after current work. \
                 Press interrupt again to force quit.",
                "quit: stopping over 2h - a, b",
            ],
        );
    }

    /// A generous deadline for a `supervisor.run()` join — matching the
    /// [`wait_for`] poll deadline. A run that has not returned within this is a
    /// deadlock, not a slow test.
    const RUN_DEADLINE: Duration = Duration::from_secs(5);

    /// Joins `handle` within `deadline`, polling `is_finished` in short sleeps; on
    /// expiry `panic!` loudly instead of blocking forever. This is the watchdog:
    /// it turns a wedged `run()` — e.g. one whose Phase-1 `recv()` never returns
    /// because a swallowed forwarder spawn `Err` left the interrupt un-posted while
    /// `run` still holds the sender, the never-posted-wake picture the leak fix
    /// removes — into a fast, loud `cargo test` failure rather than an unbounded
    /// hang that can wedge CI (which runs the suite with no per-test timeout).
    fn join_within<T>(handle: thread::JoinHandle<T>, deadline: Duration) -> T {
        let expiry = std::time::Instant::now() + deadline;
        while !handle.is_finished() {
            assert!(
                std::time::Instant::now() < expiry,
                "supervisor.run() did not return within {deadline:?} — deadlock",
            );
            thread::sleep(Duration::from_millis(25));
        }
        handle.join().unwrap()
    }

    /// A `manual`-triggered service over `runner`: it never runs on its own, so every run it
    /// records came from an operator [`Run`](ServiceControl::Run) routed through the real
    /// [`ManualTrigger`]'s gate. The `[t]`-path sibling of [`service`]/[`parking_service`].
    fn manual_service(name: &str, runner: &Arc<CountingRunner>) -> SupervisedService {
        SupervisedService {
            name: name.to_owned(),
            configuration: None,
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(ManualTrigger::new(base())),
            runner: Arc::clone(runner) as Arc<dyn StepsRunner + Send + Sync>,
            // `manual` parks on the gate's idle cap; an empty script defaults to UntilStop,
            // which the run (or the shutdown) wakes at once.
            clock: Arc::new(FakeClock::new(Vec::new())),
            init: Body::default(),
            cleanup: Body::default(),
            on_fail: Body::default(),
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: stdio_sink(),
            trace: TraceHandle::noop(),
            queue: None,
        }
    }

    // ---- ADR-0012 lifecycle bracket ----------------------------------------

    /// A non-empty one-level sandbox stack, to prove §7 (lifecycle bodies run
    /// confined). The policy body is opaque to the engine, so its contents do not
    /// matter — only that the stack is the service's and reaches the lifecycle run.
    fn confined_stack() -> SandboxStack {
        SandboxStack(vec![SandboxPolicy::new(afkd_lang::SettingsTree::default())])
    }

    /// Builds a service whose `init`/`on_trigger`/`cleanup` are recorded in order
    /// by a [`RecordingRunner`], with the runner shared so the test reads the log
    /// after the supervisor consumes the service. `ticks` drives the trigger's
    /// runs; `sandbox` is stamped onto the lifecycle base to prove §7.
    fn recording_service(
        name: &str,
        runner: RecordingRunner,
        ticks: Vec<Tick>,
        init: Body,
        cleanup: Body,
        sandbox: SandboxStack,
    ) -> SupervisedService {
        let lifecycle_base = base().with_sandbox(sandbox);
        SupervisedService {
            name: name.to_owned(),
            configuration: None,
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            runner: Arc::new(runner),
            clock: Arc::new(FakeClock::new(ticks)),
            init,
            cleanup,
            on_fail: Body::default(),
            lifecycle_base,
            host_requirements: Vec::new(),
            sink: stdio_sink(),
            trace: TraceHandle::noop(),
            queue: None,
        }
    }

    #[test]
    fn lifecycle_runs_init_then_runs_then_cleanup_in_order() {
        // The §2 lifecycle order: init runs before the trigger arms, the trigger
        // runs on_trigger, and cleanup runs after the drive returns. One Elapsed
        // tick yields exactly one run, then UntilStop ends the loop on graceful
        // stop. The recorded order must be init → run → cleanup. `recording_service`
        // defaults `autostart` on, so this is also the `autostart: true` path.
        let runner = RecordingRunner::new();
        let log = runner.log();
        let svc = recording_service(
            "svc",
            runner,
            vec![Tick::Elapsed, Tick::UntilStop],
            RecordingRunner::body("init"),
            RecordingRunner::body("cleanup"),
            SandboxStack::default(),
        );
        let supervisor = Supervisor::new(vec![svc]);
        let signals: Arc<dyn SignalSource + Send + Sync> = Arc::new(ScriptedSignals::new(1));
        let groups = MockProcessGroups::new();
        let notify = |_: &str| {};

        let outcome = supervisor.run(&signals, &groups, &notify);

        assert_eq!(outcome, Shutdown::Graceful);
        assert_eq!(
            *log.lock().unwrap(),
            vec!["init".to_owned(), "run".to_owned(), "cleanup".to_owned()],
        );
    }

    // ---- ADR-0043 service `autostart` property ---------------------------------

    /// An `autostart: false` service is seeded `Stopped` un-armed at boot —
    /// its thread is never spawned, so `init` does not run and no run ever happens,
    /// **even though an Elapsed tick is available** (a run would run if armed). The run
    /// still drains gracefully and does not kill (the headless no-hang guard).
    /// The engine half: an `autostart: false` service is seeded `Stopped` at boot,
    /// announced with `service_paused(true)` (the event a front-end folds to settle the
    /// card `Stopped`) and **never** `service_armed`: no init, no run, even though an
    /// `Elapsed` tick is scripted, so an empty log proves it was never armed (not just an
    /// empty schedule). A manual `Start` then arms its trigger and runs `init` at that
    /// point, symmetric with a first boot, and a parked service never hangs the drain.
    #[test]
    fn an_autostart_no_service_parks_at_boot_until_a_start_arms_it() {
        let runner = RecordingRunner::new();
        let log = runner.log();
        let mut svc = recording_service(
            "svc",
            runner,
            vec![Tick::Elapsed, Tick::UntilStop],
            RecordingRunner::body("init"),
            RecordingRunner::body("cleanup"),
            SandboxStack::default(),
        );
        svc.autostart = false;
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let (sender, inbox) = control_channel();
        let supervisor = Supervisor::new(vec![svc])
            .with_reporter(reporter)
            .with_control(Some(inbox));

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(&sig_for_run, groups_for_run.as_ref(), &|_| {}));

        wait_for(&events, "paused:svc:true");
        assert!(
            !events.lock().unwrap().iter().any(|e| e == "armed:svc"),
            "a parked service is never armed at boot"
        );
        assert!(log.lock().unwrap().is_empty(), "init deferred until Start");
        sender.send(ServiceControl::Start {
            name: "svc".into(),
            recipe: None,
        });
        // Start arms the trigger, which runs init and emits armed on a successful init.
        wait_for(&events, "armed:svc");
        wait_for_count(&log, "run", 1);

        signals.release();
        let outcome = run.join().unwrap();
        assert_eq!(outcome, Shutdown::Graceful);
        assert!(!groups.killed());
        assert_eq!(*log.lock().unwrap(), ["init", "run", "cleanup"]);
    }

    #[test]
    fn a_faulted_init_or_drive_downs_only_that_service() {
        // Thread-per-service isolation (§5): a faulted init, or a trigger that fails
        // itself, downs ONE service and is NOT process-fatal. A third, healthy service
        // still inits, runs, and cleans up normally, and the supervisor drains gracefully.
        let bad_init = RecordingRunner::faulting_on("init");
        let bad_init_log = bad_init.log();
        let bad_init = recording_service(
            "bad_init",
            bad_init,
            vec![Tick::UntilStop],
            RecordingRunner::body("init"),
            RecordingRunner::body("cleanup"),
            SandboxStack::default(),
        );
        let bad_drive_runner = StepLogRunner::new();
        let bad_drive_log = bad_drive_runner.log();
        let bad_drive = drive_faulting_service("bad_drive", bad_drive_runner, 1, stdio_sink());
        let good = RecordingRunner::new();
        let good_log = good.log();
        let good = recording_service(
            "good",
            good,
            vec![Tick::Elapsed, Tick::UntilStop],
            RecordingRunner::body("init"),
            RecordingRunner::body("cleanup"),
            SandboxStack::default(),
        );

        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let supervisor = Supervisor::new(vec![bad_init, bad_drive, good]).with_reporter(reporter);
        let signals: Arc<dyn SignalSource + Send + Sync> = Arc::new(ScriptedSignals::new(1));
        let groups = MockProcessGroups::new();

        let outcome = supervisor.run(&signals, &groups, &|_: &str| {});

        assert_eq!(outcome, Shutdown::Graceful, "a bad service is not fatal");
        assert!(!groups.killed(), "no forced kill: this is graceful");
        // The premise: the bad drive really did crash, and only it. Without this the
        // assertions below would pass on a build where a trigger cannot fault at all.
        let seen = events.lock().unwrap().clone();
        assert!(
            seen.iter()
                .any(|e| *e == format!("crashed:bad_drive:{DRIVE_FAULT}")),
            "the failing trigger crashed its own service, got {seen:?}"
        );
        assert!(
            !seen.iter().any(|e| e.starts_with("crashed:good")),
            "and took no other service with it, got {seen:?}"
        );
        // The bad init: init then straight to cleanup, no run.
        assert_eq!(*bad_init_log.lock().unwrap(), ["init", "cleanup"]);
        assert_eq!(
            StepLogRunner::plain(&bad_drive_log),
            ["init", "cleanup", "cleanup-2"],
            "the failed drive ran its cleanup in full and stopped there",
        );
        assert_eq!(
            *good_log.lock().unwrap(),
            ["init", "run", "cleanup"],
            "the healthy service is entirely unaffected",
        );
    }

    #[test]
    fn cleanup_fault_is_best_effort_and_does_not_change_exit() {
        // §5: a cleanup fault is logged and otherwise ignored — it does not abort
        // the service or the supervisor; the shutdown is still Graceful. The
        // cleanup was reached (recorded) even though it faulted.
        let sink = RecordingSink::shared();
        let runner = RecordingRunner::faulting_on("cleanup");
        let log = runner.log();
        let mut svc = recording_service(
            "svc",
            runner,
            vec![Tick::UntilStop],
            RecordingRunner::body("init"),
            RecordingRunner::body("cleanup"),
            SandboxStack::default(),
        );
        svc.sink = Arc::clone(&sink) as Arc<dyn LogSink>;
        let supervisor = Supervisor::new(vec![svc]);
        let signals: Arc<dyn SignalSource + Send + Sync> = Arc::new(ScriptedSignals::new(1));
        let groups = MockProcessGroups::new();
        let notify = |_: &str| {};

        let outcome = supervisor.run(&signals, &groups, &notify);

        assert_eq!(
            outcome,
            Shutdown::Graceful,
            "a cleanup fault changes nothing"
        );
        assert_eq!(
            *log.lock().unwrap(),
            vec!["init".to_owned(), "cleanup".to_owned()],
            "cleanup was reached and ran despite faulting",
        );
        // The operator's copy names the slot (§1.4), byte for byte.
        assert_eq!(
            sink.texts(),
            vec!["[svc] on_stop failed (best-effort, ignored): scripted fault in cleanup\n"],
        );
    }

    #[test]
    fn a_panicking_run_runs_cleanup_and_parks_the_service_crashed() {
        // A panic that escapes the runner is an afkd bug, and it takes the same road as a
        // drive fault: `cleanup` still runs, the service is announced crashed, and the entry
        // parks `Stopped` so a `Start` re-arms it. Here the runner itself panics; a panic
        // inside a body's interpretation is caught below it by the service runner and is a
        // failed run. Uncaught, the thread died mid-drive: no `cleanup`, no alarm, and an
        // entry left `Running` that answered every `Start` with `NoOp` while a later `Stop`
        // reported a clean park.
        let sink = RecordingSink::shared();
        let runner = RecordingRunner::panicking_on(&["run"]);
        let log = runner.log();
        let mut svc = recording_service(
            "svc",
            runner,
            vec![Tick::Elapsed, Tick::UntilStop],
            RecordingRunner::body("init"),
            RecordingRunner::body("cleanup"),
            SandboxStack::default(),
        );
        svc.sink = Arc::clone(&sink) as Arc<dyn LogSink>;
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let (sender, signals, run) = spawn_lane_run(vec![svc], reporter);

        // The alarm, then the park's re-announcement once the thread is joined.
        let crash = "crashed:svc:panicked: scripted panic in run";
        wait_for_count(&events, crash, 2);
        assert_eq!(
            *log.lock().unwrap(),
            ["init", "run", "cleanup"],
            "cleanup ran after the panicking run"
        );
        assert_eq!(
            count_of(&events, "paused:svc:true"),
            0,
            "the crash is not folded to a clean park; saw {:?}",
            *events.lock().unwrap()
        );
        // Parked `Stopped`, not left `Running` on the dead thread, so the `Start` re-arms.
        sender.send(ServiceControl::Start {
            name: "svc".into(),
            recipe: None,
        });
        wait_for_count(&events, "armed:svc", 2);

        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
        // The second arm parks on the exhausted script's `UntilStop` and cleans up on the drain.
        assert_eq!(
            *log.lock().unwrap(),
            ["init", "run", "cleanup", "init", "cleanup"]
        );
        assert_eq!(
            sink.texts(),
            vec!["[svc] trigger failed, stopping this service: panicked: scripted panic in run\n"],
        );
    }

    #[test]
    fn a_panicking_init_and_cleanup_still_park_the_service_crashed() {
        // The other two phases: a panicking `init` skips the drive as a faulted one does, and a
        // panicking `cleanup` after it is logged without swallowing the crash notice.
        let sink = RecordingSink::shared();
        let runner = RecordingRunner::panicking_on(&["init", "cleanup"]);
        let log = runner.log();
        let mut svc = recording_service(
            "svc",
            runner,
            vec![Tick::Elapsed, Tick::UntilStop],
            RecordingRunner::body("init"),
            RecordingRunner::body("cleanup"),
            SandboxStack::default(),
        );
        svc.sink = Arc::clone(&sink) as Arc<dyn LogSink>;
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let (_sender, signals, run) = spawn_lane_run(vec![svc], reporter);

        wait_for_count(&events, "crashed:svc:panicked: scripted panic in init", 2);
        assert_eq!(*log.lock().unwrap(), ["init", "cleanup"]);
        assert_eq!(
            count_of(&events, "armed:svc"),
            0,
            "a service whose init panicked never reads as armed"
        );
        assert_eq!(
            sink.texts(),
            vec![
                "[svc] on_start failed, skipping its work: panicked: scripted panic in init\n",
                "[svc] on_stop failed (best-effort, ignored): panicked: scripted panic in cleanup\n",
            ],
        );

        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
    }

    #[test]
    fn lifecycle_bodies_run_under_the_service_sandbox() {
        // §7: init/cleanup run under the SAME service sandbox stack as on_trigger.
        // The runner records each run's context sandbox; with the service's stack
        // stamped on the lifecycle base, both the init and cleanup runs must carry
        // a non-empty stack identical to the service's.
        let stack = confined_stack();
        let runner = RecordingRunner::new();
        let sandboxes = runner.sandbox_log();
        let svc = recording_service(
            "svc",
            runner,
            vec![Tick::UntilStop],
            RecordingRunner::body("init"),
            RecordingRunner::body("cleanup"),
            stack.clone(),
        );
        let supervisor = Supervisor::new(vec![svc]);
        let signals: Arc<dyn SignalSource + Send + Sync> = Arc::new(ScriptedSignals::new(1));
        let groups = MockProcessGroups::new();
        let notify = |_: &str| {};

        supervisor.run(&signals, &groups, &notify);

        let seen = sandboxes.lock().unwrap();
        // init and cleanup both ran (two records), each under the service stack.
        assert_eq!(seen.len(), 2, "init and cleanup each recorded one run");
        assert!(
            seen.iter().all(|s| *s == stack),
            "init/cleanup carry the service sandbox stack (§7)",
        );
    }

    // ---- Cleanup on graceful drain, stop-aware (ADR-0012 §6) ----------------
    //
    // These tests exercise the drain contract with a *real* interpreter behind
    // the runner, so a `sleep` in `cleanup` actually rides `Clock::wait(dur,
    // &ctx.stop)` (ADR-0009 §7) — the seam the §6 stop-awareness claim rests on.
    // They are deterministic via FakeClock + StopToken (no wall-clock): a
    // graceful drain pre-flips the loop stop, so a cleanup `UntilStop` wait
    // returns Interrupted at once instead of parking the drain thread. If cleanup
    // got a fresh/unflipped token, the `UntilStop` would block forever and the
    // test would hang — so a passing run is itself the stop-awareness proof.

    /// A [`StepsRunner`] that runs each lifecycle body through a **real**
    /// [`Interpreter`](crate::eval::Interpreter), so a `sleep` in a `cleanup`
    /// body actually rides `Clock::wait(dur, &ctx.stop)` — the seam §6
    /// stop-awareness depends on. Unlike [`RecordingRunner`] (which fakes a body
    /// as one tagged record), this one *interprets* the body verbatim, which is
    /// what makes the drain stop-awareness observable end to end through the
    /// supervisor bracket. The in-memory [`MockFs`] records each `delete_file`.
    struct InterpRunner {
        commands: MockCommands,
        fs: StdArc<MockFs>,
        worker: RecordingWorker,
        worktrees: MockWorktrees,
        process: MockProcessGroups,
        clock: FakeClock,
        unix: FakeUnixClock,
        host: FakeHost,
        random: FakeRandom,
        http: FakeHttp,
        workflows: Vec<Workflow>,
        agents: Vec<Agent>,
        sandboxes: Vec<(String, SandboxPolicy)>,
        skill_prep: crate::skills::SkillPrep,
        /// The body a run interprets; empty proceeds.
        on_trigger: Body,
        /// How long a run is held before its body, a duration fixture and no sequencer.
        hold: Duration,
        /// The context of every hook run through [`StepsRunner::run_hook`], in call order.
        hooks: Mutex<Vec<RunContext>>,
        /// The lanes a `with queue(…)` takes its place on, when the run has any.
        lanes: Option<StdArc<QueueRegistry>>,
        /// Whether a wait on the clock takes its time, as the daemon's does, instead of
        /// following the script of `clock`.
        real_waits: bool,
        /// The stop of every run, in call order.
        stops: Mutex<Vec<StopToken>>,
        /// The facts of every run, in call order.
        ended: Mutex<Vec<RunFacts>>,
    }

    impl InterpRunner {
        /// This runner taking the places of a `with queue(…)` on `lanes`.
        fn on_lanes(mut self, lanes: &StdArc<QueueRegistry>) -> Self {
            self.lanes = Some(StdArc::clone(lanes));
            self
        }

        /// This runner whose waits take their time, so a poll of a lock goes round as it does
        /// in the daemon.
        fn waiting_for_real(mut self) -> Self {
            self.real_waits = true;
            self
        }

        /// The stop of the run `n`, which has begun.
        fn stop_of(&self, n: usize) -> Option<StopToken> {
            lock(&self.stops).get(n).cloned()
        }

        /// The facts of the runs that have ended, in order.
        fn ended(&self) -> Vec<RunFacts> {
            lock(&self.ended).clone()
        }

        /// This runner with `on_trigger` as its run's body, held `hold` before it runs.
        fn running(mut self, on_trigger: Body, hold: Duration) -> Self {
            self.on_trigger = on_trigger;
            self.hold = hold;
            self
        }

        /// The context of every hook run, in call order.
        fn hooks(&self) -> Vec<RunContext> {
            lock(&self.hooks).clone()
        }

        /// A runner over a **shared** filesystem. Each service gets its own
        /// `InterpRunner`, so only one shared `MockFs` makes `deleted()` a single
        /// ordered marker log across services — which is how a cross-service *ordering*
        /// claim becomes observable.
        fn with_fs(clock: FakeClock, fs: StdArc<MockFs>) -> Self {
            Self {
                commands: MockCommands::new(),
                fs,
                worker: RecordingWorker::new(),
                worktrees: MockWorktrees::new(),
                process: MockProcessGroups::new(),
                clock,
                unix: FakeUnixClock::default(),
                host: FakeHost::default(),
                random: FakeRandom::default(),
                http: FakeHttp::default(),
                workflows: Vec::new(),
                agents: Vec::new(),
                sandboxes: Vec::new(),
                skill_prep: crate::skills::SkillPrep::default(),
                on_trigger: Body::default(),
                hold: Duration::ZERO,
                hooks: Mutex::new(Vec::new()),
                lanes: None,
                real_waits: false,
                stops: Mutex::new(Vec::new()),
                ended: Mutex::new(Vec::new()),
            }
        }

        fn interp(&self) -> crate::eval::Interpreter<'_> {
            let clock: &(dyn Clock + Sync) = if self.real_waits {
                &BoundedClock
            } else {
                &self.clock
            };
            let interp = crate::eval::Interpreter::new(
                &self.worker,
                &self.commands,
                &*self.fs,
                &self.worktrees,
                &self.workflows,
                &self.agents,
                &self.process,
                clock,
                &self.unix,
                &self.host,
                &self.random,
                &self.http,
                &self.sandboxes,
                &self.skill_prep,
            );
            match &self.lanes {
                Some(lanes) => interp.with_lanes(lanes),
                None => interp,
            }
        }
    }

    impl StepsRunner for InterpRunner {
        fn run_once(&self, base: &RunContext) -> Signal {
            self.run_once_facts(base).outcome
        }

        fn run_once_facts(&self, base: &RunContext) -> RunFacts {
            // No on_trigger runs in the drain tests; an empty body proceeds.
            thread::sleep(self.hold);
            lock(&self.stops).push(base.stop.clone());
            let facts = self.interp().run(&self.on_trigger, base);
            lock(&self.ended).push(facts.clone());
            facts
        }

        fn run_body(&self, base: &RunContext, body: &Body) -> Signal {
            // Interpret the lifecycle body for real against the supervisor-stamped
            // context, which carries this loop's stop (already flipped on drain).
            self.interp().run(body, base).outcome
        }

        fn run_hook(&self, base: &RunContext, body: &Body) -> Signal {
            lock(&self.hooks).push(base.clone());
            self.run_body(base, body)
        }
    }

    /// Builds a service driven by an [`InterpRunner`], whose `cleanup` runs through
    /// a real interpreter. `ticks` script the **trigger's** drive-loop clock; the
    /// runner's own [`FakeClock`] drives any `sleep` inside `init`/`cleanup`.
    fn interp_service(
        name: &str,
        runner: InterpRunner,
        ticks: Vec<Tick>,
        init: Body,
        cleanup: Body,
    ) -> SupervisedService {
        interp_service_over(name, StdArc::new(runner), ticks, init, cleanup)
    }

    /// [`interp_service`] over a runner the test keeps a handle on.
    fn interp_service_over(
        name: &str,
        runner: StdArc<InterpRunner>,
        ticks: Vec<Tick>,
        init: Body,
        cleanup: Body,
    ) -> SupervisedService {
        SupervisedService {
            name: name.to_owned(),
            configuration: None,
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            runner,
            clock: Arc::new(FakeClock::new(ticks)),
            init,
            cleanup,
            on_fail: Body::default(),
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: stdio_sink(),
            trace: TraceHandle::noop(),
            queue: None,
        }
    }

    // ---- a run that waits on a lane or a lock, under a drain or an abandon ---
    //
    // These drive the real supervisor and a real interpreter: a service's one run waits on a
    // lane or a lock the test holds, and the controls a reload's retire (`Stop`) and an
    // `afk stop --abandon` (`Stop`, then `Force`) send are dispatched for real. The run
    // waits on the clock as the daemon's does, so a lock is polled every 25ms.

    /// Spins until `cond` holds, up to a generous deadline: a regression that never gets
    /// there fails the deadline rather than hanging the suite.
    fn await_that(what: &str, cond: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !cond() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Runs the service `svc` whose one run is `with queue(heavy) { $ echo inside }`
    /// (`on_a_lane`) or `with fs.lock("/work/build.lock") { $ echo inside }`, the lane or the
    /// lock held by the test, through a reload's retire: `Stop`, which winds the run's token
    /// down. With `abandon` it goes on to `Force`, which `afk stop --abandon` sends and which
    /// cancels it. The run's token and facts are read back, and the wait is cut or let go as
    /// the control says.
    fn run_a_wait_under_a_retire(on_a_lane: bool, abandon: bool) {
        let lanes = StdArc::new(QueueRegistry::new());
        let lane = lanes.slot("heavy");
        let fs = StdArc::new(MockFs::new());
        fs.mkdir("/work");
        // What the run waits on is held by the test from before the run starts.
        let held_lane = on_a_lane.then(|| lane.hold());
        let held_lock = (!on_a_lane).then(|| fs.hold_lock("/work/build.lock"));
        let inside = vec![shell_stmt("echo inside")];
        let (block, cut) = if on_a_lane {
            (
                queue_stmt("heavy", inside),
                "stopped while waiting on queue heavy",
            )
        } else {
            (
                lock_stmt("/work/build.lock", inside),
                "stopped while waiting on lock /work/build.lock",
            )
        };
        let runner = StdArc::new(
            InterpRunner::with_fs(FakeClock::new([]), StdArc::clone(&fs))
                .on_lanes(&lanes)
                .waiting_for_real()
                .running(code_body(vec![block]), Duration::ZERO),
        );
        // The first beat is a run; the next parks the drive loop on its stop.
        let mut svc = interp_service_over(
            "svc",
            StdArc::clone(&runner),
            vec![Tick::Elapsed, Tick::UntilStop],
            Body::default(),
            Body::default(),
        );
        svc.on_fail = crate::testutil::shell_body("echo on_fail");
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let (sender, inbox) = control_channel();
        let supervisor = Supervisor::new(vec![svc])
            .with_reporter(reporter)
            .with_control(Some(inbox));
        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let run = thread::spawn(move || {
            supervisor.run(&sig_for_run, &MockProcessGroups::new(), &|_| {});
        });

        let waits = || {
            if on_a_lane {
                lane.waiting() == 1
            } else {
                !fs.lock_calls().is_empty()
            }
        };
        await_that("the run to wait", waits);
        let stop = runner.stop_of(0).expect("the run began");
        let stop_token = StopToken::new();
        // As autoscale's retire sends it, `Stop` and then `Remove` once it has settled.
        sender.send(ServiceControl::Stop("svc".into()));
        assert!(
            await_stop_flip(&stop),
            "the Stop wound the run's token down"
        );
        assert!(
            stop.is_stopped() && !stop.is_cancelled(),
            "a retire winds the token down and never cancels it: {stop:?}"
        );

        if abandon {
            // Cut at once, whatever the retire left of the wait.
            sender.send(ServiceControl::Force("svc".into()));
            await_that("the cut run to end", || !runner.ended().is_empty());
            assert!(stop.is_cancelled(), "a Force cancels the token: {stop:?}");
            let ended = runner.ended();
            let Signal::Fault(reason) = &ended[0].outcome else {
                panic!("a cut wait is a fault: {:?}", ended[0].outcome);
            };
            assert!(reason.ends_with(cut), "{reason}");
            assert_eq!(ended[0].verdict(), RunVerdict::Stopped);
            wait_for(&events, "run_stopped:svc");
            wait_for(&events, "paused:svc:true");
            assert_eq!(
                runner.commands.seen(),
                Vec::<String>::new(),
                "neither the block nor on_fail ran"
            );
            drop((held_lane, held_lock));
        } else {
            // Several polls of the lane (50ms) and of the lock (25ms) under the wound-down
            // token: the run is still waiting for its place, its block not run.
            thread::sleep(crate::sync::STOP_POLL * 4);
            assert!(waits(), "a retire cut the wait");
            assert!(runner.ended().is_empty(), "{:?}", runner.ended());
            assert_eq!(runner.commands.seen(), Vec::<String>::new());
            assert!(!stop.is_cancelled());
            // The lane or the lock frees: the run takes it and finishes.
            drop((held_lane, held_lock));
            wait_for(&events, "run_ok:svc");
            wait_for(&events, "paused:svc:true");
            assert_eq!(runner.commands.seen(), ["echo inside"]);
            let ended = runner.ended();
            assert_eq!(ended.len(), 1);
            assert_eq!(ended[0].verdict(), RunVerdict::Ok);
            assert!(
                stop.is_stopped() && !stop.is_cancelled(),
                "the run finished under a token wound down and never cancelled: {stop:?}"
            );
        }
        // The service has settled stopped, so the retire's `Remove` drops it.
        assert_eq!(
            awaited(&sender, ServiceControl::Remove("svc".into()), &stop_token),
            LifecycleOutcome::Completed
        );
        signals.release();
        run.join().unwrap();
        assert_eq!((lane.held(), lane.waiting()), (0, 0));
    }

    #[test]
    fn a_reload_retire_leaves_a_run_waiting_on_a_lane_to_take_its_place_and_finish_ok() {
        run_a_wait_under_a_retire(true, false);
    }

    #[test]
    fn an_abandon_cuts_a_retired_runs_wait_on_a_lane_at_once_and_it_ends_stopped() {
        run_a_wait_under_a_retire(true, true);
    }

    #[test]
    fn a_reload_retire_leaves_a_run_waiting_on_a_lock_to_take_it_and_finish_ok() {
        run_a_wait_under_a_retire(false, false);
    }

    #[test]
    fn an_abandon_cuts_a_retired_runs_wait_on_a_lock_at_once_and_it_ends_stopped() {
        run_a_wait_under_a_retire(false, true);
    }

    // ---- ADR-0024 observer seam --------------------------------------------

    #[test]
    fn reporter_sees_armed_then_run_started_then_run_ok() {
        // A scripted Elapsed run through the decorator emits, in order:
        // service_armed (init succeeded → trigger arms), run_started, run_ok. The
        // graceful drain then settles the card per service (ADR-0026 quit frame), so a
        // terminal `paused:svc:true` follows the run cycle as the drained thread joins.
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let svc = service("svc", vec![Tick::Elapsed, Tick::UntilStop]);
        let supervisor = Supervisor::new(vec![svc]).with_reporter(reporter);
        let signals: Arc<dyn SignalSource + Send + Sync> = Arc::new(ScriptedSignals::new(1));
        let groups = MockProcessGroups::new();
        let notify = |_: &str| {};

        supervisor.run(&signals, &groups, &notify);

        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "armed:svc".to_owned(),
                "run_started:svc".to_owned(),
                "run_ok:svc".to_owned(),
                "paused:svc:true".to_owned(),
            ],
        );
    }

    #[test]
    fn init_fault_emits_service_crashed_and_never_armed() {
        // §2c: an init fault skips the drive entirely, so `service_armed` is NEVER
        // emitted; instead the supervisor emits `service_crashed` so the dashboard
        // renders the service in the terminal `crashed` alarm (a restart recovers it).
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let sink = RecordingSink::shared();
        let runner = RecordingRunner::faulting_on("init");
        let mut svc = recording_service(
            "svc",
            runner,
            vec![Tick::Elapsed, Tick::UntilStop],
            RecordingRunner::body("init"),
            RecordingRunner::body("cleanup"),
            SandboxStack::default(),
        );
        svc.sink = Arc::clone(&sink) as Arc<dyn LogSink>;
        let supervisor = Supervisor::new(vec![svc]).with_reporter(reporter);
        let signals: Arc<dyn SignalSource + Send + Sync> = Arc::new(ScriptedSignals::new(1));
        let groups = MockProcessGroups::new();
        let notify = |_: &str| {};

        supervisor.run(&signals, &groups, &notify);

        // The operator's copy names the slot (§1.4), byte for byte.
        assert_eq!(
            sink.texts(),
            vec!["[svc] on_start failed, skipping its work: scripted fault in init\n"],
        );

        let seen = events.lock().unwrap();
        assert!(
            !seen.iter().any(|e| e == "armed:svc"),
            "init faulted ⇒ never armed, got {seen:?}"
        );
        // And no run ran either (the drive was gated).
        assert!(!seen.iter().any(|e| e.starts_with("run_started")));
        // The involuntary exit is surfaced as a crash carrying the init-fault reason.
        assert!(
            seen.iter().any(|e| e.starts_with("crashed:svc:")),
            "init faulted ⇒ emits service_crashed, got {seen:?}"
        );
    }

    /// Records the `elapsed` span the run-completion events carried, so a test can
    /// assert the duration `run_once_facts` stamps *is* the one handed to
    /// `run_ok`/`run_failed`, and the order the run's name and end arrived in — a private
    /// recorder for this one assertion (per the single-exact-match-vector rule, not the
    /// shared `RecordingReporter`).
    #[derive(Default)]
    struct RunSpanRecorder {
        ok: Mutex<Option<Duration>>,
        failed: Mutex<Option<Duration>>,
        ends: Mutex<Vec<String>>,
    }

    impl Reporter for RunSpanRecorder {
        fn service_armed(&self, _service: &str) {}
        fn service_paused(&self, _service: &str, _paused: bool) {}
        fn service_stopping(&self, _service: &str) {}
        fn run_started(&self, _service: &str) {}
        fn run_named(&self, service: &str, run: &str) {
            self.ends
                .lock()
                .unwrap()
                .push(format!("run_named:{service}:{run}"));
        }
        fn step_entered(&self, _service: &str, _breadcrumb: &str) {}
        fn run_ok(&self, service: &str, elapsed: Duration) {
            *self.ok.lock().unwrap() = Some(elapsed);
            self.ends.lock().unwrap().push(format!("run_ok:{service}"));
        }
        fn run_failed(&self, service: &str, _reason: &str, elapsed: Duration) {
            *self.failed.lock().unwrap() = Some(elapsed);
            self.ends
                .lock()
                .unwrap()
                .push(format!("run_failed:{service}"));
        }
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

    /// An inner runner that returns crafted [`RunFacts`] (as the real `ServiceRunner`
    /// would — with `duration` left `ZERO` for the `ReportingRunner` to stamp) after a
    /// brief pause, so the bracketed span is provably non-zero.
    struct CraftedFactsRunner(RunFacts);

    impl StepsRunner for CraftedFactsRunner {
        fn run_once(&self, base: &RunContext) -> Signal {
            self.run_once_facts(base).outcome
        }
        fn run_once_facts(&self, _base: &RunContext) -> RunFacts {
            // A duration fixture, not a sequencer: it orders no two threads. The
            // assertion is only that the measured span is non-zero, and host load can
            // only lengthen this pause — never shorten it — so there is no schedule
            // under which it passes for the wrong reason.
            thread::sleep(Duration::from_millis(2));
            self.0.clone()
        }
        fn run_body(&self, _base: &RunContext, _body: &Body) -> Signal {
            Signal::Proceed
        }
    }

    fn reporting_runner_over(
        inner: Arc<dyn StepsRunner + Send + Sync>,
        reporter: Arc<RunSpanRecorder>,
    ) -> ReportingRunner {
        let (control, _rx) = control_channel();
        ReportingRunner::new(
            inner,
            ReportHandle::new(reporter, "svc"),
            stdio_sink(),
            ControlHandle::new(control, Roster::default()),
            "svc".to_owned(),
            None,
            TraceHandle::noop(),
            false,
        )
    }

    #[test]
    fn run_once_facts_stamps_the_run_span_it_reports() {
        // The one run bracket measures the span, hands it to `run_ok` (or `run_failed`
        // on a fault, with the `Fault` outcome intact), AND stamps it onto the facts it
        // returns: the returned duration *is* the reported one. The inner runner's
        // cost/turns/tokens aggregate rides through untouched, and so does the run name
        // the ServiceRunner stamped one layer down (the two stamps are on disjoint
        // fields, ADR-0064), so a faulting run still names the run.log that
        // holds the fault for an `on_fail` comment. The run is named to the reporter before
        // its end, and a run whose facts name no run dir names nothing.
        let rows = [
            (
                Signal::Proceed,
                1.25,
                Some(4),
                Some(90),
                Some("260722-141802-card-IZBI0GeQ-1"),
                vec!["run_named:svc:260722-141802-card-IZBI0GeQ-1", "run_ok:svc"],
            ),
            (
                Signal::Fault("boom — 失败".into()),
                0.0,
                None,
                None,
                Some("260722-141802-card-IZBI0GeQ-2"),
                vec![
                    "run_named:svc:260722-141802-card-IZBI0GeQ-2",
                    "run_failed:svc",
                ],
            ),
            (
                Signal::Fault("refused before the run began".into()),
                0.0,
                None,
                None,
                None,
                vec!["run_failed:svc"],
            ),
        ];
        for (outcome, cost, turns, tokens, run_id, ends) in rows {
            let recorder = Arc::new(RunSpanRecorder::default());
            let inner = Arc::new(CraftedFactsRunner(RunFacts {
                outcome: outcome.clone(),
                duration: Duration::ZERO,
                cost,
                turns,
                tokens,
                run_id: run_id.map(str::to_owned),
                parked: false,
                stopped: false,
            }));
            let runner = reporting_runner_over(inner, Arc::clone(&recorder));
            let facts = runner.run_once_facts(&base());

            assert!(facts.duration > Duration::ZERO, "the run span is measured");
            let reported = (
                *recorder.ok.lock().unwrap(),
                *recorder.failed.lock().unwrap(),
            );
            let expected = match outcome {
                Signal::Fault(_) => (None, Some(facts.duration)),
                _ => (Some(facts.duration), None),
            };
            assert_eq!(
                reported, expected,
                "{run_id:?}: returned span == the one reported"
            );
            assert_eq!(
                *recorder.ends.lock().unwrap(),
                ends,
                "{run_id:?}: the run is named before it ends"
            );
            assert_eq!(
                (
                    facts.outcome,
                    facts.cost,
                    facts.turns,
                    facts.tokens,
                    facts.run_id.as_deref()
                ),
                (outcome, cost, turns, tokens, run_id),
            );
        }
    }

    #[test]
    fn a_run_on_a_claimed_item_names_it_right_after_its_start_and_no_other_run_names_one() {
        let item = Item::new("ENG-1718", "linear:ENG-1718");
        for (payload, want) in [
            (
                Some(Payload::Item(item)),
                vec!["run_started:svc", "run_item:svc:ENG-1718", "run_ok:svc"],
            ),
            (
                Some(Payload::Changes(vec!["src/監視.rs".to_owned()])),
                vec!["run_started:svc", "run_ok:svc"],
            ),
            (None, vec!["run_started:svc", "run_ok:svc"]),
        ] {
            let recorder = Arc::new(RecordingReporter::new().recording_items());
            let (control, _rx) = control_channel();
            let runner = ReportingRunner::new(
                Arc::new(CraftedFactsRunner(RunFacts::none())),
                recorder.handle("svc"),
                stdio_sink(),
                ControlHandle::new(control, Roster::default()),
                "svc".to_owned(),
                None,
                TraceHandle::noop(),
                false,
            );
            let mut base = base();
            base.payload = payload.clone();
            runner.run_once_facts(&base);
            assert_eq!(recorder.snapshot(), want, "{payload:?}");
        }
    }

    // ---- service `stop_on_error` seam --------------------------------------

    /// The fault reason the `stop_on_error` seam tests carry: a real toolchain failure,
    /// not a `boom` placeholder — multi-line, non-ASCII, and punctuated, so the
    /// `format!` into [`fault_line`] and the sink's own `[name] … \n` framing are
    /// exercised on a reason that would expose any trimming, splitting, or
    /// single-line assumption on the way through.
    const FAULT_REASON: &str = "cargo test failed\n  ✗ 3 tests · 无法编译 `afkd-engine`";

    /// The pieces one `stop_on_error` seam assertion needs: a [`ReportingRunner`] over
    /// `inner` carrying the policy, the receiver the enqueued [`ServiceControl::Stop`]
    /// lands on, the service's own capturing sink, and the reporter that still has to
    /// see its run events. Named `svc`, like the sibling `reporting_runner_over`.
    fn fault_stop_rig(
        inner: Arc<dyn StepsRunner + Send + Sync>,
        stop_on_error: bool,
    ) -> (
        ReportingRunner,
        mpsc::Receiver<ControlRequest>,
        Arc<RecordingSink>,
        Arc<RecordingReporter>,
    ) {
        let (control, rx) = control_channel();
        let sink = RecordingSink::shared();
        let reporter = RecordingReporter::shared();
        let runner = ReportingRunner::new(
            inner,
            reporter.handle("svc"),
            Arc::clone(&sink) as Arc<dyn LogSink>,
            ControlHandle::new(control, Roster::default()),
            "svc".to_owned(),
            None,
            TraceHandle::noop(),
            stop_on_error,
        );
        (runner, rx, sink, reporter)
    }

    /// Every command the rig's receiver holds, drained without blocking and rendered
    /// through `ServiceControl`'s own `Debug` (`Stop("svc")`) — the enum is not `PartialEq`
    /// (it carries an opaque recipe), and the hand-written `Debug` is exactly the
    /// variant-plus-service rendering these assertions are about.
    fn drain(rx: &mpsc::Receiver<ControlRequest>) -> Vec<String> {
        rx.try_iter()
            .map(|req| format!("{:?}", req.command))
            .collect()
    }

    /// The `stop_on_error` seam, one row per (flag, entry, signal) → (controls drained,
    /// the service's own sink, reporter events). A faulted run under the flag
    /// enqueues **exactly one** `Stop` naming this service (the drive loops are
    /// untouched, so this one bracket is where every trigger kind's run acquires the
    /// policy). The stop explains itself in exactly one line on the service's own
    /// `Stderr` stream, carrying the reason verbatim, embedded newline and all, so an
    /// operator can tell a fault-stopped card from one they stopped. A run that
    /// proceeds or breaks (a body's own early exit, not a fault) enqueues nothing.
    /// Without the flag a faulted run is byte-for-byte a plain faulted run, which is what
    /// makes the `Stop` and the line attributable to the flag rather than the fault. It is
    /// `run` only, by construction: `run_body`, the entry `init` and `cleanup` take, has no
    /// fault arm, so a faulting lifecycle body enqueues nothing and emits no run event.
    #[test]
    fn stop_on_error_stops_only_on_a_faulted_run() {
        enum Entry {
            Run(Signal),
            Body(&'static str),
        }
        let fault = || Signal::Fault(FAULT_REASON.to_owned());
        let line = format!("[svc] stopped after a faulted run: {FAULT_REASON}\n");
        let stop = || vec![r#"Stop("svc")"#.to_owned()];
        let failed = format!("run_failed:svc:{FAULT_REASON}");
        let rows = [
            (
                "fault, on",
                true,
                Entry::Run(fault()),
                stop(),
                vec![(LogStream::Stderr, line)],
                vec!["run_started:svc", &failed],
            ),
            (
                "proceed, on",
                true,
                Entry::Run(Signal::Proceed),
                vec![],
                vec![],
                vec!["run_started:svc", "run_ok:svc"],
            ),
            (
                "break, on",
                true,
                Entry::Run(Signal::Break),
                vec![],
                vec![],
                vec!["run_started:svc", "run_ok:svc"],
            ),
            (
                "fault, off",
                false,
                Entry::Run(fault()),
                vec![],
                vec![],
                vec!["run_started:svc", &failed],
            ),
            (
                "init fault, on",
                true,
                Entry::Body("init"),
                vec![],
                vec![],
                vec![],
            ),
            (
                "cleanup, on",
                true,
                Entry::Body("cleanup"),
                vec![],
                vec![],
                vec![],
            ),
        ];
        for (label, flag, entry, controls, lines, events) in rows {
            let (outcome, expected) = match entry {
                Entry::Run(signal) => {
                    let inner = Arc::new(ScriptRunner::new([signal.clone()]));
                    let (runner, rx, sink, reporter) = fault_stop_rig(inner, flag);
                    ((runner.run_once(&base()), rx, sink, reporter), signal)
                }
                Entry::Body(tag) => {
                    let inner = Arc::new(RecordingRunner::faulting_on("init"));
                    let (runner, rx, sink, reporter) = fault_stop_rig(inner, flag);
                    let signal = runner.run_body(&base(), &RecordingRunner::body(tag));
                    let expected = if tag == "init" {
                        signal.clone()
                    } else {
                        Signal::Proceed
                    };
                    ((signal, rx, sink, reporter), expected)
                }
            };
            let (signal, rx, sink, reporter) = outcome;
            assert_eq!(signal, expected, "{label}");
            assert_eq!(
                (drain(&rx), sink.stream_texts(), reporter.snapshot()),
                (
                    controls,
                    lines,
                    events.iter().map(ToString::to_string).collect()
                ),
                "{label}"
            );
        }
    }

    /// A faulting run its trigger parks, taken through `run_once_settled`, is reported as
    /// parked and never as failed, and it does not stop a `stop_on_error` service: parking
    /// is no fault. With the trigger's verdict `false` the same run is a plain failure.
    #[test]
    fn a_run_its_trigger_parks_is_reported_parked_and_stops_nothing() {
        let failed = format!("run_failed:svc:{FAULT_REASON}");
        let rows = [
            ("parked", true, vec!["run_started:svc", "run_parked:svc"]),
            ("not parked", false, vec!["run_started:svc", &failed]),
        ];
        for (label, parks, events) in rows {
            let inner = Arc::new(CraftedFactsRunner(RunFacts::of(Signal::Fault(
                FAULT_REASON.to_owned(),
            ))));
            let (runner, rx, sink, reporter) = fault_stop_rig(inner, true);
            let calls = std::cell::Cell::new(0);
            let facts = runner.run_once_settled(&base(), &|_| {
                calls.set(calls.get() + 1);
                parks
            });
            assert_eq!(calls.get(), 1, "{label}: the verdict is taken once");
            assert_eq!(facts.parked, parks, "{label}");
            assert_eq!(
                reporter.snapshot(),
                events.iter().map(ToString::to_string).collect::<Vec<_>>(),
                "{label}"
            );
            let (controls, lines) = if parks {
                (vec![], vec![])
            } else {
                (
                    vec![r#"Stop("svc")"#.to_owned()],
                    vec![(
                        LogStream::Stderr,
                        format!("[svc] stopped after a faulted run: {FAULT_REASON}\n"),
                    )],
                )
            };
            assert_eq!(
                (drain(&rx), sink.stream_texts()),
                (controls, lines),
                "{label}"
            );
        }
    }

    /// A run a stop cut while it waited for a lane or a lock carries a fault, and is reported
    /// as stopped, never as failed: the service's `on_fail` body does not run and a
    /// `stop_on_error` service is sent no stop, for the stop is no fault of the run.
    #[test]
    fn a_run_a_stop_cut_while_it_waited_is_reported_stopped_and_runs_no_on_fail() {
        let mut stopped = RunFacts::of(Signal::Fault(
            "daemon.afk:4: stopped while waiting on queue heavy".to_owned(),
        ));
        stopped.stopped = true;
        let inner = HookedFactsRunner::over(stopped);
        let (control, rx) = control_channel();
        let sink = RecordingSink::shared();
        let reporter = RecordingReporter::shared();
        let runner = ReportingRunner::new(
            Arc::clone(&inner) as Arc<dyn StepsRunner + Send + Sync>,
            reporter.handle("svc"),
            Arc::clone(&sink) as Arc<dyn LogSink>,
            ControlHandle::new(control, Roster::default()),
            "svc".to_owned(),
            None,
            TraceHandle::noop(),
            true,
        )
        .with_on_fail(RecordingRunner::body("on_fail"));

        let facts = runner.run_once_settled(&base(), &|_| false);

        assert_eq!(facts.verdict(), RunVerdict::Stopped);
        assert_eq!(
            reporter.snapshot(),
            ["run_started:svc", "run_stopped:svc"],
            "stopped, not failed"
        );
        assert!(inner.hooks().is_empty(), "on_fail ran for a stopped run");
        assert_eq!(
            (drain(&rx), sink.stream_texts()),
            (vec![], vec![]),
            "no stop was sent"
        );
    }

    // ---- a service's `on_fail` ---------------------------------------------

    /// An inner runner returning crafted [`RunFacts`] that records the context of every
    /// hook it is asked to run, and faults them when `hook_fault` is set.
    struct HookedFactsRunner {
        facts: RunFacts,
        hooks: Mutex<Vec<RunContext>>,
        hook_fault: Option<String>,
    }

    impl HookedFactsRunner {
        fn over(facts: RunFacts) -> Arc<Self> {
            Arc::new(Self {
                facts,
                hooks: Mutex::new(Vec::new()),
                hook_fault: None,
            })
        }

        fn hooks(&self) -> Vec<RunContext> {
            self.hooks.lock().unwrap().clone()
        }
    }

    impl StepsRunner for HookedFactsRunner {
        fn run_once(&self, _base: &RunContext) -> Signal {
            self.facts.outcome.clone()
        }
        fn run_once_facts(&self, _base: &RunContext) -> RunFacts {
            self.facts.clone()
        }
        fn run_body(&self, _base: &RunContext, _body: &Body) -> Signal {
            Signal::Proceed
        }
        fn run_hook(&self, base: &RunContext, _body: &Body) -> Signal {
            self.hooks.lock().unwrap().push(base.clone());
            self.hook_fault
                .clone()
                .map_or(Signal::Proceed, Signal::Fault)
        }
    }

    /// The facts of a run that ended in `outcome` in the run dir `run_id`.
    fn facts_of(outcome: Signal, run_id: &str) -> RunFacts {
        RunFacts::of(outcome).with_run_id(run_id)
    }

    #[test]
    fn a_run_a_dollar_line_timed_out_runs_on_fail_with_the_fault_and_the_span() {
        // The only timeout that faults a run is a `$` line's fixed bound: the mock command
        // reports it, and the real interpreter turns it into the run's fault. The run is
        // held 20ms as a duration fixture, so the span is provably at least that.
        let interp = StdArc::new(
            InterpRunner::with_fs(FakeClock::new([]), StdArc::new(MockFs::new())).running(
                crate::testutil::shell_body("sleep 900"),
                Duration::from_millis(20),
            ),
        );
        interp
            .commands
            .push(crate::command::CommandStatus::timed_out());
        let (control, _rx) = control_channel();
        let runner = ReportingRunner::new(
            Arc::clone(&interp) as Arc<dyn StepsRunner + Send + Sync>,
            RecordingReporter::shared().handle("svc"),
            stdio_sink(),
            ControlHandle::new(control, Roster::default()),
            "svc".to_owned(),
            None,
            TraceHandle::noop(),
            false,
        )
        .with_on_fail(RecordingRunner::body("echo failed"));
        let mut with_payload = base();
        with_payload.payload = Some(Payload::Changes(vec!["src/日本.rs".to_owned()]));

        let facts = runner.run_once_facts(&with_payload);

        let Signal::Fault(reason) = &facts.outcome else {
            panic!("the run faults: {:?}", facts.outcome);
        };
        assert!(
            reason.ends_with("command failed: sleep 900 (timed out after 10m)"),
            "{reason}"
        );
        assert!(facts.duration >= Duration::from_millis(20), "{facts:?}");
        let hooks = interp.hooks();
        assert_eq!(hooks.len(), 1, "one hook for the one faulted run");
        assert_eq!(
            hooks[0].post_run,
            Some(PostRun {
                ok: false,
                duration: facts.duration,
                error: reason.clone(),
            })
        );
        assert_eq!(hooks[0].payload, None, "the hook is passed no payload");
        assert_eq!(hooks[0].slot_values, Vec::<Value>::new());
    }

    #[test]
    fn on_fail_runs_once_after_each_fault_and_after_nothing_else() {
        type Row = (&'static str, RunFacts, bool, bool);
        // The trigger's verdict, `parks`, parks it: the run faulted but is not a failed one.
        let parked = facts_of(Signal::Fault("daemon.afk:4: parked — 保留".into()), "r3");
        let rows: [Row; 5] = [
            (
                "a fail",
                facts_of(Signal::Fault("daemon.afk:3: fail — 失敗".into()), "r1"),
                false,
                false,
            ),
            (
                "a runtime error",
                facts_of(
                    Signal::Fault("daemon.afk:7: index 5 is out of range for a list of 2".into()),
                    "r2",
                ),
                false,
                false,
            ),
            ("a good run", facts_of(Signal::Proceed, "r4"), false, false),
            ("a parked fault", parked, true, false),
            (
                "a refused run",
                facts_of(Signal::Fault("never ran".into()), "r5"),
                false,
                true,
            ),
        ];
        for (label, facts, parks, refused) in rows {
            let inner = HookedFactsRunner::over(facts.clone());
            let reporter = RecordingReporter::shared();
            let (control, _rx) = control_channel();
            let mut runner = ReportingRunner::new(
                Arc::clone(&inner) as Arc<dyn StepsRunner + Send + Sync>,
                reporter.handle("svc"),
                stdio_sink(),
                ControlHandle::new(control, Roster::default()),
                "svc".to_owned(),
                None,
                TraceHandle::noop(),
                false,
            )
            .with_on_fail(RecordingRunner::body("on_fail"));
            if refused {
                let latch = Arc::new(InFlight::new(reporter.handle("svc")));
                assert_eq!(latch.retire(&StopToken::new()), Retire::Now);
                runner = runner.with_in_flight(latch);
            }
            let mut start = base();
            start.payload = Some(Payload::Item(Item::new("ENG-1", "linear:ENG-1")));
            start.slot_values.push(Value::Str("kanban".into()));
            let got = runner.run_once_settled(&start, &|_| parks);
            let hooks = inner.hooks();
            let want = usize::from(!parks && !refused && matches!(facts.outcome, Signal::Fault(_)));
            assert_eq!(hooks.len(), want, "{label}");
            for hook in hooks {
                assert_eq!(
                    hook.post_run,
                    Some(PostRun {
                        ok: false,
                        duration: got.duration,
                        error: match &facts.outcome {
                            Signal::Fault(reason) => reason.clone(),
                            other => panic!("{label}: {other:?}"),
                        },
                    }),
                    "{label}: its own fault text"
                );
                assert_eq!((hook.payload, hook.slot_values.len()), (None, 0), "{label}");
                assert_eq!(
                    hook.scratch_dir,
                    start.scratch_dir.join(facts.run_id.as_deref().unwrap()),
                    "{label}: the failed run's own dir"
                );
                assert_eq!(
                    hook.run_token.as_str(),
                    format!("{}-on_fail", facts.run_id.as_deref().unwrap()),
                    "{label}"
                );
                assert_eq!(hook.service.as_deref(), Some("svc"), "{label}: stamped");
            }
        }
    }

    #[test]
    fn a_stop_on_error_service_runs_on_fail_after_the_run_and_before_cleanup() {
        let runner = RecordingRunner::faulting_on("run");
        let log = runner.log();
        let sink = RecordingSink::shared();
        let mut svc = fault_policy_service(
            "hot",
            runner,
            vec![Tick::Elapsed, Tick::UntilStop],
            true,
            &sink,
        );
        svc.on_fail = RecordingRunner::body("on_fail");
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let supervisor = Supervisor::new(vec![svc]).with_reporter(reporter);
        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(&sig_for_run, groups_for_run.as_ref(), &|_| {}));

        wait_for(&events, "paused:hot:true");
        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);

        assert_eq!(
            *log.lock().unwrap(),
            ["init", "run", "on_fail", "cleanup"],
            "on_fail runs after its run and before the stop's cleanup"
        );
    }

    #[test]
    fn a_fault_in_on_fail_is_logged_once_and_never_runs_it_again() {
        let inner = Arc::new(HookedFactsRunner {
            facts: facts_of(Signal::Fault("daemon.afk:3: fail".into()), "r1"),
            hooks: Mutex::new(Vec::new()),
            hook_fault: Some("daemon.afk:9: notify.sh: command failed (exit status 1)".into()),
        });
        let (runner, rx, sink, _reporter) = fault_stop_rig(
            Arc::clone(&inner) as Arc<dyn StepsRunner + Send + Sync>,
            true,
        );
        let runner = runner.with_on_fail(RecordingRunner::body("on_fail"));

        let facts = runner.run_once_facts(&base());

        assert_eq!(facts.outcome, Signal::Fault("daemon.afk:3: fail".into()));
        assert_eq!(inner.hooks().len(), 1, "no second call");
        assert_eq!(
            sink.stream_texts(),
            vec![
                (
                    LogStream::Stderr,
                    "[svc] on_fail failed: daemon.afk:9: notify.sh: command failed (exit status 1)\n"
                        .to_owned()
                ),
                (
                    LogStream::Stderr,
                    "[svc] stopped after a faulted run: daemon.afk:3: fail\n".to_owned()
                ),
            ],
            "one line for the hook, then the stop's own"
        );
        assert_eq!(drain(&rx), [r#"Stop("svc")"#.to_owned()]);
    }

    #[test]
    fn a_faulted_init_never_runs_on_fail() {
        let inner = Arc::new(RecordingRunner::faulting_on("init"));
        let log = inner.log();
        let (runner, rx, sink, reporter) = fault_stop_rig(
            Arc::clone(&inner) as Arc<dyn StepsRunner + Send + Sync>,
            true,
        );
        let runner = runner.with_on_fail(RecordingRunner::body("on_fail"));

        let signal = runner.run_body(&base(), &RecordingRunner::body("init"));

        assert!(matches!(signal, Signal::Fault(_)));
        assert_eq!(*log.lock().unwrap(), ["init"], "no on_fail after init");
        assert_eq!(
            (drain(&rx), sink.texts(), reporter.snapshot()),
            (vec![], Vec::<String>::new(), Vec::<String>::new())
        );
    }

    /// A service carrying the `stop_on_error` policy under test, with tagged
    /// `init`/`cleanup` bodies and its **own** capturing sink so an end-to-end
    /// assertion reads the operator-visible diagnostic as well as the tag log. The
    /// [`recording_service`] sibling, plus the two knobs this section is about.
    fn fault_policy_service(
        name: &str,
        runner: RecordingRunner,
        ticks: Vec<Tick>,
        stop_on_error: bool,
        sink: &Arc<RecordingSink>,
    ) -> SupervisedService {
        SupervisedService {
            name: name.to_owned(),
            configuration: None,
            autostart: true,
            stop_on_error,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            runner: Arc::new(runner),
            clock: Arc::new(FakeClock::new(ticks)),
            init: RecordingRunner::body("init"),
            cleanup: RecordingRunner::body("cleanup"),
            on_fail: Body::default(),
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: Arc::clone(sink) as Arc<dyn LogSink>,
            trace: TraceHandle::noop(),
            queue: None,
        }
    }

    /// End to end through the supervisor: an interval service whose `run` always
    /// faults runs **once** under `stop_on_error true`, runs `cleanup` exactly once,
    /// and parks `Stopped`, while its `false` twin, under one supervisor and the same
    /// always-faulting runner, chews through its whole scripted tick script. The twin is
    /// the load-bearing half: without it a bug that stopped *every* service after a fault
    /// would still pass. The flag survives a re-arm. The policy rides the retained
    /// [`ReportingRunner`] that `build_retained` wraps once, so a `Start` on the
    /// fault-stopped service re-runs `init`, runs, faults, and stops again: a second
    /// identical `init → run → cleanup` cycle, and a second diagnostic line.
    #[test]
    fn a_stop_on_error_service_whose_run_always_faults_parks_stopped_after_one_run() {
        let hot_runner = RecordingRunner::faulting_on("run");
        let hot_log = hot_runner.log();
        let hot_sink = RecordingSink::shared();
        let hot = fault_policy_service(
            "hot",
            hot_runner,
            // One run, then a park the enqueued `Stop` ends; the re-arm shares the script.
            vec![
                Tick::Elapsed,
                Tick::UntilStop,
                Tick::Elapsed,
                Tick::UntilStop,
            ],
            true,
            &hot_sink,
        );

        let cold_runner = RecordingRunner::faulting_on("run");
        let cold_log = cold_runner.log();
        let cold_sink = RecordingSink::shared();
        let cold = fault_policy_service(
            "cold",
            cold_runner,
            // Three runs; the exhausted script then parks until the graceful drain.
            vec![Tick::Elapsed, Tick::Elapsed, Tick::Elapsed],
            false,
            &cold_sink,
        );

        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let (sender, inbox) = control_channel();
        let supervisor = Supervisor::new(vec![hot, cold])
            .with_reporter(reporter)
            .with_control(Some(inbox));

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(&sig_for_run, groups_for_run.as_ref(), &|_| {}));

        // The fault-stop lands without anyone asking for it: `hot` parks while the run
        // is still going, and `cold` keeps running right through it.
        wait_for(&events, "paused:hot:true");
        wait_for_count(&cold_log, "run", 3);
        sender.send(ServiceControl::Start {
            name: "hot".into(),
            recipe: None,
        });
        wait_for_count(&events, "paused:hot:true", 2);

        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);

        assert_eq!(
            *hot_log.lock().unwrap(),
            ["init", "run", "cleanup", "init", "run", "cleanup"],
            "one run per arm, and cleanup exactly once on each way out",
        );
        assert_eq!(
            *cold_log.lock().unwrap(),
            ["init", "run", "run", "run", "cleanup"],
            "the `false` twin keeps running",
        );
        // And each stop explains itself in `hot`'s own scrollback; the twin's is silent.
        assert_eq!(
            hot_sink.stream_texts(),
            vec![
                (
                    LogStream::Stderr,
                    "[hot] stopped after a faulted run: scripted fault in run\n".to_owned()
                );
                2
            ]
        );
        assert_eq!(cold_sink.texts(), Vec::<String>::new());
    }

    #[test]
    fn no_services_drains_immediately_on_interrupt() {
        let supervisor = Supervisor::new(Vec::new());
        let signals: Arc<dyn SignalSource + Send + Sync> = Arc::new(ScriptedSignals::new(1));
        let groups = MockProcessGroups::new();
        let notify = |_: &str| {};

        let outcome = supervisor.run(&signals, &groups, &notify);

        assert_eq!(outcome, Shutdown::Graceful);
        assert!(!groups.killed());
    }

    // ---- ADR-0026 control seam: per-service start/stop ----------------------
    //
    // These drive the supervisor on a background thread (run blocks), issue control
    // commands on the channel, and gate global shutdown behind a releasable signal
    // so the control transitions happen deterministically *before* any drain.

    /// A [`SignalSource`] that blocks every `next_interrupt` until `release` is
    /// called, then yields one interrupt per release — a controllable shutdown so a
    /// test can run control commands first, then end the run on demand.
    struct GatedSignals {
        pending: Mutex<std::collections::VecDeque<Interrupt>>,
        woken: std::sync::Condvar,
        /// How many times `next_interrupt` has been entered: the forwarder entering it
        /// again means it has posted everything it read before.
        reads: AtomicUsize,
    }

    impl GatedSignals {
        fn new() -> Self {
            Self {
                pending: Mutex::new(std::collections::VecDeque::new()),
                woken: std::sync::Condvar::new(),
                reads: AtomicUsize::new(0),
            }
        }

        /// Blocks until `next_interrupt` has been entered at least `n` times.
        #[track_caller]
        fn await_reads(&self, n: usize) {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while self.reads.load(SeqCst) < n {
                assert!(std::time::Instant::now() < deadline, "{n} reads never came");
                thread::sleep(Duration::from_millis(5));
            }
        }

        /// Releases one OS interrupt (the test's "send the shutdown signal now").
        fn release(&self) {
            self.raise(Interrupt::Signal);
        }

        /// Releases one graceful quit request (an `afkd.quit()`, a self-update).
        fn request(&self) {
            self.raise(Interrupt::Request);
        }

        fn raise(&self, kind: Interrupt) {
            let mut p = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            p.push_back(kind);
            self.woken.notify_one();
        }
    }

    impl SignalSource for GatedSignals {
        fn next_interrupt(&self) -> Interrupt {
            self.reads.fetch_add(1, SeqCst);
            let mut p = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            loop {
                if let Some(kind) = p.pop_front() {
                    return kind;
                }
                p = self.woken.wait(p).unwrap_or_else(PoisonError::into_inner);
            }
        }
    }

    /// Spins until `events` contains `needle`, up to a generous deadline (the control
    /// transition runs on the supervisor thread; the test polls its event log).
    fn wait_for(events: &Arc<Mutex<Vec<String>>>, needle: &str) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if events.lock().unwrap().iter().any(|e| e == needle) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {needle:?}; saw {:?}",
                *events.lock().unwrap()
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Spins until `events` contains at least `n` occurrences of `needle`, up to a
    /// generous deadline — the count-based sibling of [`wait_for`] (factors the
    /// open-coded `filter(...).count() == n` poll loops the control tests share).
    fn wait_for_count(events: &Arc<Mutex<Vec<String>>>, needle: &str, n: usize) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if events
                .lock()
                .unwrap()
                .iter()
                .filter(|e| *e == needle)
                .count()
                >= n
            {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {n}× {needle:?}; saw {:?}",
                *events.lock().unwrap()
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// A [`StepsRunner`] that reads the two levels of its stop (ADR-0009 §8). Its run
    /// records `run: live` on entry, blocks until the service's stop flips, then records
    /// the level it found; each lifecycle step records the level it ran under. So a test
    /// reads whether a drain, a control stop or a restart *cancelled* the work in hand,
    /// or only wound it down.
    struct StopLevelRunner {
        seen: Arc<Mutex<Vec<String>>>,
    }

    impl StopLevelRunner {
        fn new() -> Self {
            Self {
                seen: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn log(&self) -> Arc<Mutex<Vec<String>>> {
            Arc::clone(&self.seen)
        }

        fn record(&self, tag: &str, stop: &StopToken) {
            let level = match (stop.is_stopped(), stop.is_cancelled()) {
                (_, true) => "cancelled",
                (true, false) => "wound down",
                (false, false) => "live",
            };
            self.seen.lock().unwrap().push(format!("{tag}: {level}"));
        }
    }

    impl StepsRunner for StopLevelRunner {
        fn run_once(&self, base: &RunContext) -> Signal {
            self.record("run", &base.stop);
            while base.stop.wait_timeout(Duration::from_secs(3600)) != WaitOutcome::Interrupted {}
            self.record("run", &base.stop);
            Signal::Proceed
        }

        fn run_body(&self, base: &RunContext, body: &Body) -> Signal {
            for cmd in shell_lines(body) {
                self.record(cmd, &base.stop);
            }
            Signal::Proceed
        }
    }

    /// A service that runs once (after one elapsed beat) into a [`StopLevelRunner`],
    /// then parks until its stop; its `cleanup` is one tagged step.
    fn stop_level_service(runner: StopLevelRunner) -> SupervisedService {
        SupervisedService {
            name: "svc".to_owned(),
            configuration: None,
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            runner: Arc::new(runner),
            clock: Arc::new(FakeClock::new(vec![Tick::Elapsed, Tick::UntilStop])),
            init: Body::default(),
            cleanup: StepLogRunner::body(&["cleanup"]),
            on_fail: Body::default(),
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: stdio_sink(),
            trace: TraceHandle::noop(),
            queue: None,
        }
    }

    #[test]
    fn a_drain_winds_the_run_and_cleanup_down_without_cancelling_them() {
        // A graceful drain is "take no new work", not "abandon the work in hand": the
        // run in flight wakes from its interruptible wait but is **not cancelled**, so
        // the evaluator runs it to its end; and `cleanup` (an `on_stop`) runs under
        // the same wound-down token, so every statement of it runs too (ADR-0012 §6).
        let runner = StopLevelRunner::new();
        let log = runner.log();
        let supervisor = Supervisor::new(vec![stop_level_service(runner)]);
        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(&sig_for_run, groups_for_run.as_ref(), &|_| {}));

        wait_for(&log, "run: live");
        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
        assert!(!groups.killed());
        assert_eq!(
            *log.lock().unwrap(),
            ["run: live", "run: wound down", "cleanup: wound down"],
        );
    }

    #[test]
    fn a_control_restart_winds_the_run_down_then_re_arms() {
        // `afk restart` drains exactly as a stop does: the run in flight is wound down,
        // not cancelled, so it runs to its end, and `cleanup` runs every statement before
        // the service re-arms. The log reads the whole drain before the second arm, so the
        // run finished first.
        let runner = StopLevelRunner::new();
        let log = runner.log();
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let (sender, inbox) = control_channel();
        let supervisor = Supervisor::new(vec![stop_level_service(runner)])
            .with_reporter(reporter)
            .with_control(Some(inbox));
        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(&sig_for_run, groups_for_run.as_ref(), &|_| {}));

        wait_for(&log, "run: live");
        sender.send(ServiceControl::Restart { name: "svc".into() });
        wait_for_count(&events, "armed:svc", 2);
        assert_eq!(
            log.lock().unwrap()[..3],
            ["run: live", "run: wound down", "cleanup: wound down"],
        );
        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
        assert!(!groups.killed());
    }

    #[test]
    fn run_runs_a_running_manual_service_once_and_ignores_a_stopped_one() {
        // ServiceControl::Run routes an operator signal to a Running `manual` service's
        // trigger, running exactly one run per signal; a Run to a Stopped service runs
        // nothing (it has no live drive to wake). The trigger is a real ManualTrigger over a
        // real RunGate, so this exercises the whole gate → drive path.
        let runner = Arc::new(CountingRunner::new());
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let (sender, inbox) = control_channel();
        let supervisor = Supervisor::new(vec![manual_service("svc", &runner), probe_service()])
            .with_reporter(reporter)
            .with_control(Some(inbox));

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(&sig_for_run, groups_for_run.as_ref(), &|_| {}));

        // Armed but idle: a `manual` service runs nothing on its own.
        wait_for(&events, "armed:svc");
        assert_eq!(
            runner.runs(),
            0,
            "a `manual` service performs no automatic run"
        );

        // Run it: exactly one run lands (the gate wakes the blocked drive immediately).
        sender.send(ServiceControl::Run { name: "svc".into() });
        wait_for_runs(&runner, 1);

        // Stop it, then Run again: a Stopped service has no live drive, so the run is a
        // no-op — the count must not advance.
        sender.send(ServiceControl::Stop("svc".into()));
        wait_for(&events, "paused:svc:true");
        sender.send(ServiceControl::Run { name: "svc".into() });
        // FIFO barrier: `probe` settling proves the `Run` above was already dispatched,
        // so an advanced count would be a real rerun, not a race we out-ran.
        barrier(&sender, &events);
        assert_eq!(runner.runs(), 1, "a Run to a stopped service runs nothing");

        signals.release();
        let outcome = run.join().unwrap();
        assert_eq!(outcome, Shutdown::Graceful);
        assert!(!groups.killed());
    }

    #[test]
    fn start_reruns_init_then_rearms_a_stopped_service() {
        // Start(name) on a stopped service re-runs `init` and re-arms the trigger
        // (ADR-0026: Start RE-RUNS init). After Stop → Start the recorded body log is
        // init, cleanup, init (the second init is the re-arm), and the service is
        // armed again.
        let runner = RecordingRunner::new();
        let log = runner.log();
        let svc = recording_service(
            "svc",
            runner,
            // Two UntilStop park windows: one per arm (first arm + the re-arm).
            vec![Tick::UntilStop, Tick::UntilStop],
            RecordingRunner::body("init"),
            RecordingRunner::body("cleanup"),
            SandboxStack::default(),
        );
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let (sender, inbox) = control_channel();
        let supervisor = Supervisor::new(vec![svc])
            .with_reporter(reporter)
            .with_control(Some(inbox));

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(&sig_for_run, groups_for_run.as_ref(), &|_| {}));

        wait_for(&events, "armed:svc");
        sender.send(ServiceControl::Stop("svc".into()));
        wait_for(&events, "paused:svc:true");
        sender.send(ServiceControl::Start {
            name: "svc".into(),
            recipe: None,
        });
        // The re-arm re-runs init (recorded again) and re-emits armed.
        wait_for(&events, "paused:svc:false");
        // The second init proves Start re-ran init; wait until it is recorded.
        wait_for_count(&log, "init", 2);
        wait_for_count(&events, "armed:svc", 2);
        assert_eq!(*log.lock().unwrap(), ["init", "cleanup", "init"]);

        // Back in the running table, the re-armed service is stopped AND joined by the
        // global interrupt like any other: the drain is graceful, and its cleanup ran.
        signals.release();
        let outcome = run.join().unwrap();
        assert_eq!(outcome, Shutdown::Graceful);
        assert!(!groups.killed());
        assert_eq!(*log.lock().unwrap(), ["init", "cleanup", "init", "cleanup"]);
    }

    #[test]
    fn a_verb_with_nothing_to_act_on_is_inert() {
        // A control naming a service that does not exist (Run, Start, Restart, Force or
        // Restage on a ghost) dispatches to nothing, and a `Force` on a `Running` service
        // touches nothing too (it is only for a service wedged mid-stop; a live one takes
        // a plain `Stop`). None of them arms, pauses, runs or abandons anything, cuts a
        // child group, or runs a staged recipe's init. A REAL `Stop` of the live service
        // is the FIFO witness: it settles exactly once after the channel processed every
        // no-op in order. (A `Stop` on a ghost is NOT inert: it emits a settle so the
        // front-end badge can't strand, `a_guard_no_op_acks_at_once_and_a_stop_still_settles`.)
        let runner = RecordingRunner::new();
        let log = runner.log();
        let svc = recording_service(
            "svc",
            runner,
            vec![Tick::UntilStop],
            RecordingRunner::body("init"),
            RecordingRunner::body("cleanup"),
            SandboxStack::default(),
        );
        let staged_runner = RecordingRunner::new();
        let staged_log = staged_runner.log();
        let staged = recording_service(
            "ghost",
            staged_runner,
            vec![Tick::UntilStop],
            RecordingRunner::body("init-ghost"),
            RecordingRunner::body("cleanup"),
            SandboxStack::default(),
        );
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let (sender, inbox) = control_channel();
        let supervisor = Supervisor::new(vec![svc])
            .with_reporter(reporter)
            .with_control(Some(inbox));

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(&sig_for_run, groups_for_run.as_ref(), &|_| {}));

        wait_for(&events, "armed:svc");
        for command in [
            ServiceControl::Run {
                name: "ghost".into(),
            },
            ServiceControl::Start {
                name: "ghost".into(),
                recipe: None,
            },
            ServiceControl::Restart {
                name: "ghost".into(),
            },
            ServiceControl::Force("ghost".into()),
            ServiceControl::Restage {
                name: "ghost".into(),
                recipe: Box::new(staged),
            },
            ServiceControl::Force("svc".into()),
        ] {
            sender.send(command);
        }
        sender.send(ServiceControl::Stop("svc".into()));
        wait_for(&events, "paused:svc:true");

        signals.release();
        let outcome = run.join().unwrap();
        assert_eq!(outcome, Shutdown::Graceful);
        assert!(!groups.killed());
        assert!(
            groups.killed_groups().is_empty(),
            "{:?}",
            groups.killed_groups()
        );
        let seen = events.lock().unwrap().clone();
        assert!(
            !seen
                .iter()
                .any(|e| e.contains("ghost") || e.contains("abandoned") || e.starts_with("run_")),
            "{seen:?}"
        );
        assert_eq!(count_of(&events, "armed:svc"), 1);
        assert_eq!(count_of(&events, "paused:svc:true"), 1);
        assert!(!seen.iter().any(|e| e == "paused:svc:false"));
        assert!(
            staged_log.lock().unwrap().is_empty(),
            "the staged recipe never ran"
        );
        assert_eq!(*log.lock().unwrap(), ["init", "cleanup"]);
    }

    // ---- ADR-0028 cold reload: the Insert + Start{recipe} primitives ---------

    #[test]
    fn insert_parks_a_stopped_service_that_a_later_start_arms() {
        // `Insert` over a running supervisor parks a BRAND-NEW service as Stopped: it
        // does NOT run its init / arm until a `Start` arrives. Then a `Start` arms it,
        // running its init exactly once (ADR-0028 reload "added" case).
        let keep = recording_service(
            "keep",
            RecordingRunner::new(),
            vec![Tick::UntilStop],
            RecordingRunner::body("init"),
            RecordingRunner::body("cleanup"),
            SandboxStack::default(),
        );
        let added_runner = RecordingRunner::new();
        let added_log = added_runner.log();
        let added = recording_service(
            "added",
            added_runner,
            vec![Tick::UntilStop],
            RecordingRunner::body("init"),
            RecordingRunner::body("cleanup"),
            SandboxStack::default(),
        );

        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let (sender, inbox) = control_channel();
        let supervisor = Supervisor::new(vec![keep, probe_service()])
            .with_reporter(reporter)
            .with_control(Some(inbox));

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(&sig_for_run, groups_for_run.as_ref(), &|_| {}));

        wait_for(&events, "armed:keep");
        // Insert the new service: it parks Stopped, emitting no armed/run yet.
        sender.send(ServiceControl::Insert(Box::new(added)));
        // FIFO barrier: `probe` settling proves the `Insert` was already dispatched, so
        // the absent `armed:added` below is a decision, not a race.
        barrier(&sender, &events);
        assert!(
            !events.lock().unwrap().iter().any(|e| e == "armed:added"),
            "Insert parks Stopped; it must not arm until Start, saw {:?}",
            *events.lock().unwrap()
        );
        assert!(
            added_log.lock().unwrap().is_empty(),
            "the inserted service's init must not run until Start"
        );

        // Start arms it: init runs, armed is emitted.
        sender.send(ServiceControl::Start {
            name: "added".into(),
            recipe: None,
        });
        wait_for(&events, "armed:added");
        wait_for_count(&added_log, "init", 1);

        signals.release();
        let outcome = run.join().unwrap();
        assert_eq!(outcome, Shutdown::Graceful);
        assert!(!groups.killed());
    }

    #[test]
    fn start_with_a_supplied_recipe_rearms_from_it_not_the_retained_spec() {
        // After a Stop, a `Start{recipe:Some(other)}` arms from the SUPPLIED recipe, not
        // the retained spec: the replacement runner's (distinctly tagged) init runs, and
        // the original runner does not init a second time (ADR-0028 replaceable spec).
        let original_runner = RecordingRunner::new();
        let original_log = original_runner.log();
        let svc = recording_service(
            "svc",
            original_runner,
            vec![Tick::UntilStop, Tick::UntilStop],
            RecordingRunner::body("init-original"),
            RecordingRunner::body("cleanup"),
            SandboxStack::default(),
        );
        let replacement_runner = RecordingRunner::new();
        let replacement_log = replacement_runner.log();
        let replacement = recording_service(
            "svc",
            replacement_runner,
            vec![Tick::UntilStop],
            RecordingRunner::body("init-replacement"),
            RecordingRunner::body("cleanup"),
            SandboxStack::default(),
        );

        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let (sender, inbox) = control_channel();
        let supervisor = Supervisor::new(vec![svc])
            .with_reporter(reporter)
            .with_control(Some(inbox));

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(&sig_for_run, groups_for_run.as_ref(), &|_| {}));

        wait_for(&events, "armed:svc");
        sender.send(ServiceControl::Stop("svc".into()));
        wait_for(&events, "paused:svc:true");
        sender.send(ServiceControl::Start {
            name: "svc".into(),
            recipe: Some(Box::new(replacement)),
        });
        wait_for(&events, "paused:svc:false");
        wait_for_count(&replacement_log, "init-replacement", 1);

        // The supplied recipe drove; the original ran its init once (the first boot).
        assert_eq!(
            *replacement_log.lock().unwrap(),
            vec!["init-replacement".to_owned()],
        );
        assert_eq!(
            *original_log.lock().unwrap(),
            vec!["init-original".to_owned(), "cleanup".to_owned()],
        );

        signals.release();
        let outcome = run.join().unwrap();
        assert_eq!(outcome, Shutdown::Graceful);
    }

    #[test]
    fn restage_stages_a_new_spec_that_the_next_restart_adopts() {
        // ADR-0028 cold reload: a `Restage` on a RUNNING service replaces the retained spec
        // without touching the running instance (no paused edge, the replacement's init does
        // NOT run) — the running instance keeps its old recipe. The operator's next `Restart`
        // then re-arms from the STAGED spec: the replacement's init runs, the original's does
        // not init a second time (stage-then-adopt).
        let original_runner = RecordingRunner::new();
        let original_log = original_runner.log();
        let svc = recording_service(
            "svc",
            original_runner,
            vec![Tick::UntilStop],
            RecordingRunner::body("init-original"),
            RecordingRunner::body("cleanup"),
            SandboxStack::default(),
        );
        let replacement_runner = RecordingRunner::new();
        let replacement_log = replacement_runner.log();
        let replacement = recording_service(
            "svc",
            replacement_runner,
            vec![Tick::UntilStop],
            RecordingRunner::body("init-replacement"),
            RecordingRunner::body("cleanup"),
            SandboxStack::default(),
        );

        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let (sender, inbox) = control_channel();
        let supervisor = Supervisor::new(vec![svc, probe_service()])
            .with_reporter(reporter)
            .with_control(Some(inbox));

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(&sig_for_run, groups_for_run.as_ref(), &|_| {}));

        wait_for(&events, "armed:svc");
        // Stage the replacement onto the RUNNING service: no re-arm, no paused edge — the
        // running instance is untouched, so the replacement's init has not run.
        sender.send(ServiceControl::Restage {
            name: "svc".into(),
            recipe: Box::new(replacement),
        });
        // FIFO barrier: `probe` settling proves the `Restage` was already dispatched, so
        // the empty log below is the staging rule, not a race.
        barrier(&sender, &events);
        assert!(
            replacement_log.lock().unwrap().is_empty(),
            "Restage does not arm: the staged recipe's init never runs until a restart"
        );

        // Adopt: `Restart` re-arms from the STAGED spec, so the replacement's init runs.
        sender.send(ServiceControl::Restart { name: "svc".into() });
        wait_for_count(&replacement_log, "init-replacement", 1);
        assert_eq!(
            *replacement_log.lock().unwrap(),
            vec!["init-replacement".to_owned()],
        );
        // The original arms/inits once (the first boot) and cleans up on the restart drain —
        // never a second init.
        assert_eq!(
            *original_log.lock().unwrap(),
            vec!["init-original".to_owned(), "cleanup".to_owned()],
        );

        signals.release();
        let outcome = run.join().unwrap();
        assert_eq!(outcome, Shutdown::Graceful);
    }

    #[test]
    fn run_on_a_restaged_running_service_runs_its_live_recipe_once() {
        // A `Restage` stages the new recipe BESIDE the live one, so the running thread keeps
        // the run gate it is parked on: an operator `[t]` on a staged running service forces
        // one run of the recipe it is ACTUALLY driving (the old one), with no `Restart` in
        // between. A restage that swapped `spec` would send the run to the replacement's
        // brand-new gate — which nobody waits on — and drop it silently.
        //
        // Two `manual` services with packaged names, each with its own
        // runner, so a stray run cannot be miscounted: `manual` never runs on its own, so every run
        // below came from a `Run` routed through a real `ManualTrigger`'s real `RunGate`.
        let staged_runner = Arc::new(CountingRunner::new());
        let plain_runner = Arc::new(CountingRunner::new());
        let replacement_runner = Arc::new(CountingRunner::new());
        let replacement = manual_service("afkd.discuss", &replacement_runner);

        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let (sender, inbox) = control_channel();
        let supervisor = Supervisor::new(vec![
            manual_service("afkd.discuss", &staged_runner),
            manual_service("afkd.triage", &plain_runner),
            probe_service(),
        ])
        .with_reporter(reporter)
        .with_control(Some(inbox));

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(&sig_for_run, groups_for_run.as_ref(), &|_| {}));

        wait_for(&events, "armed:afkd.discuss");
        wait_for(&events, "armed:afkd.triage");

        // The reload's staging edge: the changed running service is staged, not bounced.
        sender.send(ServiceControl::Restage {
            name: "afkd.discuss".into(),
            recipe: Box::new(replacement),
        });

        // `[t]` while staged: exactly one run lands, and it is the LIVE recipe's — the staged
        // one stays inert until an adoption.
        sender.send(ServiceControl::Run {
            name: "afkd.discuss".into(),
        });
        wait_for_runs(&staged_runner, 1);
        // FIFO barrier: `probe` settling proves the whole control stream up to here has
        // been dispatched, so a second run would have to have already landed.
        barrier(&sender, &events);
        assert_eq!(
            staged_runner.runs(),
            1,
            "one Run while staged forces exactly one run of the recipe on the thread"
        );
        assert_eq!(
            replacement_runner.runs(),
            0,
            "the staged recipe stays inert: the run drove the OLD recipe, not it"
        );

        // The unstaged sibling is unaffected — the restage leaked into nothing.
        sender.send(ServiceControl::Run {
            name: "afkd.triage".into(),
        });
        wait_for_runs(&plain_runner, 1);
        assert_eq!(
            staged_runner.runs(),
            1,
            "a Run for another service does not reach the staged one"
        );

        // The staged run neither consumed nor invalidated the staging: the operator's
        // `Restart` still adopts it, and the adopted generation's gate is then the live one.
        sender.send(ServiceControl::Restart {
            name: "afkd.discuss".into(),
        });
        wait_for_count(&events, "armed:afkd.discuss", 2);
        sender.send(ServiceControl::Run {
            name: "afkd.discuss".into(),
        });
        wait_for_runs(&replacement_runner, 1);
        assert_eq!(
            staged_runner.runs(),
            1,
            "after adoption the run drives the new recipe, not the retired one"
        );

        signals.release();
        let outcome = run.join().unwrap();
        assert_eq!(outcome, Shutdown::Graceful);
        assert!(!groups.killed());
    }

    #[test]
    fn insert_on_a_live_name_is_a_noop() {
        // `Insert` naming a LIVE service is a defensive no-op: it does not replace or
        // double-arm. The running service is untouched; the duplicate recipe is dropped
        // without its init ever running.
        let original_runner = RecordingRunner::new();
        let original_log = original_runner.log();
        let svc = recording_service(
            "svc",
            original_runner,
            vec![Tick::UntilStop],
            RecordingRunner::body("init"),
            RecordingRunner::body("cleanup"),
            SandboxStack::default(),
        );
        let dup_runner = RecordingRunner::new();
        let dup_log = dup_runner.log();
        let dup = recording_service(
            "svc",
            dup_runner,
            vec![Tick::UntilStop],
            RecordingRunner::body("init-dup"),
            RecordingRunner::body("cleanup"),
            SandboxStack::default(),
        );

        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let (sender, inbox) = control_channel();
        let supervisor = Supervisor::new(vec![svc, probe_service()])
            .with_reporter(reporter)
            .with_control(Some(inbox));

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(&sig_for_run, groups_for_run.as_ref(), &|_| {}));

        wait_for(&events, "armed:svc");
        sender.send(ServiceControl::Insert(Box::new(dup)));
        // FIFO barrier: `probe` settling proves the duplicate `Insert` was dispatched
        // (and dropped), so the empty log below is the no-op, not a race.
        barrier(&sender, &events);
        assert!(
            dup_log.lock().unwrap().is_empty(),
            "Insert on a live name is a no-op: the duplicate recipe never runs"
        );

        signals.release();
        let outcome = run.join().unwrap();
        assert_eq!(outcome, Shutdown::Graceful);
        // The original ran its single init → cleanup, unaffected by the dup Insert.
        assert_eq!(
            *original_log.lock().unwrap(),
            vec!["init".to_owned(), "cleanup".to_owned()],
        );
    }

    // ---- Force-quit is reachable while a control-Stop join is pending (ADR-0026) ----

    /// A [`StepsRunner`] whose **run** (`run_once`) blocks **ignoring the stop token**
    /// until a gate is released — the in-flight run that `child.wait()` models in the
    /// real system. Its `init`/`cleanup` (`run_body`) proceed immediately. With it, a
    /// control `Stop` flips the token, but this run does not honor it, so the `Stop`'s
    /// join is *pending* — and the test proves the select loop still escalates a global
    /// interrupt to `kill_all` while that join hangs.
    struct GatedRunner {
        /// Signalled once the run has actually started (so the test stops *after* a
        /// run is in flight, not before).
        entered: Arc<(Mutex<bool>, std::sync::Condvar)>,
        /// Held closed until the test releases it; the run ignores the stop and waits
        /// on this instead.
        gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
        /// Published the moment the run is in flight: a clone of **this loop's**
        /// [`StopToken`] (the one the trigger stamped onto the per-run context, i.e.
        /// the very token a control `Stop` flips). The test reads it to observe — with
        /// no sleep-based correctness — that a `Stop` dispatch has *actually run* in the
        /// select loop (the token is flipped synchronously in `dispatch_control` before
        /// the joiner is off-loaded), so it can deliver the interrupts strictly *after*
        /// the `Stop` is processed.
        loop_stop: Arc<Mutex<Option<StopToken>>>,
    }

    impl GatedRunner {
        fn new() -> Self {
            Self {
                entered: Arc::new((Mutex::new(false), std::sync::Condvar::new())),
                gate: Arc::new((Mutex::new(false), std::sync::Condvar::new())),
                loop_stop: Arc::new(Mutex::new(None)),
            }
        }

        fn entered_signal(&self) -> Arc<(Mutex<bool>, std::sync::Condvar)> {
            Arc::clone(&self.entered)
        }

        fn gate(&self) -> Arc<(Mutex<bool>, std::sync::Condvar)> {
            Arc::clone(&self.gate)
        }

        /// The handle through which the in-flight run publishes this loop's stop token.
        fn loop_stop(&self) -> Arc<Mutex<Option<StopToken>>> {
            Arc::clone(&self.loop_stop)
        }
    }

    /// The deadline a fixture handshake must be signalled within — the
    /// [`RUN_DEADLINE`] sibling for the `(Mutex<bool>, Condvar)` pairs. A flag still
    /// unset by now is a missed rendezvous, not a slow test.
    const FLAG_DEADLINE: Duration = Duration::from_secs(5);

    /// Blocks until the boolean flag behind a `(Mutex<bool>, Condvar)` pair is set, within
    /// [`FLAG_DEADLINE`]. `what` names the handshake so a rendezvous the fixture never
    /// reaches fails loudly *with what it was waiting on*, instead of parking the test
    /// thread forever — the unbounded park that turned a racing control into a nightly
    /// soak wedge (`timeout 120s`, exit 124) rather than a named red.
    #[track_caller]
    fn wait_flag(pair: &(Mutex<bool>, std::sync::Condvar), what: &str) {
        wait_flag_within(pair, what, FLAG_DEADLINE);
    }

    /// [`wait_flag`] with an explicit deadline — the seam the deadline's own test drives
    /// without waiting out the full [`FLAG_DEADLINE`].
    #[track_caller]
    fn wait_flag_within(pair: &(Mutex<bool>, std::sync::Condvar), what: &str, deadline: Duration) {
        let (lock, cv) = pair;
        let expiry = std::time::Instant::now() + deadline;
        let mut set = lock.lock().unwrap_or_else(PoisonError::into_inner);
        while !*set {
            assert!(
                std::time::Instant::now() < expiry,
                "the {what:?} handshake was never signalled within {deadline:?}",
            );
            set = cv
                .wait_timeout(set, Duration::from_millis(50))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// Blocks until the fixture opens this gate. Deliberately **unbounded**, unlike
    /// [`wait_flag`]: this one runs on the *service* thread, where the test releases the
    /// gate once its phase is done — and one fixture
    /// ([`force_quit_reachable_while_a_control_stop_join_is_pending`]) never releases it
    /// at all, by design. A deadline here would buy nothing and cost three things: a
    /// spawned thread's panic is not a libtest failure, the never-released fixture would
    /// print a bogus expiry on every run of the suite, and unwinding out of
    /// [`OverlapGuardRunner::run_once`] would skip the `active` decrement its closing
    /// assertion reads. A gate that should have opened and did not keeps
    /// `supervisor.run()` from returning, which the test thread's
    /// `join_within(run, RUN_DEADLINE)` already fails on, loudly.
    fn wait_gate(pair: &(Mutex<bool>, std::sync::Condvar)) {
        let (lock, cv) = pair;
        let mut set = lock.lock().unwrap_or_else(PoisonError::into_inner);
        while !*set {
            set = cv.wait(set).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Sets the boolean flag behind a `(Mutex<bool>, Condvar)` pair and wakes a waiter.
    fn set_flag(pair: &(Mutex<bool>, std::sync::Condvar)) {
        let (lock, cv) = pair;
        *lock.lock().unwrap_or_else(PoisonError::into_inner) = true;
        cv.notify_all();
    }

    impl StepsRunner for GatedRunner {
        fn run_once(&self, base: &RunContext) -> Signal {
            // Publish this loop's stop token (the one the trigger stamped on, which a
            // control `Stop` flips) *before* announcing the run, so the moment the test
            // observes `entered` it can already read the token to await the flip. Then
            // block on the gate — IGNORING the stop token entirely (a run that does not
            // drain cooperatively).
            *self
                .loop_stop
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(base.stop.clone());
            set_flag(&self.entered);
            wait_gate(&self.gate);
            Signal::Proceed
        }

        fn run_body(&self, _base: &RunContext, _body: &Body) -> Signal {
            // init/cleanup proceed immediately — only the *run* hangs.
            Signal::Proceed
        }
    }

    /// Blocks until `stop` is flipped, with a generous bounded backstop so a wedged
    /// run (a select loop that joins inline) surfaces as a failed assertion rather than an
    /// infinite hang. The **correctness** of the test never rides this deadline: the
    /// flip is the deterministic Stop-was-processed signal, and a flip that never
    /// comes is itself the failure. Returns `true` once flipped.
    fn await_stop_flip(stop: &StopToken) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !stop.is_stopped() {
            // A short, capped wait on the token itself (not a bare sleep): it returns
            // the instant the token flips, so there is no timing slack in the common
            // path — only the deadline guards against a never-flip.
            let _ = stop.wait_timeout(Duration::from_millis(50));
            if std::time::Instant::now() >= deadline {
                return false;
            }
        }
        true
    }

    #[test]
    fn force_quit_reachable_while_a_control_stop_join_is_pending() {
        // A control `Stop` on a service whose in-flight run IGNORES the stop must
        // NOT block the select loop. An inline `handle.join()` would wedge
        // the loop for the whole run — no Event::Interrupt processed, kill_all
        // unreachable. With the off-loaded joiner the loop stays in rx.recv(), so two
        // global interrupts still escalate to Forced/kill_all WHILE the Stop's join
        // hangs.
        //
        // STOP-FIRST ORDERING IS DETERMINISTIC (the load-bearing part): the interrupts
        // and the `Stop` arrive on independent forwarder threads multiplexed onto one
        // mpsc, so without synchronization the interrupts could win the race and the
        // loop could escalate to Forced WITHOUT ever entering an inline
        // join — passing even against a loop that joins inline. We close that hole by gating the
        // interrupts behind an *observable* signal that the `Stop` has truly been
        // processed: `dispatch_control` flips this service's `StopToken` synchronously
        // (before off-loading the joiner), and the in-flight run has published that
        // exact token. We `await_stop_flip` it, and only THEN release the interrupts —
        // which the `GatedSignals` cannot deliver before `release()` is called. So the
        // `Stop` is guaranteed processed (joiner in flight on the hung run) before any
        // interrupt is even produced. Against an inline join the flip still
        // happens (it precedes the join), but the loop then wedges in
        // `handle.join()` on the never-returning run, so neither released interrupt is
        // ever processed and the run never escalates — the test deadlocks (caught by the
        // bounded backstop as a failure). Reaching Forced IS the proof of the off-load.
        let runner = GatedRunner::new();
        let entered = runner.entered_signal();
        let loop_stop = runner.loop_stop();
        let _gate = runner.gate(); // kept closed: the run (and thus the Stop join) hangs
        let svc = SupervisedService {
            name: "svc".to_owned(),
            configuration: None,
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            // One Elapsed → exactly one run (which then hangs on the gate); the loop
            // never reaches a second tick.
            clock: Arc::new(FakeClock::new(vec![Tick::Elapsed])),
            runner: Arc::new(runner),
            init: Body::default(),
            cleanup: Body::default(),
            on_fail: Body::default(),
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: stdio_sink(),
            trace: TraceHandle::noop(),
            queue: None,
        };
        let (sender, inbox) = control_channel();
        let supervisor = Supervisor::new(vec![svc]).with_control(Some(inbox));

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(&sig_for_run, groups_for_run.as_ref(), &|_| {}));

        // Wait until a run is actually in flight (and stuck on the gate). By the time
        // `entered` is set the run has already published this loop's stop token.
        wait_flag(&entered, "entered");
        let stop = loop_stop
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .expect("the in-flight run publishes its loop stop before signalling entered");

        // Stop the service: its token flips, but the in-flight run ignores it, so the
        // off-loaded joiner blocks on the (never-finishing) handle.join(). The select
        // loop MUST remain responsive despite that pending join.
        sender.send(ServiceControl::Stop("svc".into()));

        // DETERMINISTIC STOP-FIRST: block until the loop has actually processed the
        // `Stop` (its token is flipped). Only after that do we produce the interrupts,
        // so they can never out-race the `Stop` dispatch. This is the join-pending path
        // the off-load must keep responsive.
        assert!(
            await_stop_flip(&stop),
            "the control-Stop must be dispatched (token flipped) before we deliver \
             interrupts — if it never flips the run is wedged",
        );

        // First interrupt → graceful drain begins (broadcasts stop, still ignored by the
        // hung run). Second interrupt → must escalate to kill_all/Forced. If the loop
        // were blocked on the inline join, neither interrupt would be processed and this
        // would deadlock (caught by run.join below never returning within the harness
        // timeout) — so reaching Forced IS the proof.
        signals.release();
        signals.release();
        let outcome = run.join().unwrap();
        assert_eq!(
            outcome,
            Shutdown::Forced,
            "force-quit must escalate while the control-Stop join is still pending",
        );
        assert!(groups.killed(), "the second interrupt must reach kill_all");
    }

    #[test]
    fn graceful_drain_waits_for_running_and_stopping_before_completing() {
        // With a mix of `Running` and already-`Stopping` services, the graceful
        // drain returns `Graceful` only after EVERY one has reported terminal `Stopped` —
        // not merely after the `Running` ones finish. An already-`Stopped` (parked)
        // service contributes nothing and never blocks or double-settles.
        //
        // A: a `Stopping` service whose control-Stop join hangs on a closed gate.
        // B: a `Running` service that drains promptly on the graceful broadcast.
        // C: a parked `Stopped` service (autostart false) — settled once at boot, never
        //    armed, never in `remaining`.
        let runner_a = GatedRunner::new();
        let entered_a = runner_a.entered_signal();
        let gate_a = runner_a.gate();
        let loop_stop_a = runner_a.loop_stop();
        let a = SupervisedService {
            name: "A".to_owned(),
            configuration: None,
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            clock: Arc::new(FakeClock::new(vec![Tick::Elapsed, Tick::UntilStop])),
            runner: Arc::new(runner_a),
            init: Body::default(),
            cleanup: Body::default(),
            on_fail: Body::default(),
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: stdio_sink(),
            trace: TraceHandle::noop(),
            queue: None,
        };
        // B is `Running`: it arms, parks on UntilStop (no run), and drains when the
        // graceful broadcast flips its token.
        let b = recording_service(
            "B",
            RecordingRunner::new(),
            vec![Tick::UntilStop],
            Body::default(),
            Body::default(),
            SandboxStack::default(),
        );
        // C is parked `Stopped` at boot (ADR-0043): it emits `paused:C:true` once and is
        // never armed.
        let mut c = recording_service(
            "C",
            RecordingRunner::new(),
            vec![],
            Body::default(),
            Body::default(),
            SandboxStack::default(),
        );
        c.autostart = false;

        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let (sender, inbox) = control_channel();
        let supervisor = Supervisor::new(vec![a, b, c])
            .with_reporter(reporter)
            .with_control(Some(inbox));

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);

        let (done_tx, done_rx) = mpsc::channel();
        let run = thread::spawn(move || {
            let outcome = supervisor.run(&sig_for_run, groups_for_run.as_ref(), &|_| {});
            let _ = done_tx.send(outcome);
        });

        // A's run is in flight and stuck on the gate; Stop A so it is provably
        // `Stopping` (join pending) while B is still `Running`.
        wait_flag(&entered_a, "entered_a");
        let stop_a = loop_stop_a
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .expect("A's in-flight run publishes its loop stop before signalling entered");
        sender.send(ServiceControl::Stop("A".into()));
        assert!(
            await_stop_flip(&stop_a),
            "the control-Stop on A must be dispatched (token flipped) before the single q",
        );

        // Exactly ONE interrupt: the single graceful `q`.
        signals.release();

        // B drains fully (it was `Running`): its card settles during the drain.
        wait_for(&events, "paused:B:true");

        // NEGATIVE: even though every `Running` service (B) is done, the drain has
        // NOT completed — it still waits for the `Stopping` A. A drain that returned
        // `Graceful` after B would fail this assertion.
        assert!(
            done_rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "the drain must keep waiting for the Stopping service A after B has drained",
        );

        // Release A's gate: its run returns, the drive returns, cleanup runs, the thread
        // joins, the detached joiner posts `Event::Stopped(A)`, `remaining` empties.
        set_flag(&gate_a);
        let outcome = done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the drain must complete once A's pending stop-join finishes");
        assert_eq!(outcome, Shutdown::Graceful);
        run.join().unwrap();

        // Each service settled exactly once — A and B during the drain, C once
        // at boot (never re-settled, never blocking completion).
        let seen = events.lock().unwrap();
        for name in ["A", "B", "C"] {
            let needle = format!("paused:{name}:true");
            assert_eq!(
                seen.iter().filter(|e| **e == needle).count(),
                1,
                "{name} must settle exactly once, got {seen:?}",
            );
        }
        assert!(!groups.killed(), "a mixed graceful drain must not kill");
    }

    /// A private [`Reporter`] double for the drain-emission test: it records the events
    /// that test synchronizes on — `service_stopping`, `service_armed`, and
    /// `service_paused` — and no-ops the rest. Declared here rather than making
    /// `testutil::RecordingReporter` record `service_stopping` (which stays inert) so
    /// recording the drain's `Running → Stopping` flip perturbs no existing exact-match
    /// event vector (`reporter_sees_armed_then_run_started_then_run_ok`).
    struct StoppingRecorder {
        events: Arc<Mutex<Vec<String>>>,
    }

    impl StoppingRecorder {
        fn new() -> Self {
            Self {
                events: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn events(&self) -> Arc<Mutex<Vec<String>>> {
            Arc::clone(&self.events)
        }
    }

    impl Reporter for StoppingRecorder {
        fn service_armed(&self, service: &str) {
            self.events.lock().unwrap().push(format!("armed:{service}"));
        }
        fn service_paused(&self, service: &str, paused: bool) {
            self.events
                .lock()
                .unwrap()
                .push(format!("paused:{service}:{paused}"));
        }
        fn service_stopping(&self, service: &str) {
            self.events
                .lock()
                .unwrap()
                .push(format!("stopping:{service}"));
        }
        fn draining(&self) {
            self.events.lock().unwrap().push("draining".to_owned());
        }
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

    #[test]
    fn drain_emits_service_stopping_for_each_running_not_for_control_stop() {
        // The no-double-emit rule: `drain_or_force` emits `service_stopping` exactly once
        // for each service it flips `Running → Stopping` at the token-flip, and NOT for a
        // service that is *already* `Stopping` when the drain reaches it — that service
        // carries its `Stopping` from an earlier edge and must not be re-announced.
        // Modelled on `graceful_drain_waits_for_running_and_stopping...`:
        //
        // A: control-`Stop`ped while `Running`, its join hung on a closed gate — provably
        //    `Stopping` (via `await_stop_flip`) before the drain runs. The control-`Stop`
        //    `Running` arm announces once at that flip (`stopping:A == 1`); the drain then
        //    finds A already `Stopping` and its `Stopping` arm contributes NOTHING — so the
        //    single count proves the drain did not re-emit, not that the edge went silent.
        // B: a `Running` service that drains on the single graceful `q` — the drain's own
        //    `Running` arm announces it once (`stopping:B == 1`).
        let runner_a = GatedRunner::new();
        let entered_a = runner_a.entered_signal();
        let gate_a = runner_a.gate();
        let loop_stop_a = runner_a.loop_stop();
        let a = SupervisedService {
            name: "A".to_owned(),
            configuration: None,
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            clock: Arc::new(FakeClock::new(vec![Tick::Elapsed, Tick::UntilStop])),
            runner: Arc::new(runner_a),
            init: Body::default(),
            cleanup: Body::default(),
            on_fail: Body::default(),
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: stdio_sink(),
            trace: TraceHandle::noop(),
            queue: None,
        };
        let b = recording_service(
            "B",
            RecordingRunner::new(),
            vec![Tick::UntilStop],
            Body::default(),
            Body::default(),
            SandboxStack::default(),
        );

        let reporter = Arc::new(StoppingRecorder::new());
        let events = reporter.events();
        let (sender, inbox) = control_channel();
        let supervisor = Supervisor::new(vec![a, b])
            .with_reporter(reporter)
            .with_control(Some(inbox));

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);

        let (done_tx, done_rx) = mpsc::channel();
        let run = thread::spawn(move || {
            let outcome = supervisor.run(&sig_for_run, groups_for_run.as_ref(), &|_| {});
            let _ = done_tx.send(outcome);
        });

        // A's run is in flight and stuck on the gate; Stop A so it is provably `Stopping`
        // (join pending) BEFORE the drain runs — its `Stopping` arm must not emit.
        wait_flag(&entered_a, "entered_a");
        let stop_a = loop_stop_a
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .expect("A's in-flight run publishes its loop stop before signalling entered");
        sender.send(ServiceControl::Stop("A".into()));
        assert!(
            await_stop_flip(&stop_a),
            "the control-Stop on A must be dispatched (token flipped) before the single q",
        );

        // Exactly ONE interrupt: the single graceful `q`.
        signals.release();

        // B drains (it was `Running`): `service_stopping` then, on join, `paused`.
        wait_for(&events, "stopping:B");
        wait_for(&events, "paused:B:true");

        // Release A's gate so its pending stop-join finishes and the drain completes.
        set_flag(&gate_a);
        let outcome = done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the drain must complete once A's pending stop-join finishes");
        assert_eq!(outcome, Shutdown::Graceful);
        run.join().unwrap();

        let seen = events.lock().unwrap();
        // B was `Running` → drained → emitted exactly once.
        assert_eq!(
            seen.iter().filter(|e| **e == "stopping:B").count(),
            1,
            "the drained Running service B must emit service_stopping exactly once, got {seen:?}",
        );
        // A was `Running` when its control-`Stop` arrived → the Stop `Running` arm announced
        // once at the token flip. The drain later found A already `Stopping` (join pending)
        // and its `Stopping` arm did NOT re-emit. So exactly one `stopping:A`, contributed by
        // the dispatch — the drain contributed zero. That is the preserved no-double rule.
        assert_eq!(
            seen.iter().filter(|e| **e == "stopping:A").count(),
            1,
            "the control-Stop announces A once at the flip and the drain must not re-emit, got {seen:?}",
        );
        // The generic drain edge announces itself exactly once (fed to `afk top` as
        // `Meta::Quitting`) — at the interrupt→drain boundary, regardless of which signal
        // raised it.
        assert_eq!(
            seen.iter().filter(|e| **e == "draining").count(),
            1,
            "the drain edge must emit `draining` exactly once, got {seen:?}",
        );
        assert!(!groups.killed(), "a graceful drain must not kill");
    }

    // ---- A quit stops services in bands by run time, slowest first (ADR-0026) ----

    /// One service of the quit fixture: a [`StepsRunner`] that logs, into a log shared
    /// across services, every lifecycle step it runs (`"<svc>: <cmd>"`), the start of each
    /// run (`"<svc>: run"`) and, for a busy probe, its end (`"<svc>: run end"`), and
    /// publishes the service's own stop token from the first lifecycle body (`init`). A
    /// **busy** probe (`active_runs` set) registers its run there, as the system runner
    /// does, and blocks on `gate` ignoring the stop, so the run stays in flight until the
    /// test opens it.
    struct QuitProbeRunner {
        name: String,
        log: Arc<Mutex<Vec<String>>>,
        stop: Arc<Mutex<Option<StopToken>>>,
        active_runs: Option<Arc<ActiveRuns>>,
        entered: Arc<(Mutex<bool>, std::sync::Condvar)>,
        gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
    }

    impl StepsRunner for QuitProbeRunner {
        fn run_once(&self, base: &RunContext) -> Signal {
            lock(&self.log).push(format!("{}: run", self.name));
            if let Some(active_runs) = &self.active_runs {
                active_runs.register(&self.name, base.run_token.as_str());
                set_flag(&self.entered);
                wait_gate(&self.gate);
                lock(&self.log).push(format!("{}: run end", self.name));
                active_runs.deregister(&self.name, base.run_token.as_str());
            }
            Signal::Proceed
        }

        fn run_body(&self, base: &RunContext, body: &Body) -> Signal {
            lock(&self.stop).get_or_insert_with(|| base.stop.clone());
            for cmd in shell_lines(body) {
                lock(&self.log).push(format!("{}: {cmd}", self.name));
            }
            Signal::Proceed
        }
    }

    /// The test's handle on one [`QuitProbeRunner`] service.
    struct QuitProbe {
        stop: Arc<Mutex<Option<StopToken>>>,
        entered: Arc<(Mutex<bool>, std::sync::Condvar)>,
        gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
        sink: Arc<RecordingSink>,
    }

    impl QuitProbe {
        /// The service's own stop token, published by its `init`.
        #[track_caller]
        fn stop(&self) -> StopToken {
            let deadline = std::time::Instant::now() + FLAG_DEADLINE;
            loop {
                if let Some(stop) = lock(&self.stop).clone() {
                    return stop;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "the probe's init never published its stop token",
                );
                thread::sleep(Duration::from_millis(5));
            }
        }

        /// Lets the busy probe's run end.
        fn open(&self) {
            set_flag(&self.gate);
        }

        /// What the service's own log sink got, trimmed.
        fn sink_lines(&self) -> Vec<String> {
            self.sink.trimmed()
        }
    }

    /// How a quit-probe service drives.
    enum Drive {
        /// Never runs: waits for its stop.
        Idle,
        /// Runs once — a gated run in flight, registered in the registry — then waits.
        Busy(Arc<ActiveRuns>),
        /// Runs again and again on a real [`IntervalTrigger`] over a [`TickingClock`],
        /// reporting its next run to `reporter`, until its stop.
        Ticking(Arc<dyn Reporter>),
    }

    /// A quit-probe service named `name` logging into `log`, driving as `drive`. Its
    /// `init` logs `"<name>: init"` and its `on_stop` `"<name>: cleanup"`; its faults go to
    /// its own [`RecordingSink`].
    fn quit_probe_service(
        name: &str,
        log: &Arc<Mutex<Vec<String>>>,
        drive: Drive,
    ) -> (SupervisedService, QuitProbe) {
        let probe = QuitProbe {
            stop: Arc::new(Mutex::new(None)),
            entered: Arc::new((Mutex::new(false), std::sync::Condvar::new())),
            gate: Arc::new((Mutex::new(false), std::sync::Condvar::new())),
            sink: RecordingSink::shared(),
        };
        let runner = QuitProbeRunner {
            name: name.to_owned(),
            log: Arc::clone(log),
            stop: Arc::clone(&probe.stop),
            active_runs: match &drive {
                Drive::Busy(active_runs) => Some(Arc::clone(active_runs)),
                Drive::Idle | Drive::Ticking(_) => None,
            },
            entered: Arc::clone(&probe.entered),
            gate: Arc::clone(&probe.gate),
        };
        let mut service = recording_service(
            name,
            RecordingRunner::new(),
            Vec::new(),
            RecordingRunner::body("init"),
            RecordingRunner::body("cleanup"),
            SandboxStack::default(),
        );
        match drive {
            Drive::Idle => service.clock = Arc::new(FakeClock::new([Tick::UntilStop])),
            Drive::Busy(_) => {
                service.clock = Arc::new(FakeClock::new([Tick::Elapsed, Tick::UntilStop]));
            }
            Drive::Ticking(reporter) => {
                service.trigger = Arc::new(
                    IntervalTrigger::with_default_interval(base())
                        .with_report(ReportHandle::new(reporter, name)),
                );
                service.clock = Arc::new(TickingClock);
            }
        }
        service.runner = Arc::new(runner);
        service.sink = Arc::clone(&probe.sink) as Arc<dyn LogSink>;
        (service, probe)
    }

    /// A [`Clock`] whose every wait elapses after a few real milliseconds unless the stop
    /// flips first — a service on it keeps firing, as a fast periodic service does, until
    /// it is stopped.
    struct TickingClock;

    impl Clock for TickingClock {
        fn now(&self) -> std::time::Instant {
            std::time::Instant::now()
        }

        fn wait(&self, _dur: Duration, stop: &StopToken) -> WaitOutcome {
            stop.wait_timeout(Duration::from_millis(5))
        }
    }

    /// The run times the quit fixture orders by: each service's last run, in memory.
    struct FixedTimes(HashMap<String, Duration>);

    impl FixedTimes {
        fn new(times: &[(&str, Duration)]) -> Arc<Self> {
            Arc::new(Self(
                times
                    .iter()
                    .map(|(name, time)| (name.to_string(), *time))
                    .collect(),
            ))
        }
    }

    impl RunTimes for FixedTimes {
        fn recorded(&self, _service: &str, _n: usize) -> Vec<Duration> {
            Vec::new()
        }

        fn last(&self, service: &str) -> Option<Duration> {
            self.0.get(service).copied()
        }
    }

    const HOURS_3: Duration = Duration::from_hours(3);
    const MINUTES_45: Duration = Duration::from_mins(45);
    const MINUTE_1: Duration = Duration::from_secs(60);

    /// The quit fixture's reporter: [`StoppingRecorder`]'s edges plus the two a later band
    /// reports while it keeps working — `run_started:<svc>` and
    /// `next_run:<svc>:<some|none>`.
    struct QuitRecorder {
        events: Arc<Mutex<Vec<String>>>,
    }

    impl QuitRecorder {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                events: Arc::new(Mutex::new(Vec::new())),
            })
        }

        fn push(&self, event: String) {
            self.events.lock().unwrap().push(event);
        }
    }

    impl Reporter for QuitRecorder {
        fn service_armed(&self, service: &str) {
            self.push(format!("armed:{service}"));
        }
        fn service_paused(&self, service: &str, paused: bool) {
            self.push(format!("paused:{service}:{paused}"));
        }
        fn service_stopping(&self, service: &str) {
            self.push(format!("stopping:{service}"));
        }
        fn draining(&self) {
            self.push("draining".to_owned());
        }
        fn service_next_run(&self, service: &str, remaining: Option<Duration>) {
            let some = if remaining.is_some() { "some" } else { "none" };
            self.push(format!("next_run:{service}:{some}"));
        }
        fn run_started(&self, service: &str) {
            self.push(format!("run_started:{service}"));
        }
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

    /// One running quit fixture.
    struct QuitRig {
        events: Arc<Mutex<Vec<String>>>,
        /// The drain's daemon-log lines (`notify`), minus the first-interrupt banner.
        notes: Arc<Mutex<Vec<String>>>,
        signals: Arc<GatedSignals>,
        groups: Arc<MockProcessGroups>,
        sender: ControlSender,
    }

    impl QuitRig {
        /// Spawns `services` under a gated interrupt with `reporter`, `active_runs`, the
        /// run `times` and the process `groups` wired.
        fn spawn(
            services: Vec<SupervisedService>,
            reporter: &Arc<QuitRecorder>,
            active_runs: &Arc<ActiveRuns>,
            times: Arc<FixedTimes>,
            groups: MockProcessGroups,
        ) -> (Self, thread::JoinHandle<Shutdown>) {
            let events = Arc::clone(&reporter.events);
            let (sender, inbox) = control_channel();
            let supervisor = Supervisor::new(services)
                .with_reporter(Arc::clone(reporter) as Arc<dyn Reporter>)
                .with_control(Some(inbox))
                .with_active_runs(Arc::clone(active_runs))
                .with_run_times(times);
            let signals = Arc::new(GatedSignals::new());
            let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
                Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
            let groups = Arc::new(groups);
            let groups_for_run = Arc::clone(&groups);
            let notes = Arc::new(Mutex::new(Vec::new()));
            let notes_for_run = Arc::clone(&notes);
            let run = thread::spawn(move || {
                let notify = |line: &str| {
                    if line.starts_with("quit: ") {
                        lock(&notes_for_run).push(line.to_owned());
                    }
                };
                supervisor.run(&sig_for_run, groups_for_run.as_ref(), &notify)
            });
            let rig = Self {
                events,
                notes,
                signals,
                groups,
                sender,
            };
            (rig, run)
        }

        /// Sends `command` with an ack and waits for its answer.
        fn ask(&self, command: ServiceControl) -> LifecycleOutcome {
            let stop = StopToken::new();
            settle(pending(&self.sender, command, &stop), &stop)
        }

        fn notes(&self) -> Vec<String> {
            lock(&self.notes).clone()
        }

        fn seen(&self, needle: &str) -> bool {
            self.events.lock().unwrap().iter().any(|e| e == needle)
        }

        fn count(&self, needle: &str) -> usize {
            self.events
                .lock()
                .unwrap()
                .iter()
                .filter(|e| *e == needle)
                .count()
        }

        /// The index of the first `needle` in the event log, panicking with the log when
        /// it is absent.
        #[track_caller]
        fn index(&self, needle: &str) -> usize {
            let events = self.events.lock().unwrap();
            events
                .iter()
                .position(|e| e == needle)
                .unwrap_or_else(|| panic!("{needle:?} missing from {events:?}"))
        }
    }

    /// The index of `needle` in `log`, panicking with the log when it is absent.
    #[track_caller]
    fn log_index(log: &Arc<Mutex<Vec<String>>>, needle: &str) -> usize {
        let log = lock(log);
        log.iter()
            .position(|e| e == needle)
            .unwrap_or_else(|| panic!("{needle:?} missing from {log:?}"))
    }

    /// How many times `needle` appears in `log`.
    fn log_count(log: &Arc<Mutex<Vec<String>>>, needle: &str) -> usize {
        lock(log).iter().filter(|e| *e == needle).count()
    }

    #[test]
    fn a_quit_stops_the_slowest_bucket_first_and_waits_for_it() {
        // A quit stops the slowest band first: `slow` (3h, a run in flight) stops first, and
        // `medium` (45m) and `fast` (1m) stay up, idle with their real state, until every
        // service before them has settled `stopped`.
        let log = Arc::new(Mutex::new(Vec::new()));
        let active_runs = ActiveRuns::new();
        let (slow, slow_probe) =
            quit_probe_service("slow", &log, Drive::Busy(Arc::clone(&active_runs)));
        let (medium, _) = quit_probe_service("medium", &log, Drive::Idle);
        let (fast, _) = quit_probe_service("fast", &log, Drive::Idle);
        let times = FixedTimes::new(&[
            ("slow", HOURS_3),
            ("medium", MINUTES_45),
            ("fast", MINUTE_1),
        ]);
        let (rig, run) = QuitRig::spawn(
            vec![slow, medium, fast],
            &QuitRecorder::new(),
            &active_runs,
            times,
            MockProcessGroups::new(),
        );
        wait_flag(&slow_probe.entered, "slow entered");
        wait_for(&rig.events, "armed:medium");
        wait_for(&rig.events, "armed:fast");

        rig.signals.release();
        wait_for(&rig.events, "stopping:slow");
        // `slow` cannot settle while its run is gated, so no later band can have begun:
        // these negatives are not a race.
        for later in ["medium", "fast"] {
            assert!(
                !rig.seen(&format!("stopping:{later}")),
                "{later} is still up"
            );
            assert_eq!(log_count(&log, &format!("{later}: cleanup")), 0);
        }
        assert_eq!(rig.notes(), ["quit: stopping over 2h - slow"]);
        assert!(
            !slow_probe.stop().is_cancelled(),
            "a quit winds down, never cuts"
        );

        slow_probe.open();
        assert_eq!(join_within(run, RUN_DEADLINE), Shutdown::Graceful);
        assert!(!rig.groups.killed(), "a graceful quit must not kill");
        assert!(rig.index("paused:slow:true") < rig.index("stopping:medium"));
        assert!(rig.index("stopping:medium") < rig.index("paused:medium:true"));
        assert!(rig.index("paused:medium:true") < rig.index("stopping:fast"));
        assert!(log_index(&log, "slow: run end") < log_index(&log, "slow: cleanup"));
        assert!(log_index(&log, "slow: cleanup") < log_index(&log, "medium: cleanup"));
        assert!(log_index(&log, "medium: cleanup") < log_index(&log, "fast: cleanup"));
        for name in ["slow", "medium", "fast"] {
            assert_eq!(rig.count(&format!("stopping:{name}")), 1, "{name}");
            assert_eq!(rig.count(&format!("paused:{name}:true")), 1, "{name}");
        }
        assert_eq!(
            rig.notes(),
            [
                "quit: stopping over 2h - slow",
                "quit: stopping 30m to 2h - medium",
                "quit: stopping under 5m - fast",
            ],
        );
    }

    #[test]
    fn a_later_bucket_keeps_firing_while_an_earlier_one_stops() {
        // While the slow band stops, a fast periodic service works exactly as if no quit
        // were pending: it keeps starting runs and reporting a real next run — nothing
        // shows an idle "next run 0s" that never comes — and the slow run is never cut.
        let log = Arc::new(Mutex::new(Vec::new()));
        let active_runs = ActiveRuns::new();
        let reporter = QuitRecorder::new();
        let (slow, slow_probe) =
            quit_probe_service("slow", &log, Drive::Busy(Arc::clone(&active_runs)));
        let (fast, _) = quit_probe_service(
            "fast",
            &log,
            Drive::Ticking(Arc::clone(&reporter) as Arc<dyn Reporter>),
        );
        let times = FixedTimes::new(&[("slow", HOURS_3), ("fast", MINUTE_1)]);
        let (rig, run) = QuitRig::spawn(
            vec![slow, fast],
            &reporter,
            &active_runs,
            times,
            MockProcessGroups::new(),
        );
        wait_flag(&slow_probe.entered, "slow entered");
        wait_for(&rig.events, "run_started:fast");

        rig.signals.release();
        wait_for(&rig.events, "stopping:slow");
        let quit_at = rig.events.lock().unwrap().len();
        let runs_after_quit = || {
            rig.events.lock().unwrap()[quit_at..]
                .iter()
                .filter(|e| *e == "run_started:fast")
                .count()
        };
        let deadline = std::time::Instant::now() + FLAG_DEADLINE;
        while runs_after_quit() < 3 {
            assert!(
                std::time::Instant::now() < deadline,
                "fast stopped firing during the quit: {:?}",
                rig.events.lock().unwrap()[quit_at..].to_vec(),
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            rig.events.lock().unwrap()[quit_at..]
                .iter()
                .any(|e| e == "next_run:fast:some"),
            "fast reports a real next run during the quit",
        );
        assert!(!rig.seen("stopping:fast"), "fast's band has not begun");
        assert!(!slow_probe.stop().is_cancelled(), "the slow run is not cut");

        slow_probe.open();
        assert_eq!(join_within(run, RUN_DEADLINE), Shutdown::Graceful);
        assert!(log_index(&log, "slow: run end") < log_index(&log, "slow: cleanup"));
        assert!(rig.index("paused:slow:true") < rig.index("stopping:fast"));
        assert_eq!(rig.count("paused:fast:true"), 1);
    }

    #[test]
    fn a_control_to_a_later_bucket_is_served_during_the_quit() {
        // A service whose band has not been reached takes controls as usual: a `run`
        // runs it, a `stop` stops it, and a `start` re-arms it — after which its band
        // stops it like any other.
        let log = Arc::new(Mutex::new(Vec::new()));
        let active_runs = ActiveRuns::new();
        let (slow, slow_probe) =
            quit_probe_service("slow", &log, Drive::Busy(Arc::clone(&active_runs)));
        let (fast, _) = quit_probe_service("fast", &log, Drive::Idle);
        let times = FixedTimes::new(&[("slow", HOURS_3), ("fast", MINUTE_1)]);
        let (rig, run) = QuitRig::spawn(
            vec![slow, fast],
            &QuitRecorder::new(),
            &active_runs,
            times,
            MockProcessGroups::new(),
        );
        wait_flag(&slow_probe.entered, "slow entered");
        wait_for(&rig.events, "armed:fast");
        rig.signals.release();
        wait_for(&rig.events, "stopping:slow");

        assert_eq!(
            rig.ask(ServiceControl::Run {
                name: "fast".into()
            }),
            LifecycleOutcome::Completed,
        );
        let deadline = std::time::Instant::now() + FLAG_DEADLINE;
        while log_count(&log, "fast: run") == 0 {
            assert!(std::time::Instant::now() < deadline, "fast never ran");
            thread::sleep(Duration::from_millis(5));
        }

        assert_eq!(
            rig.ask(ServiceControl::Stop("fast".into())),
            LifecycleOutcome::Completed,
        );
        assert_eq!(log_count(&log, "fast: cleanup"), 1);
        assert_eq!(
            rig.ask(ServiceControl::Start {
                name: "fast".into(),
                recipe: None,
            }),
            LifecycleOutcome::Completed,
        );
        wait_for(&rig.events, "paused:fast:false");
        assert!(rig.notes().iter().all(|n| !n.starts_with("quit: refused")));

        slow_probe.open();
        assert_eq!(join_within(run, RUN_DEADLINE), Shutdown::Graceful);
        assert_eq!(log_count(&log, "fast: init"), 2, "the start re-armed fast");
        assert_eq!(
            log_count(&log, "fast: cleanup"),
            2,
            "and its band stopped it"
        );
        let band_stop = rig
            .events
            .lock()
            .unwrap()
            .iter()
            .rposition(|e| e == "stopping:fast");
        assert!(Some(rig.index("paused:slow:true")) < band_stop);
    }

    #[test]
    fn a_restart_start_or_run_of_a_stopping_service_is_refused() {
        // `slow`'s band is stopping it: nothing may start work in it again. Each refusal
        // is answered — never dropped — so the caller sees why.
        let log = Arc::new(Mutex::new(Vec::new()));
        let active_runs = ActiveRuns::new();
        let (slow, slow_probe) =
            quit_probe_service("slow", &log, Drive::Busy(Arc::clone(&active_runs)));
        let (fast, _) = quit_probe_service("fast", &log, Drive::Idle);
        let times = FixedTimes::new(&[("slow", HOURS_3), ("fast", MINUTE_1)]);
        let (rig, run) = QuitRig::spawn(
            vec![slow, fast],
            &QuitRecorder::new(),
            &active_runs,
            times,
            MockProcessGroups::new(),
        );
        wait_flag(&slow_probe.entered, "slow entered");
        rig.signals.release();
        wait_for(&rig.events, "stopping:slow");

        for command in [
            ServiceControl::Start {
                name: "slow".into(),
                recipe: None,
            },
            ServiceControl::Run {
                name: "slow".into(),
            },
            ServiceControl::Restart {
                name: "slow".into(),
            },
            ServiceControl::Insert(Box::new(service("added", vec![Tick::UntilStop]))),
        ] {
            let label = format!("{command:?}");
            assert_eq!(rig.ask(command), LifecycleOutcome::Refused, "{label}");
        }
        // With no ack to answer, the refusal lands on the target's own log and the
        // daemon log.
        rig.sender.send(ServiceControl::Run {
            name: "slow".into(),
        });
        let deadline = std::time::Instant::now() + FLAG_DEADLINE;
        while !rig
            .notes()
            .iter()
            .any(|n| n == "quit: refused run slow: the daemon is shutting down")
            || rig
                .notes()
                .iter()
                .filter(|n| n.starts_with("quit: refused run slow"))
                .count()
                < 2
        {
            assert!(
                std::time::Instant::now() < deadline,
                "notes {:?}",
                rig.notes()
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            slow_probe.sink_lines(),
            ["[slow] refused run: the daemon is shutting down"],
        );
        assert!(rig
            .notes()
            .iter()
            .any(|n| n == "quit: refused insert added: the daemon is shutting down"));

        slow_probe.open();
        assert_eq!(join_within(run, RUN_DEADLINE), Shutdown::Graceful);
        assert!(!rig.seen("paused:slow:false"), "nothing re-armed slow");
        assert_eq!(log_count(&log, "slow: init"), 1);
        assert_eq!(log_count(&log, "slow: run"), 1, "no forced run started");
        assert_eq!(log_count(&log, "slow: cleanup"), 1);
    }

    #[test]
    fn a_start_or_run_of_a_service_its_bucket_already_stopped_is_refused() {
        // `long` (3h, idle) is the first band and settles `stopped` while `mid` (45m) is
        // still finishing a run in the next. A finished band is neither "not reached yet"
        // nor "the quit is over": a start, run or restart of `long` is refused, not served
        // and not dropped.
        let log = Arc::new(Mutex::new(Vec::new()));
        let active_runs = ActiveRuns::new();
        let (long_service, long_probe) = quit_probe_service("long", &log, Drive::Idle);
        let (mid, mid_probe) =
            quit_probe_service("mid", &log, Drive::Busy(Arc::clone(&active_runs)));
        let times = FixedTimes::new(&[("long", HOURS_3), ("mid", MINUTES_45)]);
        let (rig, run) = QuitRig::spawn(
            vec![long_service, mid],
            &QuitRecorder::new(),
            &active_runs,
            times,
            MockProcessGroups::new(),
        );
        wait_flag(&mid_probe.entered, "mid entered");
        wait_for(&rig.events, "armed:long");
        rig.signals.release();
        wait_for(&rig.events, "paused:long:true");
        wait_for(&rig.events, "stopping:mid");

        for command in [
            ServiceControl::Start {
                name: "long".into(),
                recipe: None,
            },
            ServiceControl::Run {
                name: "long".into(),
            },
            ServiceControl::Restart {
                name: "long".into(),
            },
        ] {
            let label = format!("{command:?}");
            assert_eq!(rig.ask(command), LifecycleOutcome::Refused, "{label}");
        }
        rig.sender.send(ServiceControl::Run {
            name: "long".into(),
        });
        let deadline = std::time::Instant::now() + FLAG_DEADLINE;
        while long_probe.sink_lines().is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "no refusal on long's log"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            long_probe.sink_lines(),
            ["[long] refused run: the daemon is shutting down"],
        );
        assert!(rig
            .notes()
            .iter()
            .any(|n| n == "quit: refused run long: the daemon is shutting down"));

        mid_probe.open();
        assert_eq!(join_within(run, RUN_DEADLINE), Shutdown::Graceful);
        assert!(!rig.seen("paused:long:false"), "nothing re-armed long");
        assert_eq!(log_count(&log, "long: init"), 1);
        assert_eq!(log_count(&log, "long: cleanup"), 1);
        assert_eq!(log_count(&log, "long: run"), 0);
    }

    #[test]
    fn a_second_interrupt_forces_at_any_point() {
        // A second OS interrupt is the force quit whichever stage the quit is in: while
        // the first band stops, and while the final, detached-keeper stage does.
        for keeper_stage in [false, true] {
            let log = Arc::new(Mutex::new(Vec::new()));
            let active_runs = ActiveRuns::new();
            let (busy, busy_probe) =
                quit_probe_service("busy", &log, Drive::Busy(Arc::clone(&active_runs)));
            let (other, _) = quit_probe_service("other", &log, Drive::Idle);
            // First case: `busy` is the slow band. Second: `busy` keeps a detached process,
            // so it is the last stage, reached once `other` has stopped.
            let (times, groups) = if keeper_stage {
                (
                    FixedTimes::new(&[("other", HOURS_3)]),
                    MockProcessGroups::new().with_detached("busy"),
                )
            } else {
                (
                    FixedTimes::new(&[("busy", HOURS_3), ("other", MINUTE_1)]),
                    MockProcessGroups::new(),
                )
            };
            let (rig, run) = QuitRig::spawn(
                vec![busy, other],
                &QuitRecorder::new(),
                &active_runs,
                times,
                groups,
            );
            wait_flag(&busy_probe.entered, "busy entered");
            wait_for(&rig.events, "armed:other");
            rig.signals.release();
            wait_for(&rig.events, "stopping:busy");
            assert_eq!(rig.seen("paused:other:true"), keeper_stage);

            rig.signals.release();
            assert_eq!(join_within(run, RUN_DEADLINE), Shutdown::Forced);
            assert!(
                rig.groups.killed(),
                "a second interrupt still forces kill_all"
            );
            // Teardown: let the gated run end, so no service thread is left blocked.
            busy_probe.open();
        }
    }

    #[test]
    fn a_second_quit_request_changes_nothing() {
        // A second graceful request — another `afkd.quit()`, a second self-update, the
        // nightly update — mid-quit is not a force: the order and the outcome hold.
        let log = Arc::new(Mutex::new(Vec::new()));
        let active_runs = ActiveRuns::new();
        let (slow, slow_probe) =
            quit_probe_service("slow", &log, Drive::Busy(Arc::clone(&active_runs)));
        let (fast, _) = quit_probe_service("fast", &log, Drive::Idle);
        let times = FixedTimes::new(&[("slow", HOURS_3), ("fast", MINUTE_1)]);
        let (rig, run) = QuitRig::spawn(
            vec![slow, fast],
            &QuitRecorder::new(),
            &active_runs,
            times,
            MockProcessGroups::new(),
        );
        wait_flag(&slow_probe.entered, "slow entered");
        wait_for(&rig.events, "armed:fast");
        rig.signals.request();
        wait_for(&rig.events, "stopping:slow");

        rig.signals.request();
        // The forwarder reading a third time means it has posted the second request; a
        // control sent now queues behind it, so its answer proves the drain handled the
        // request — and was still serving `fast`'s band — first.
        rig.signals.await_reads(3);
        assert_eq!(
            rig.ask(ServiceControl::Run {
                name: "fast".into()
            }),
            LifecycleOutcome::Completed,
        );
        assert!(!rig.groups.killed());
        assert!(!rig.seen("stopping:fast"));

        slow_probe.open();
        assert_eq!(join_within(run, RUN_DEADLINE), Shutdown::Graceful);
        assert!(!rig.groups.killed(), "a second request never kills");
        assert!(rig.index("paused:slow:true") < rig.index("stopping:fast"));
    }

    #[test]
    fn a_quit_with_nothing_in_flight_stops_every_bucket_promptly() {
        // Nothing in flight: every band stops at once, one after another, and the keeper
        // last — the quit still ends promptly.
        let log = Arc::new(Mutex::new(Vec::new()));
        let active_runs = ActiveRuns::new();
        let names = ["slow", "medium", "fast", "brain"];
        let services = names
            .iter()
            .map(|name| quit_probe_service(name, &log, Drive::Idle).0)
            .collect();
        let times = FixedTimes::new(&[
            ("slow", HOURS_3),
            ("medium", MINUTES_45),
            ("fast", MINUTE_1),
            ("brain", MINUTE_1),
        ]);
        let (rig, run) = QuitRig::spawn(
            services,
            &QuitRecorder::new(),
            &active_runs,
            times,
            MockProcessGroups::new().with_detached("brain"),
        );
        for name in names {
            wait_for(&rig.events, &format!("armed:{name}"));
        }

        rig.signals.release();
        assert_eq!(join_within(run, RUN_DEADLINE), Shutdown::Graceful);
        assert!(!rig.groups.killed());
        for name in names {
            assert_eq!(log_count(&log, &format!("{name}: cleanup")), 1, "{name}");
            assert_eq!(rig.count(&format!("paused:{name}:true")), 1, "{name}");
        }
        assert_eq!(
            rig.notes(),
            [
                "quit: stopping over 2h - slow",
                "quit: stopping 30m to 2h - medium",
                "quit: stopping under 5m - fast",
                "quit: stopping last (keeps a detached process) - brain",
            ],
        );
    }

    #[test]
    fn control_stop_on_running_announces_stopping_at_the_flip() {
        // A control-`Stop` on a `Running` service emits `service_stopping` exactly
        // once, at the token flip — before the off-loaded join completes. We gate the run
        // closed, send `Stop`, and observe `stopping:svc` WITHOUT releasing the gate: the
        // announcement lands at the flip, not on the join. Then release, settle `paused`.
        let runner = GatedRunner::new();
        let entered = runner.entered_signal();
        let gate = runner.gate();
        let svc = SupervisedService {
            name: "svc".to_owned(),
            configuration: None,
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            clock: Arc::new(FakeClock::new(vec![Tick::Elapsed, Tick::UntilStop])),
            runner: Arc::new(runner),
            init: Body::default(),
            cleanup: Body::default(),
            on_fail: Body::default(),
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: stdio_sink(),
            trace: TraceHandle::noop(),
            queue: None,
        };
        let reporter = Arc::new(StoppingRecorder::new());
        let events = reporter.events();
        let (sender, inbox) = control_channel();
        let supervisor = Supervisor::new(vec![svc])
            .with_reporter(reporter)
            .with_control(Some(inbox));

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(&sig_for_run, groups_for_run.as_ref(), &|_| {}));

        // A run is in flight and stuck on the gate.
        wait_flag(&entered, "entered");
        sender.send(ServiceControl::Stop("svc".into()));

        // The emit lands at the token flip — the gate is still closed, so the join has NOT
        // completed. Observing `stopping:svc` here proves the announcement precedes the join.
        wait_for(&events, "stopping:svc");
        let seen = events.lock().unwrap().clone();
        assert_eq!(
            seen.iter().filter(|e| *e == "stopping:svc").count(),
            1,
            "the control-Stop on a Running service must announce exactly once; saw {seen:?}",
        );
        // `service_paused(true)` is reported only AFTER the off-loaded join completes (via
        // Event::Stopped), never synchronously at Stop dispatch. The FIFO barrier proves
        // every control ahead of it was dispatched, so the absence below is the deferral,
        // not a race.
        dispatched(&sender);
        assert!(
            !events
                .lock()
                .unwrap()
                .iter()
                .any(|e| e == "paused:svc:true"),
            "the announcement precedes the join, so no paused yet; saw {:?}",
            *events.lock().unwrap(),
        );

        // Release the gate: the run returns, the drive sees the flipped stop, cleanup runs,
        // the thread joins, and the off-loaded joiner posts Event::Stopped → paused:true.
        set_flag(&gate);
        wait_for(&events, "paused:svc:true");

        signals.release();
        let outcome = run.join().unwrap();
        assert_eq!(outcome, Shutdown::Graceful);
        assert!(!groups.killed());
        // The drain found the service already `Stopped` — no second `stopping:svc`.
        let seen = events.lock().unwrap().clone();
        assert_eq!(
            seen.iter().filter(|e| *e == "stopping:svc").count(),
            1,
            "still exactly one stopping across the whole run; saw {seen:?}",
        );
    }

    #[test]
    fn a_second_stop_while_stopping_announces_nothing_and_joins_the_first_waiter() {
        // A second `Stop` that arrives while the service is still DRAINING (state
        // `Stopping`, its off-loaded join pending on a gated run) hits the `Stopping` arm:
        // `dispatch_control` restores the entry untouched, so it announces NOTHING, spawns
        // no second joiner and settles `service_paused(true)` exactly once. Its question
        // ("is `svc` stopped?") is still unanswered, though, so it parks alongside the
        // first and both resolve `Completed` on the one `Stopped` edge rather than the
        // second hearing `NoOp` (the `Vec<AckSender>` is not dead: two services can each
        // await one stop). The gate pins the service in `Stopping`, and the barrier pins
        // both Stops onto it: without it the settle can overtake the forwarder and the
        // second lands on `Stopped`, whose arm deliberately re-emits the settle.
        let stop = StopToken::new();
        let runner = GatedRunner::new();
        let entered = runner.entered_signal();
        let gate = runner.gate();
        let (sender, events, signals, run) = spawn_run(vec![gated_service("svc", runner)]);
        wait_flag(&entered, "entered");

        let first = pending(&sender, ServiceControl::Stop("svc".into()), &stop);
        let second = pending(&sender, ServiceControl::Stop("svc".into()), &stop);
        dispatched(&sender);
        set_flag(&gate);

        assert_eq!(settle(first, &stop), LifecycleOutcome::Completed);
        assert_eq!(
            settle(second, &stop),
            LifecycleOutcome::Completed,
            "the co-waiter joined the in-flight stop rather than acking `NoOp`",
        );
        signals.release();
        assert_eq!(join_within(run, RUN_DEADLINE), Shutdown::Graceful);
        assert_eq!(count_of(&events, "stopping:svc"), 1, "no double-announce");
        assert_eq!(count_of(&events, "paused:svc:true"), 1, "no second settle");
    }

    #[test]
    fn a_stop_on_a_restarting_service_cancels_the_rearm_silently() {
        // The `Restart` `Running` arm announces its drain at the
        // token flip, so a `Stop` that then finds the service `Restarting` downgrades it to
        // `Stopping` **silently**: the card already reads `Stopping`, and a second emit
        // would be the re-announce the already-`Stopping` arm beside it refuses. Last
        // writer wins and `Stop` is the safe outcome: the `Stopping` placeholder stands,
        // so the restart's own joiner (which still posts Event::Stopped) parks the service
        // instead of re-arming it. The restart's waiter hears `Superseded`, while the
        // stop's own waiter rides the edge to `Completed`. The run is gated open, so the
        // restart is provably still `Restarting` (its join pending) when the stop lands.
        let stop = StopToken::new();
        let runner = GatedRunner::new();
        let entered = runner.entered_signal();
        let gate = runner.gate();
        let (sender, events, signals, run) = spawn_run(vec![gated_service("svc", runner)]);
        wait_flag(&entered, "entered");

        let restart = pending(
            &sender,
            ServiceControl::Restart { name: "svc".into() },
            &stop,
        );
        // Waiting on the Restart arm's announcement is also what guarantees the Stop
        // below finds a `Restarting` entry.
        wait_for(&events, "stopping:svc");
        let stopping = pending(&sender, ServiceControl::Stop("svc".into()), &stop);
        // A silent arm publishes no edge to wait on, so `dispatched` is the barrier that
        // proves the downgrade has run through `dispatch_control` before the count.
        dispatched(&sender);
        assert_eq!(
            count_of(&events, "stopping:svc"),
            1,
            "the downgrade is silent"
        );

        set_flag(&gate);
        assert_eq!(
            settle(restart, &stop),
            LifecycleOutcome::Superseded,
            "the stop cancelled the pending re-arm",
        );
        assert_eq!(
            settle(stopping, &stop),
            LifecycleOutcome::Completed,
            "the stop itself still rides the `Stopped` edge",
        );
        wait_for(&events, "paused:svc:true");

        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
        let seen = events.lock().unwrap().clone();
        assert_eq!(
            [
                count_of(&events, "stopping:svc"),
                count_of(&events, "paused:svc:true"),
                count_of(&events, "paused:svc:false"),
                count_of(&events, "armed:svc"),
            ],
            [1, 1, 0, 1],
            "one announcement, one park, no re-arm; saw {seen:?}"
        );
    }

    // ---- No two arms of a service ever overlap -----------------------------------

    /// A test-only [`StepsRunner`] that does two jobs for the overlap tests:
    ///
    /// 1. **Overlap detector.** A single shared counter is bumped on entry to *every*
    ///    `run_once`/`run_body`, so it spans `init` / run / `cleanup` within an arm and,
    ///    because the same runner `Arc` is reused across re-arms of the retained spec, the
    ///    prior-arm-cleanup / next-arm-init boundary too. If the counter was already
    ///    non-zero on entry, two runner bodies for the *same* service were live at once and
    ///    `overlapped` latches. `yield_now` widens the (already-certain) window.
    /// 2. **A gated run.** Its one `run_once` publishes this loop's [`StopToken`] and then
    ///    blocks on a gate, **ignoring** the stop token — the in-flight run that pins the
    ///    service in `Stopping` (its control-`Stop` join pending, `active == 1`) so the test
    ///    can attempt a re-arm that *races* an unfinished arm. The Stopped-only `Start` guard
    ///    must reject it; a relaxed guard would spawn the next arm and run its `init` while
    ///    the prior arm's run still holds the counter — caught deterministically by the "no
    ///    re-arm while Stopping" assertion, and by `overlapped` when the window is hit.
    struct OverlapGuardRunner {
        active: Arc<AtomicUsize>,
        overlapped: Arc<AtomicBool>,
        entered: Arc<(Mutex<bool>, std::sync::Condvar)>,
        gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
        loop_stop: Arc<Mutex<Option<StopToken>>>,
    }

    impl OverlapGuardRunner {
        fn new() -> Self {
            Self {
                active: Arc::new(AtomicUsize::new(0)),
                overlapped: Arc::new(AtomicBool::new(false)),
                entered: Arc::new((Mutex::new(false), std::sync::Condvar::new())),
                gate: Arc::new((Mutex::new(false), std::sync::Condvar::new())),
                loop_stop: Arc::new(Mutex::new(None)),
            }
        }

        /// A shared handle to the "two bodies were live at once" flag.
        fn overlapped_flag(&self) -> Arc<AtomicBool> {
            Arc::clone(&self.overlapped)
        }

        /// A shared handle to the live-body counter (asserted `0` once the run has settled).
        fn active_counter(&self) -> Arc<AtomicUsize> {
            Arc::clone(&self.active)
        }

        /// Signalled once the run is in flight (so the test stops *after* a run enters).
        fn entered_signal(&self) -> Arc<(Mutex<bool>, std::sync::Condvar)> {
            Arc::clone(&self.entered)
        }

        /// The gate the in-flight run blocks on until the test releases it.
        fn gate(&self) -> Arc<(Mutex<bool>, std::sync::Condvar)> {
            Arc::clone(&self.gate)
        }

        /// The handle through which the in-flight run publishes this loop's stop token.
        fn loop_stop(&self) -> Arc<Mutex<Option<StopToken>>> {
            Arc::clone(&self.loop_stop)
        }

        fn bump(&self) {
            if self.active.fetch_add(1, SeqCst) != 0 {
                self.overlapped.store(true, SeqCst);
            }
        }
    }

    impl StepsRunner for OverlapGuardRunner {
        fn run_once(&self, base: &RunContext) -> Signal {
            // Publish this loop's stop token (the one a control `Stop` flips), bump the
            // live-body counter, then block on the gate — holding `active == 1` — so the
            // service is provably `Stopping` with an unfinished arm while the test attempts
            // its racing re-arm.
            *self
                .loop_stop
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(base.stop.clone());
            self.bump();
            set_flag(&self.entered);
            wait_gate(&self.gate);
            self.active.fetch_sub(1, SeqCst);
            Signal::Proceed
        }

        fn run_body(&self, _base: &RunContext, _body: &Body) -> Signal {
            self.bump();
            thread::yield_now();
            self.active.fetch_sub(1, SeqCst);
            Signal::Proceed
        }
    }

    #[test]
    fn no_two_arms_overlap_under_control_spam() {
        // A single service never has two runner bodies (init / run / cleanup, across arms)
        // live at once — not under a re-arm that races an unfinished arm, and not under
        // repeated Stop/Start spam (the Stopped -> Start -> Running -> Stop ABA path).
        let runner = OverlapGuardRunner::new();
        let overlapped = runner.overlapped_flag();
        let active = runner.active_counter();
        let entered = runner.entered_signal();
        let gate = runner.gate();
        let loop_stop = runner.loop_stop();
        let svc = SupervisedService {
            name: "svc".to_owned(),
            configuration: None,
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            // Arm 1 runs once (gated), then parks; every later re-arm has an exhausted
            // script and simply parks on `UntilStop` (no run), so only arm 1 gates.
            clock: Arc::new(FakeClock::new(vec![Tick::Elapsed, Tick::UntilStop])),
            runner: Arc::new(runner),
            // Non-empty init/cleanup so each arm makes a real `run_body` call the detector
            // counts on both sides of the arm/cleanup bracket.
            init: RecordingRunner::body("init"),
            cleanup: RecordingRunner::body("cleanup"),
            on_fail: Body::default(),
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: stdio_sink(),
            trace: TraceHandle::noop(),
            queue: None,
        };
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let (sender, inbox) = control_channel();
        let supervisor = Supervisor::new(vec![svc])
            .with_reporter(reporter)
            .with_control(Some(inbox));

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(&sig_for_run, groups_for_run.as_ref(), &|_| {}));

        // --- Phase A: a re-arm that RACES an unfinished arm --------------------------
        // Pin the service `Stopping` with its run in flight (`active == 1`), then attempt a
        // `Start`. Only a fully `Stopped` entry re-arms, so this Start is rejected — no
        // `paused:svc:false` (the re-arm un-pause) and no second `armed:svc` appear. A
        // relaxed guard would re-arm here (emitting both) with the next arm's init
        // overlapping the prior arm's still-gated run — caught by this assertion and, on
        // the window, by `overlapped`.
        wait_flag(&entered, "entered");
        sender.send(ServiceControl::Stop("svc".into()));
        let stop = loop_stop
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .expect("the in-flight run publishes its loop stop before signalling entered");
        assert!(
            await_stop_flip(&stop),
            "the control-Stop must be dispatched (token flipped) before the racing Start",
        );
        // Await the racing Start's *dispatch*, don't just send it: a merely-sent Start can
        // be overtaken by the arm's settle once the gate opens, in which case it lands on a
        // genuinely `Stopped` entry and correctly re-arms — emitting the `paused:svc:false`
        // asserted absent below, for a reason that is not the guard under test. Awaiting it
        // is also the guard's own direct assertion, stronger than the reporter-side half.
        //
        // NOT the service's `stop` (flipped by the Stop above): `AckWaiter::pair` makes the
        // wake a child of this token, and a child of a stopped parent is born stopped, so
        // `wait` would return `Interrupted` before the dispatch and barrier nothing.
        let racing = StopToken::new();
        assert_eq!(
            awaited(
                &sender,
                ServiceControl::Start {
                    name: "svc".into(),
                    recipe: None,
                },
                &racing,
            ),
            LifecycleOutcome::NoOp,
            "a Start racing the unfinished arm (still Stopping) must be rejected",
        );
        // Release the run so arm 1 drains into cleanup, joins, and settles `Stopped`.
        set_flag(&gate);
        wait_for(&events, "paused:svc:true");
        // Snapshot first: an `assert_eq!` holds its scrutinee's guard into the failure arm,
        // so locking again for the message would self-deadlock instead of failing.
        let seen = events.lock().unwrap().clone();
        assert_eq!(
            seen.iter().filter(|e| *e == "paused:svc:false").count(),
            0,
            "a Start racing the unfinished arm (still Stopping) must be rejected - no re-arm; \
             saw {seen:?}",
        );
        assert!(
            !overlapped.load(SeqCst),
            "the rejected re-arm must not run a next-arm body over arm 1's in-flight run",
        );

        // --- Phase B: clean Stop/Start spam (the ABA path) ---------------------------
        // The service is now `Stopped`. Each cycle re-arms it from `Stopped` (Start), waits
        // for it to arm, then Stops it back to `Stopped` — driving the arm boundary
        // repeatedly. Every re-arm's `init` must begin only after the prior arm's `cleanup`
        // joined, so the detector stays clean throughout. Event counts (not sleeps) order us.
        let cycles = 3;
        for i in 1..=cycles {
            sender.send(ServiceControl::Start {
                name: "svc".into(),
                recipe: None,
            });
            wait_for_count(&events, "paused:svc:false", i);
            // +1: the boot arm already emitted one `armed:svc`.
            wait_for_count(&events, "armed:svc", i + 1);
            sender.send(ServiceControl::Stop("svc".into()));
            // +1: Phase A's settle already emitted one `paused:svc:true`.
            wait_for_count(&events, "paused:svc:true", i + 1);
        }

        // End the run (the service is `Stopped`, so the drain is vacuous), then read the
        // detector: the run returns only once every service thread has joined.
        signals.release();
        let outcome = join_within(run, RUN_DEADLINE);
        assert_eq!(outcome, Shutdown::Graceful);
        assert!(!groups.killed());
        assert!(
            !overlapped.load(SeqCst),
            "no two runner bodies of the same service ran concurrently under control spam",
        );
        assert_eq!(
            active.load(SeqCst),
            0,
            "every runner call balanced its enter/exit once the run settled",
        );
    }

    // ---- ADR-0052 §5: ServiceControl::Restart + the re-arm on the Stopped edge ----

    /// How many times `needle` was observed — the un-blocking sibling of
    /// [`wait_for_count`], for asserting an event did **not** repeat.
    fn count_of(events: &Arc<Mutex<Vec<String>>>, needle: &str) -> usize {
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| *e == needle)
            .count()
    }

    /// Every `armed:`/`paused:` event for `service`, in order — the lifecycle-transition
    /// stream a `Restart` is defined by (`paused:false` then `armed`, and never a
    /// `paused:true`, because a restart does not park).
    fn lifecycle_of(events: &Arc<Mutex<Vec<String>>>, service: &str) -> Vec<String> {
        let armed = format!("armed:{service}");
        let paused = format!("paused:{service}:");
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| **e == armed || e.starts_with(&paused))
            .cloned()
            .collect()
    }

    /// Builds a service whose *run* blocks on `runner`'s gate, so a control can be
    /// dispatched with the service pinned mid-run (its join necessarily still pending).
    fn gated_service(name: &str, runner: GatedRunner) -> SupervisedService {
        SupervisedService {
            name: name.to_owned(),
            configuration: None,
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            clock: Arc::new(FakeClock::new(vec![Tick::Elapsed, Tick::UntilStop])),
            runner: Arc::new(runner),
            init: Body::default(),
            cleanup: Body::default(),
            on_fail: Body::default(),
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: stdio_sink(),
            trace: TraceHandle::noop(),
            queue: None,
        }
    }

    /// An idle, never-running service that exists only to be [`barrier`]'d against.
    fn probe_service() -> SupervisedService {
        service("probe", vec![Tick::UntilStop])
    }

    /// Stops the idle `probe` service and blocks until it settles — a **FIFO barrier**, not
    /// a sleep. One supervisor loop dispatches the single control stream in order, so
    /// observing `probe`'s settle proves every control queued *before* this one has
    /// already been dispatched. That lets a gated-run test open its gate only once the
    /// controls under test have landed, which is what makes "a `Stop` reached the service
    /// while it was still `Restarting`" a deterministic fact rather than a timing hope.
    fn barrier(sender: &ControlSender, events: &Arc<Mutex<Vec<String>>>) {
        sender.send(ServiceControl::Stop("probe".into()));
        wait_for(events, "paused:probe:true");
    }

    #[test]
    fn restart_never_rearms_before_the_join_completes() {
        // The test the naive "`Stop` then `Start`" implementation ADR-0052 §5 rejects
        // would fail: with a run wedged open, the old thread has NOT joined, so no re-arm
        // may happen yet (a second arm would run two `on_trigger` threads at once). We
        // gate the run, `Restart`, assert no re-arm, then release and watch it land.
        let runner = GatedRunner::new();
        let entered = runner.entered_signal();
        let gate = runner.gate();
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let (sender, inbox) = control_channel();
        let supervisor = Supervisor::new(vec![gated_service("svc", runner), probe_service()])
            .with_reporter(reporter)
            .with_control(Some(inbox));

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(&sig_for_run, groups_for_run.as_ref(), &|_| {}));

        // A run is in flight and stuck on the gate.
        wait_flag(&entered, "entered");
        sender.send(ServiceControl::Restart { name: "svc".into() });

        // The join is pending: nothing may re-arm yet. The FIFO barrier proves the
        // `Restart` above was dispatched, so the absence below is the deferral, not a
        // race (the sibling idiom of `stop_emits_paused_only_after_…`).
        barrier(&sender, &events);
        assert_eq!(
            count_of(&events, "armed:svc"),
            1,
            "no re-arm may precede the join; saw {:?}",
            *events.lock().unwrap()
        );
        assert_eq!(count_of(&events, "paused:svc:false"), 0);

        // Release the gate: the run returns, the drive sees the flipped stop, cleanup
        // runs, the thread joins, and the joiner's Event::Stopped re-arms it THEN.
        set_flag(&gate);
        wait_for_count(&events, "armed:svc", 2);

        signals.release();
        let outcome = run.join().unwrap();
        assert_eq!(outcome, Shutdown::Graceful);
        assert!(!groups.killed());
        // Arm 2 parks only on the final drain — the restart itself never emitted a park.
        assert_eq!(count_of(&events, "paused:svc:true"), 1);
    }

    #[test]
    fn restart_on_a_stopped_service_starts_it() {
        // ADR-0052 §8: with nothing to drain, restart IS start. An `autostart: false`
        // service is parked `Stopped` at boot, un-armed; a `Restart` arms it.
        let mut svc = service("svc", vec![Tick::UntilStop]);
        svc.autostart = false;
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let (sender, inbox) = control_channel();
        let supervisor = Supervisor::new(vec![svc])
            .with_reporter(reporter)
            .with_control(Some(inbox));

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(&sig_for_run, groups_for_run.as_ref(), &|_| {}));

        wait_for(&events, "paused:svc:true"); // boot-parked, never armed
        sender.send(ServiceControl::Restart { name: "svc".into() });
        wait_for(&events, "armed:svc");

        signals.release();
        let outcome = run.join().unwrap();
        assert_eq!(outcome, Shutdown::Graceful);
        assert!(!groups.killed());
        assert_eq!(
            lifecycle_of(&events, "svc"),
            vec![
                "paused:svc:true".to_owned(),  // boot: autostart false
                "paused:svc:false".to_owned(), // the restart un-pauses …
                "armed:svc".to_owned(),        // … and arms, identically to a `Start`
                "paused:svc:true".to_owned(),  // the final drain
            ],
        );
    }

    #[test]
    fn restart_on_a_stopping_service_is_a_noop() {
        // This mirrors the `Start` guard: never race a thread whose `cleanup` has not finished.
        // A `Stop` pins the service `Stopping` (its gated run keeps the join pending);
        // the `Restart` behind it must be dropped, and the service must simply park.
        let runner = GatedRunner::new();
        let entered = runner.entered_signal();
        let gate = runner.gate();
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let (sender, inbox) = control_channel();
        let supervisor = Supervisor::new(vec![gated_service("svc", runner), probe_service()])
            .with_reporter(reporter)
            .with_control(Some(inbox));

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(&sig_for_run, groups_for_run.as_ref(), &|_| {}));

        wait_flag(&entered, "entered");
        sender.send(ServiceControl::Stop("svc".into()));
        sender.send(ServiceControl::Restart { name: "svc".into() });
        // Both landed while the gate holds the join open — so the `Restart` genuinely met
        // a `Stopping` service, not a settled one.
        barrier(&sender, &events);
        assert_eq!(count_of(&events, "paused:svc:false"), 0);

        // The gate opens: the pending join settles the `Stop`, and the dropped `Restart`
        // leaves nothing behind — the service parks and stays parked.
        set_flag(&gate);
        wait_for(&events, "paused:svc:true");

        signals.release();
        let outcome = run.join().unwrap();
        assert_eq!(outcome, Shutdown::Graceful);
        assert!(!groups.killed());
        assert_eq!(
            count_of(&events, "armed:svc"),
            1,
            "the Restart never re-armed"
        );
        assert_eq!(count_of(&events, "paused:svc:true"), 1);
        assert_eq!(count_of(&events, "paused:svc:false"), 0);
    }

    #[test]
    fn restarting_an_orphan_stops_it_and_never_rearms_it() {
        // ADR-0028: `r` on an orphan is stop-only. A reload marks a service whose definition
        // it removed while a run was in flight; a `Restart` then drains it as `Stop` does
        // (`stopping` at the flip, `paused(true)` on the join, the waiter `Completed`), and
        // nothing after it, a second `Restart` or a `Start`, arms it again.
        let stop = StopToken::new();
        let runner = GatedRunner::new();
        let entered = runner.entered_signal();
        let gate = runner.gate();
        let (sender, events, signals, run) = spawn_run(vec![gated_service("svc", runner)]);
        wait_flag(&entered, "entered");

        sender.send(ServiceControl::Orphan("svc".into()));
        let restart = pending(
            &sender,
            ServiceControl::Restart { name: "svc".into() },
            &stop,
        );
        dispatched(&sender);
        assert_eq!(
            count_of(&events, "stopping:svc"),
            1,
            "the restart is announced as the stop it is"
        );

        set_flag(&gate);
        assert_eq!(
            settle(restart, &stop),
            LifecycleOutcome::Completed,
            "the restart rides the stop's `Stopped` edge",
        );
        wait_for(&events, "paused:svc:true");

        sender.send(ServiceControl::Restart { name: "svc".into() });
        sender.send(ServiceControl::Start {
            name: "svc".into(),
            recipe: None,
        });
        dispatched(&sender);

        signals.release();
        assert_eq!(join_within(run, RUN_DEADLINE), Shutdown::Graceful);
        assert_eq!(
            count_of(&events, "armed:svc"),
            1,
            "only the boot arm; saw {:?}",
            *events.lock().unwrap()
        );
        assert_eq!(
            count_of(&events, "paused:svc:false"),
            0,
            "nothing un-paused it"
        );
    }

    #[test]
    fn orphaning_a_restarting_service_parks_it() {
        // A reload that orphans a service caught mid-restart (an `r` landed before the reload
        // did) cancels the pending re-arm: the join parks it, and the restart's waiter hears
        // `Superseded`, as when a `Stop` overtakes a restart.
        let stop = StopToken::new();
        let runner = GatedRunner::new();
        let entered = runner.entered_signal();
        let gate = runner.gate();
        let (sender, events, signals, run) = spawn_run(vec![gated_service("svc", runner)]);
        wait_flag(&entered, "entered");

        let restart = pending(
            &sender,
            ServiceControl::Restart { name: "svc".into() },
            &stop,
        );
        wait_for(&events, "stopping:svc");
        sender.send(ServiceControl::Orphan("svc".into()));
        dispatched(&sender);

        set_flag(&gate);
        assert_eq!(
            settle(restart, &stop),
            LifecycleOutcome::Superseded,
            "the orphan mark cancelled the pending re-arm",
        );
        wait_for(&events, "paused:svc:true");
        dispatched(&sender);

        signals.release();
        assert_eq!(join_within(run, RUN_DEADLINE), Shutdown::Graceful);
        assert_eq!(
            count_of(&events, "armed:svc"),
            1,
            "only the boot arm; saw {:?}",
            *events.lock().unwrap()
        );
        assert_eq!(count_of(&events, "stopping:svc"), 1, "the park is silent");
        assert_eq!(count_of(&events, "paused:svc:false"), 0);
    }

    #[test]
    fn a_restage_an_insert_or_a_recipe_lifts_the_orphan_mark() {
        // Each of the three ways a definition comes back lifts the mark, so the service
        // restarts or starts again: a `Restage` adopts the running orphan, an `Insert` gives
        // the stopped one a recipe a plain `Start` then arms, and a `Start` may carry one.
        let stop = StopToken::new();
        let names = ["restaged", "inserted", "recipe"];
        let (sender, events, signals, run) = spawn_run(
            names
                .iter()
                .map(|name| service(name, vec![Tick::UntilStop]))
                .collect(),
        );
        for name in names {
            wait_for(&events, &format!("armed:{name}"));
            sender.send(ServiceControl::Orphan(name.into()));
        }

        sender.send(ServiceControl::Restage {
            name: "restaged".into(),
            recipe: Box::new(service("restaged", vec![Tick::UntilStop])),
        });
        assert_eq!(
            awaited(
                &sender,
                ServiceControl::Restart {
                    name: "restaged".into()
                },
                &stop
            ),
            LifecycleOutcome::Completed,
        );
        wait_for_count(&events, "armed:restaged", 2);
        assert_eq!(
            count_of(&events, "paused:restaged:true"),
            0,
            "a restaged service restarts, it never parks"
        );

        for name in ["inserted", "recipe"] {
            assert_eq!(
                awaited(&sender, ServiceControl::Stop(name.into()), &stop),
                LifecycleOutcome::Completed,
            );
            assert_eq!(
                awaited(
                    &sender,
                    ServiceControl::Start {
                        name: name.into(),
                        recipe: None
                    },
                    &stop
                ),
                LifecycleOutcome::NoOp,
                "{name}: a stopped orphan has nothing to arm onto",
            );
        }
        sender.send(ServiceControl::Insert(Box::new(service(
            "inserted",
            vec![Tick::UntilStop],
        ))));
        let starts = [
            ("inserted", None),
            (
                "recipe",
                Some(Box::new(service("recipe", vec![Tick::UntilStop]))),
            ),
        ];
        for (name, recipe) in starts {
            assert_eq!(
                awaited(
                    &sender,
                    ServiceControl::Start {
                        name: name.into(),
                        recipe
                    },
                    &stop
                ),
                LifecycleOutcome::Completed,
                "{name}: its definition is back",
            );
            wait_for_count(&events, &format!("armed:{name}"), 2);
        }

        signals.release();
        assert_eq!(join_within(run, RUN_DEADLINE), Shutdown::Graceful);
    }

    /// An idle `manual`-triggered service whose drive returns **at once** (the first tick is
    /// `Interrupted` with no run pending, which `wait_or_run_now` reads as a drain), so a
    /// state-level test can arm a real thread and have it finish on its own — no token to
    /// flip, nothing left blocked.
    fn self_terminating_service(name: &str) -> SupervisedService {
        SupervisedService {
            name: name.to_owned(),
            configuration: None,
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(ManualTrigger::new(base())),
            runner: Arc::new(RecordingRunner::new()),
            clock: Arc::new(FakeClock::new(vec![Tick::Interrupted])),
            init: Body::default(),
            cleanup: Body::default(),
            on_fail: Body::default(),
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: stdio_sink(),
            trace: TraceHandle::noop(),
            queue: None,
        }
    }

    // --- `run_missed`: the stop edge forgets a parked service's due record --

    /// The two services every stop-edge test drives, and the gap their records hold — a
    /// `daily` service half a day from its next instant, plus a sibling that must be left
    /// alone by every clear.
    const DUE_OWNER: &str = "lunchbox.reports";
    const DUE_SIBLING: &str = "lunchbox.sweep";
    const DUE_GAP: Duration = Duration::from_hours(12);

    /// A journal holding a record for both services, as a previous run left it.
    fn seeded_due() -> Arc<RecordingDueJournal> {
        let journal = Arc::new(RecordingDueJournal::seeded(DUE_OWNER, DUE_GAP));
        journal.seed(DUE_SIBLING, DUE_GAP);
        journal
    }

    /// Dispatches one ack-less command against `services` **with a due journal attached** —
    /// the `run_missed` counterpart of [`dispatch`], which attaches none.
    fn dispatch_due(
        command: ServiceControl,
        services: &mut HashMap<String, Service>,
        tx: &mpsc::Sender<Event>,
        reporter: &Arc<dyn Reporter>,
        sender: &ControlSender,
        due: &RecordingDueJournal,
    ) {
        dispatch_control(
            ControlRequest {
                command,
                ack: None,
                scope: ControlScope::One,
            },
            services,
            &Dispatch {
                tx,
                reporter,
                control: sender,
                roster: &Roster::default(),
                groups: &MockProcessGroups::new(),
                active_runs: &ActiveRuns::new(),
                due: Some(due),
            },
        );
    }

    /// A table of live, self-terminating services armed on their own threads, one per
    /// name — the shape the stop/restart/crash arms really act on.
    fn armed_table(
        names: &[&str],
        reporter: &Arc<dyn Reporter>,
        sender: &ControlSender,
    ) -> HashMap<String, Service> {
        let mut services = HashMap::new();
        for name in names {
            let spec = build_retained(
                self_terminating_service(name),
                reporter,
                sender,
                &Roster::default(),
            );
            let (handle, stop) = spec.arm(None);
            services.insert(
                (*name).to_owned(),
                Service {
                    forget_due_on_settle: false,
                    orphan: false,
                    spec,
                    staged: None,
                    state: ServiceState::Running { stop, handle },
                },
            );
        }
        services
    }

    /// Which edges forget a service's due record (`run_missed`), one row per (setup, edge)
    /// → the owner's record; a sibling's record is always left alone. A service stopped
    /// by hand is *parked*: its next `Start` anchors a fresh period, no make-up run, and
    /// whoever sent the stop (the operator's `[x]`, an `afkd_stop` step, a `stop_on_error`
    /// park, a pool retire) lands on the one arm. The clear sits above the
    /// unknown-service guard, so an idempotent stop clears too and an unknown name faults
    /// nothing. `Restart` is deliberately left alone: the service re-arms at once, so
    /// nothing was missed (the contrast that makes the `Stop` clear meaningful rather than
    /// a blanket wipe). A `Remove` clears only on the branch that actually removes, or
    /// ADR-0047's recycled `pool.1` would inherit the retired copy's due instant. afkd's
    /// own parks forget too: the init-crash park (a *stale* notice naming a thread that
    /// is no longer the live handle parks nothing, so forgets nothing), and the ADR-0043
    /// `autostart no` seed, even if an `autostart yes` run left a record behind.
    #[test]
    fn which_edges_forget_the_due_record() {
        enum Edge {
            Control(ServiceControl),
            Crash { stale: bool },
            Seed,
        }
        let stop = |name: &str| Edge::Control(ServiceControl::Stop(name.into()));
        let rows = [
            ("stop a running service", true, stop(DUE_OWNER), None),
            ("stop a stopped service", false, stop(DUE_OWNER), None),
            (
                "stop an unknown name",
                true,
                stop("lunchbox.gone"),
                Some(DUE_GAP),
            ),
            (
                "restart",
                true,
                Edge::Control(ServiceControl::Restart {
                    name: DUE_OWNER.into(),
                }),
                Some(DUE_GAP),
            ),
            (
                "remove a stopped service",
                false,
                Edge::Control(ServiceControl::Remove(DUE_OWNER.into())),
                None,
            ),
            (
                "remove a live service",
                true,
                Edge::Control(ServiceControl::Remove(DUE_OWNER.into())),
                Some(DUE_GAP),
            ),
            (
                "the init-crash park",
                true,
                Edge::Crash { stale: false },
                None,
            ),
            (
                "a stale crash notice",
                true,
                Edge::Crash { stale: true },
                Some(DUE_GAP),
            ),
            ("the autostart-no seed", false, Edge::Seed, None),
        ];
        for (label, running, edge, recorded) in rows {
            let recorder = Arc::new(RecordingReporter::new());
            let events = recorder.events();
            let reporter: Arc<dyn Reporter> = recorder;
            let (sender, _inbox) = control_channel();
            let (tx, _rx) = mpsc::channel();
            let due = seeded_due();
            let mut services = if running {
                armed_table(&[DUE_OWNER], &reporter, &sender)
            } else {
                let spec = build_retained(
                    self_terminating_service(DUE_OWNER),
                    &reporter,
                    &sender,
                    &Roster::default(),
                );
                HashMap::from([(
                    DUE_OWNER.to_owned(),
                    Service {
                        forget_due_on_settle: false,
                        orphan: false,
                        spec,
                        staged: None,
                        state: ServiceState::Stopped,
                    },
                )])
            };
            let command = match edge {
                Edge::Control(command) => Some(command),
                Edge::Crash { stale } => {
                    let ServiceState::Running { handle, .. } = &services[DUE_OWNER].state else {
                        panic!("the fixture arms the service Running");
                    };
                    let thread = if stale {
                        thread::current().id()
                    } else {
                        handle.thread().id()
                    };
                    wait_for(&events, &format!("armed:{DUE_OWNER}"));
                    Some(ServiceControl::Crashed {
                        name: DUE_OWNER.into(),
                        reason: INIT_FAULT.into(),
                        thread,
                    })
                }
                Edge::Seed => {
                    let mut parked = service(DUE_OWNER, vec![Tick::Interrupted]);
                    parked.autostart = false;
                    services = arm_all(
                        vec![parked],
                        &reporter,
                        &sender,
                        &Roster::default(),
                        Some(due.as_ref()),
                    );
                    assert!(matches!(services[DUE_OWNER].state, ServiceState::Stopped));
                    None
                }
            };
            if let Some(command) = command {
                dispatch_due(command, &mut services, &tx, &reporter, &sender, &due);
            }
            assert_eq!(
                (due.recorded(DUE_OWNER), due.recorded(DUE_SIBLING)),
                (recorded, Some(DUE_GAP)),
                "{label}"
            );
        }
    }

    #[test]
    fn a_graceful_daemon_wide_drain_leaves_every_due_record_in_place() {
        // The rule that makes `run_missed` mean anything: only *afkd not running* earns a
        // make-up, so a shutdown must look nothing like a hand stop. `drain_or_force`
        // flips each token in place and dispatches no `ServiceControl` at all, so this
        // holds by construction — asserted here so the construction cannot quietly change.
        let due = seeded_due();
        let supervisor = Supervisor::new(vec![
            service(DUE_OWNER, vec![Tick::UntilStop]),
            service(DUE_SIBLING, vec![Tick::UntilStop]),
        ])
        .with_due_journal(Some(Arc::clone(&due) as Arc<dyn DueJournal>));
        let signals: Arc<dyn SignalSource + Send + Sync> = Arc::new(ScriptedSignals::new(1));
        let groups = MockProcessGroups::new();

        assert_eq!(
            supervisor.run(&signals, &groups, &|_| {}),
            Shutdown::Graceful
        );

        assert_eq!(due.recorded(DUE_OWNER), Some(DUE_GAP));
        assert_eq!(due.recorded(DUE_SIBLING), Some(DUE_GAP));
        assert!(
            !due.calls().iter().any(|c| c.starts_with("clear:")),
            "a drain must clear nothing; saw {:?}",
            due.calls(),
        );
    }

    // --- `run_missed`: a stop landing *mid-run* forgets it too ------------------------

    /// The period the mid-run owner's trigger re-anchors to after its run — distinct
    /// from the seeded [`DUE_GAP`], so *pre-run*, *post-run* and *absent* are three
    /// telling-apart values and no assertion below can pass vacuously.
    const DUE_PERIOD: Duration = Duration::from_hours(24);

    /// The `run_missed` twin of [`gated_service`]: the same gate-blocked run, but on a real
    /// `every 24h` [`IntervalTrigger`] bound to `journal` under `name`. So the arm restores
    /// the recorded remaining and the drive loop re-anchors it *after* the run returns —
    /// the write that undoes a dispatch-time clear, reproduced at the real seam.
    fn due_gated_service(
        name: &str,
        runner: GatedRunner,
        journal: &Arc<RecordingDueJournal>,
    ) -> SupervisedService {
        let mut svc = gated_service(name, runner);
        svc.trigger = Arc::new(
            IntervalTrigger::new(DurationSpec::Fixed(DUE_PERIOD), base()).with_due(
                DueTracker::new(Arc::clone(journal) as Arc<dyn DueJournal>, name),
            ),
        );
        svc
    }

    /// [`DUE_OWNER`] armed on its own thread and pinned **mid-run** (its `run_once` blocked
    /// on a gate, its own [`StopToken`] published), beside a plain [`DUE_SIBLING`] every
    /// clear must leave alone. The state a `Stop` has to land on for the re-anchor race to
    /// bite: the operator's `[x]` on a card that is busy, which is the common case for the
    /// minutes-long agent runs `run_missed` is written for.
    struct MidRun {
        services: HashMap<String, Service>,
        /// Opened by [`MidRun::release`] to let the blocked run return.
        gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
        /// The in-flight drive loop's own token, published by the run before it blocked.
        loop_stop: Arc<Mutex<Option<StopToken>>>,
    }

    impl MidRun {
        /// The `run_missed` shape: the owner's trigger is bound to `journal`.
        fn bound(
            journal: &Arc<RecordingDueJournal>,
            reporter: &Arc<dyn Reporter>,
            sender: &ControlSender,
        ) -> Self {
            Self::arm(
                |runner| due_gated_service(DUE_OWNER, runner, journal),
                reporter,
                sender,
            )
        }

        /// Arms the owner `build`s from a gated runner beside the sibling, and blocks until
        /// its run is in flight.
        fn arm(
            build: impl FnOnce(GatedRunner) -> SupervisedService,
            reporter: &Arc<dyn Reporter>,
            sender: &ControlSender,
        ) -> Self {
            // Take the handshakes before the runner disappears into the retained spec.
            let runner = GatedRunner::new();
            let entered = runner.entered_signal();
            let gate = runner.gate();
            let loop_stop = runner.loop_stop();

            let mut services = armed_table(&[DUE_SIBLING], reporter, sender);
            let spec = build_retained(build(runner), reporter, sender, &Roster::default());
            let (handle, stop) = spec.arm(None);
            services.insert(
                DUE_OWNER.to_owned(),
                Service {
                    forget_due_on_settle: false,
                    orphan: false,
                    spec,
                    staged: None,
                    state: ServiceState::Running { stop, handle },
                },
            );
            // Not a sleep: the run itself signals this the moment it is in flight, so
            // every control dispatched below provably lands mid-run.
            wait_flag(&entered, "entered");
            Self {
                services,
                gate,
                loop_stop,
            }
        }

        /// Lets the blocked run return, so the drive loop takes its post-run re-anchor and
        /// then drains.
        fn release(&self) {
            set_flag(&self.gate);
        }

        /// The in-flight loop's own token — the one a control `Stop` (or the drain) flips.
        fn loop_stop(&self) -> StopToken {
            lock(&self.loop_stop)
                .clone()
                .expect("the run publishes its token before announcing it entered")
        }

        /// Blocks for the owner's joiner to report its thread joined — the terminal edge
        /// `finish_stop` rides.
        fn joined(rx: &mpsc::Receiver<Event>) {
            let Ok(Event::Stopped(name)) = rx.recv() else {
                panic!("an off-loaded stop must report its join");
            };
            assert_eq!(name, DUE_OWNER, "the owner's joiner reports the owner");
        }
    }

    /// The re-anchor the drive loop takes on its way out of the gated run — the write the
    /// settle has to beat.
    fn post_run_write() -> String {
        format!("set:{DUE_OWNER}:{}s", DUE_PERIOD.as_secs())
    }

    #[test]
    fn a_stop_landing_mid_run_forgets_the_due_record_at_the_settle() {
        // The dispatch-time clear lands while the service's drive loop is still inside
        // `run_once`, and a loop that re-anchored on that run's return would restore the very
        // record it just had cleared — so the next `[s]`, however much later, would run a
        // make-up the operator's hand stop forfeits. Since these are agent runs that take
        // minutes, "stopped while busy" is the *common* case, and it must not behave
        // differently from "stopped while idle" (which already forgets).
        let reporter: Arc<dyn Reporter> = Arc::new(RecordingReporter::new());
        let (sender, _inbox) = control_channel();
        let (tx, rx) = mpsc::channel();
        let due = seeded_due();
        let mut run = MidRun::bound(&due, &reporter, &sender);

        // The operator's `[x]`, delivered with the run provably in flight.
        dispatch_due(
            ServiceControl::Stop(DUE_OWNER.into()),
            &mut run.services,
            &tx,
            &reporter,
            &sender,
            &due,
        );
        run.release();
        MidRun::joined(&rx);
        assert!(finish_stop(
            DUE_OWNER,
            &mut run.services,
            Some(due.as_ref())
        ));

        assert_eq!(
            due.recorded(DUE_OWNER),
            None,
            "a service stopped mid-run is parked, so its next Start anchors fresh",
        );
        let calls = due.calls();
        assert!(
            calls.contains(&post_run_write()),
            "the re-anchor must really have happened — otherwise this test proves nothing; \
             saw {calls:?}",
        );
        assert_eq!(
            calls.last().map(String::as_str),
            Some(format!("clear:{DUE_OWNER}").as_str()),
            "the settle is the last word: it lands after the drive loop's post-run write; \
             saw {calls:?}",
        );
        assert_eq!(
            due.recorded(DUE_SIBLING),
            Some(DUE_GAP),
            "a stop must not disturb another service's schedule",
        );
        assert!(
            !calls.iter().any(|c| c == &format!("clear:{DUE_SIBLING}")),
            "and must not even reach for it; saw {calls:?}",
        );
        assert!(matches!(
            run.services[DUE_OWNER].state,
            ServiceState::Stopped
        ));
    }

    /// Runs [`drain_or_force`] over a hand-built table, with no reporter, no run times
    /// (one band) and nothing listening to its daemon-log lines.
    fn drain_table(
        rx: &mpsc::Receiver<Event>,
        tx: &mpsc::Sender<Event>,
        services: &mut HashMap<String, Service>,
        groups: &dyn ProcessGroups,
        due: Option<&dyn DueJournal>,
    ) -> Shutdown {
        let reporter: Arc<dyn Reporter> = Arc::new(NoopReporter);
        let (control, _inbox) = control_channel();
        drain_or_force(
            rx,
            services,
            &Dispatch {
                tx,
                reporter: &reporter,
                control: &control,
                roster: &Roster::default(),
                groups,
                active_runs: &ActiveRuns::new(),
                due,
            },
            &NoRunTimes,
            &|_| {},
        )
    }

    #[test]
    fn a_stop_that_settles_inside_the_drain_still_forgets_the_due_record() {
        // The stop is dispatched, then the daemon quits before its join lands — so the
        // settle happens inside `drain_or_force`, the drain's own `finish_stop` site. The
        // park intent has to survive that hand-off, or a `[x]` immediately followed by
        // `afkd_quit` (or a Ctrl-C) silently keeps the record the `[x]` forfeited.
        let reporter: Arc<dyn Reporter> = Arc::new(RecordingReporter::new());
        let (sender, _inbox) = control_channel();
        let (tx, rx) = mpsc::channel();
        let due = seeded_due();
        let mut run = MidRun::bound(&due, &reporter, &sender);

        dispatch_due(
            ServiceControl::Stop(DUE_OWNER.into()),
            &mut run.services,
            &tx,
            &reporter,
            &sender,
            &due,
        );
        run.release();

        // The entry is `Stopping` with its dispatch-time joiner in flight: the drain counts
        // it, waits for that joiner's `Event::Stopped`, and settles it.
        let groups = MockProcessGroups::new();
        assert_eq!(
            drain_table(&rx, &tx, &mut run.services, &groups, Some(due.as_ref())),
            Shutdown::Graceful
        );

        assert_eq!(
            due.recorded(DUE_OWNER),
            None,
            "the stop's park is honoured whichever settle site reaches the join",
        );
        assert!(
            due.calls().contains(&post_run_write()),
            "the re-anchor must really have happened; saw {:?}",
            due.calls(),
        );
        assert_eq!(
            due.recorded(DUE_SIBLING),
            Some(DUE_GAP),
            "the sibling was drained, not stopped, so it keeps its instant",
        );
    }

    #[test]
    fn a_stop_overtaking_a_pending_restart_forgets_the_due_record() {
        // A `Restart` keeps the record (it re-arms at once — nothing was missed), so the
        // downgrade at the `Restarting` arm is where the two meanings meet: the stop cancels
        // the pending re-arm, and it must forfeit the make-up with it. The restart's own
        // joiner owns the join here, so this is the branch where the settle — not the
        // dispatch — is the only thing that can win against the post-run write.
        let reporter: Arc<dyn Reporter> = Arc::new(RecordingReporter::new());
        let (sender, _inbox) = control_channel();
        let (tx, rx) = mpsc::channel();
        let due = seeded_due();
        let mut run = MidRun::bound(&due, &reporter, &sender);

        dispatch_due(
            ServiceControl::Restart {
                name: DUE_OWNER.into(),
            },
            &mut run.services,
            &tx,
            &reporter,
            &sender,
            &due,
        );
        assert!(
            matches!(
                run.services[DUE_OWNER].state,
                ServiceState::Restarting { .. }
            ),
            "the restart is pending on the in-flight run",
        );
        dispatch_due(
            ServiceControl::Stop(DUE_OWNER.into()),
            &mut run.services,
            &tx,
            &reporter,
            &sender,
            &due,
        );
        run.release();
        MidRun::joined(&rx);
        assert!(finish_stop(
            DUE_OWNER,
            &mut run.services,
            Some(due.as_ref())
        ));

        assert!(
            matches!(run.services[DUE_OWNER].state, ServiceState::Stopped),
            "last writer wins: the stop parks the service instead of re-arming it",
        );
        assert_eq!(
            due.recorded(DUE_OWNER),
            None,
            "and the park it won forfeits the make-up the restart would have kept",
        );
        assert!(
            due.calls().contains(&post_run_write()),
            "the re-anchor must really have happened; saw {:?}",
            due.calls(),
        );
    }

    #[test]
    fn a_drain_landing_mid_run_leaves_the_post_run_due_record() {
        // The mirror that pins the forgetting to the **supervisor**. A graceful drain flips exactly
        // the same token a `Stop` does, so the tempting shortcut — "skip the post-run write
        // when the token is flipped" — would look right here and be wrong: the *pre*-run
        // record (the instant that just ran) would survive, read back as already due at the
        // next boot, and make a duplicate run up. Only `afkd not running` earns a make-up, so
        // the drain must leave the **post**-run instant standing and clear nothing.
        let reporter: Arc<dyn Reporter> = Arc::new(RecordingReporter::new());
        let (sender, _inbox) = control_channel();
        let (tx, rx) = mpsc::channel();
        let due = seeded_due();
        let mut run = MidRun::bound(&due, &reporter, &sender);

        // The drain has to flip the token while the run is still in flight, so the gate is
        // opened by a helper that waits for that flip — never a plain `thread::scope`, whose
        // panic would hang the join instead of failing it.
        let token = run.loop_stop();
        let gate = Arc::clone(&run.gate);
        let releaser = thread::spawn(move || {
            let flipped = await_stop_flip(&token);
            set_flag(&gate);
            flipped
        });

        let groups = MockProcessGroups::new();
        let outcome = drain_table(&rx, &tx, &mut run.services, &groups, Some(due.as_ref()));
        assert!(
            releaser.join().expect("the releaser must not panic"),
            "the drain must flip the in-flight run's own token",
        );
        assert_eq!(outcome, Shutdown::Graceful);

        assert_eq!(
            due.recorded(DUE_OWNER),
            Some(DUE_PERIOD),
            "a drain keeps the record the drive loop wrote on its way out",
        );
        assert_ne!(
            due.recorded(DUE_OWNER),
            Some(DUE_GAP),
            "and it is the NEXT instant, not the one that just ran — otherwise the next \
             boot would make a duplicate run up",
        );
        assert_eq!(due.recorded(DUE_SIBLING), Some(DUE_GAP));
        assert!(
            !due.calls().iter().any(|c| c.starts_with("clear:")),
            "a shutdown is not a park, mid-run or not; saw {:?}",
            due.calls(),
        );
    }

    // --- the admission edges a control client reads (ADR-0079 §2a) ----------------

    /// Dispatches one command **with an ack** against `services`, returning the reporter calls
    /// it made before returning and the ack's outcome (`None` = still parked). The seam
    /// [`the_admission_edges_a_control_client_reads`] reads: both halves of what a client
    /// hears back, taken synchronously, with no supervisor loop to race.
    fn dispatch_and_hear(
        command: ServiceControl,
        services: &mut HashMap<String, Service>,
        tx: &mpsc::Sender<Event>,
        reporter: &Arc<dyn Reporter>,
        events: &Arc<Mutex<Vec<String>>>,
        sender: &ControlSender,
    ) -> (Vec<String>, Option<LifecycleOutcome>) {
        events.lock().unwrap().clear();
        let conn = StopToken::new();
        let (ack, waiter) = crate::control::AckWaiter::pair(&conn);
        dispatch_control(
            ControlRequest {
                command,
                ack: Some(ack),
                scope: ControlScope::One,
            },
            services,
            &Dispatch {
                tx,
                reporter,
                control: sender,
                roster: &Roster::default(),
                groups: &MockProcessGroups::new(),
                active_runs: &ActiveRuns::new(),
                due: None,
            },
        );
        // The fixture's own service threads announce `armed` from *their* thread whenever
        // their `init` finishes, which is not a dispatch edge and can land at any moment.
        // Dropping it is the point rather than a convenience: `armed` is the **outcome** a
        // client settles on, and this test is about what the dispatch itself says.
        let said: Vec<String> = events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| !e.starts_with("armed:"))
            .cloned()
            .collect();
        // A zero-budget probe: `wait` reads the cell *after* one `clock.wait`, and this
        // clock's script returns at once — so a resolved ack yields its outcome and an
        // unresolved one yields `TimedOut`, which no dispatch arm ever resolves.
        let settled = match waiter.wait(
            &FakeClock::new(vec![Tick::Elapsed]),
            &StopToken::new(),
            Some(Duration::ZERO),
        ) {
            LifecycleOutcome::TimedOut => None,
            other => Some(other),
        };
        (said, settled)
    }

    #[test]
    fn the_admission_edges_a_control_client_reads() {
        // The drift guard for `afk stop <svc>` and its siblings (ADR-0079 §2a). A one-shot
        // control client cannot see the service table: it decides how long to wait from a
        // matrix of "which (verb, state) pairs does the daemon answer *promptly*", derived
        // from these very arms. Each cell below is one row of that matrix, asserted as the
        // reporter calls made **before dispatch returns** plus the ack's state — so a future
        // edit that moves an emit (or silences one) reddens here rather than silently
        // turning a CLI verb's report into a lie.
        let recorder = Arc::new(StoppingRecorder::new());
        let events = recorder.events();
        let reporter: Arc<dyn Reporter> = recorder;
        let (sender, _inbox) = control_channel();
        let (tx, _rx) = mpsc::channel();
        let name = "lunchbox.develop";
        let mut services = armed_table(&[name], &reporter, &sender);

        // `stop` at a live service: announced synchronously at the token flip, and the ack
        // parks on the join. **Prompt** — the client hears `ServiceStopping` at once.
        let (said, settled) = dispatch_and_hear(
            ServiceControl::Stop(name.into()),
            &mut services,
            &tx,
            &reporter,
            &events,
            &sender,
        );
        assert_eq!(said, vec![format!("stopping:{name}")]);
        assert_eq!(settled, None, "a live stop parks its waiter on the join");

        // `stop` onto that in-flight stop: the waiters join and **nothing at all** is
        // emitted until the join lands. **Drains** — holding this to an accept deadline
        // would report a daemon that did not answer for a command it accepted.
        let (said, settled) = dispatch_and_hear(
            ServiceControl::Stop(name.into()),
            &mut services,
            &tx,
            &reporter,
            &events,
            &sender,
        );
        assert!(
            said.is_empty(),
            "a joining stop announces nothing: {said:?}"
        );
        assert_eq!(settled, None, "…and its ack parks alongside the first one");

        // The service parks for real, and the two waiters settle together.
        assert!(finish_stop(name, &mut services, None));
        assert!(
            events
                .lock()
                .unwrap()
                .contains(&format!("paused:{name}:true")),
            "the join is the edge that finally answers both stops"
        );

        // `run` and `force` at a **parked** service, which can take neither: both resolve `NoOp`
        // **immediately** and emit nothing. **Prompt** — and it is only the daemon's ack
        // watch that carries that decline to the client (`host::to_service_control`), which is
        // why those two verbs are now awaited.
        for command in [
            ServiceControl::Run { name: name.into() },
            ServiceControl::Force(name.into()),
        ] {
            let label = format!("{command:?}");
            let (said, settled) =
                dispatch_and_hear(command, &mut services, &tx, &reporter, &events, &sender);
            assert!(said.is_empty(), "{label} announced something: {said:?}");
            assert_eq!(settled, Some(LifecycleOutcome::NoOp), "{label}");
        }

        // `start` from `Stopped`: `rearm` reports the un-pause **synchronously, before** it
        // spawns the thread. **Prompt** — and `paused(false)` is the *admission*, not the
        // outcome: `armed` only follows once `init` succeeds, on the new thread. The ack
        // rides that thread too, so the dispatch itself never resolves it: it is `Completed`
        // whenever the fixture's `init` returns, which can land at any moment.
        let (said, settled) = dispatch_and_hear(
            ServiceControl::Start {
                name: name.into(),
                recipe: None,
            },
            &mut services,
            &tx,
            &reporter,
            &events,
            &sender,
        );
        assert_eq!(said, vec![format!("paused:{name}:false")]);
        assert!(
            matches!(settled, None | Some(LifecycleOutcome::Completed)),
            "a start's ack is the new thread's to resolve, `Completed` once `init` ran: {settled:?}",
        );

        // `restart` of a live service: the drain arm announces at the token flip exactly as
        // `Stop`'s does. **Prompt** — the client hears `ServiceStopping` at once, and the
        // settle then waits, unbounded, for the post-drain re-arm.
        let (said, settled) = dispatch_and_hear(
            ServiceControl::Restart { name: name.into() },
            &mut services,
            &tx,
            &reporter,
            &events,
            &sender,
        );
        assert_eq!(said, vec![format!("stopping:{name}")]);
        assert_eq!(settled, None, "…and parks its waiter on the re-arm");

        // `restart` onto that in-flight restart: the waiters join the drain already running
        // and **nothing at all** is emitted — re-announcing the `Stopping` the arm above just
        // announced would say it twice. **Drains**, the joining-stop cell's
        // twin: the coarse state is `stopping` by now, so holding this to an accept deadline
        // would report a daemon that did not answer for a command it took.
        let (said, settled) = dispatch_and_hear(
            ServiceControl::Restart { name: name.into() },
            &mut services,
            &tx,
            &reporter,
            &events,
            &sender,
        );
        assert!(
            said.is_empty(),
            "a joining restart announces nothing: {said:?}"
        );
        assert_eq!(settled, None, "…and its ack parks alongside the first one");

        // Release the restart's parked thread so the test leaves nothing running.
        assert!(finish_stop(name, &mut services, None));

        // `restart` of a live orphan: dispatched as the stop it is, so it says exactly what a
        // live `stop` says. **Prompt**, the same row as `stop`'s.
        dispatch(
            ServiceControl::Orphan(name.into()),
            &mut services,
            &tx,
            &reporter,
            &sender,
        );
        let (said, settled) = dispatch_and_hear(
            ServiceControl::Restart { name: name.into() },
            &mut services,
            &tx,
            &reporter,
            &events,
            &sender,
        );
        assert_eq!(said, vec![format!("stopping:{name}")]);
        assert_eq!(settled, None, "…and parks its waiter on the join");
        assert!(finish_stop(name, &mut services, None));
        assert!(
            events
                .lock()
                .unwrap()
                .contains(&format!("paused:{name}:true")),
            "the orphan's restart parks it"
        );
    }

    /// Dispatches one ack-less command straight against `services` — the state-level seam the
    /// crash-park tests drive, without racing a live supervisor loop.
    fn dispatch(
        command: ServiceControl,
        services: &mut HashMap<String, Service>,
        tx: &mpsc::Sender<Event>,
        reporter: &Arc<dyn Reporter>,
        sender: &ControlSender,
    ) {
        dispatch_control(
            ControlRequest {
                command,
                ack: None,
                scope: ControlScope::One,
            },
            services,
            &Dispatch {
                tx,
                reporter,
                control: sender,
                roster: &Roster::default(),
                groups: &MockProcessGroups::new(),
                active_runs: &ActiveRuns::new(),
                due: None,
            },
        );
    }

    #[test]
    fn an_init_fault_parks_the_service_so_a_start_re_arms_it() {
        // End to end: a service whose `init` faults reports `crashed`, its crashed arm
        // announces itself, the supervisor joins it and parks the entry `Stopped`, and a
        // `Start` genuinely re-arms: the operator fixes the dependency the `init` needed and
        // starts the service again. Were nothing to join its thread, the entry would stay
        // `Running` and the `Start` guard would turn every later `[s]` into a silent no-op.
        // The name has the packaged `pkg.name` form.
        let runner = RecordingRunner::faulting_once_on("init");
        let log = runner.log();
        let svc = recording_service(
            "lunchbox.develop",
            runner,
            // The second arm's `init` succeeds, so its drive parks until the shutdown.
            vec![Tick::UntilStop],
            RecordingRunner::body("init"),
            RecordingRunner::body("cleanup"),
            confined_stack(),
        );
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let (sender, inbox) = control_channel();
        let supervisor = Supervisor::new(vec![svc])
            .with_reporter(reporter)
            .with_control(Some(inbox));

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(&sig_for_run, groups_for_run.as_ref(), &|_| {}));

        // The first arm crashed on its `init` — the alarm the operator sees, emitted the
        // instant the fault lands, while the crashed thread is still in its `cleanup`.
        let crash = "crashed:lunchbox.develop:scripted fault in init";
        wait_for(&events, crash);

        // The **park** re-announces that same crash once the thread is joined — and it is
        // emitted *after* the entry has been set `Stopped`, so a `Start` sent in response to
        // it is deterministically admitted. That ordering is the whole point: it is what a
        // client's optimistic `Starting` badge folds on, and it is why no retry loop is
        // needed here. **Without the park this wait never returns** — nothing would join
        // the crashed thread, so the entry would never leave `Running`.
        wait_for_count(&events, crash, 2);
        sender.send(ServiceControl::Start {
            name: "lunchbox.develop".into(),
            recipe: None,
        });
        wait_for(&events, "armed:lunchbox.develop");

        // The second `init` can only follow the first `cleanup`: the re-arm rode a genuine
        // join of the crashed thread, not a second thread spawned over a live one.
        assert_eq!(
            *log.lock().unwrap(),
            vec!["init".to_owned(), "cleanup".to_owned(), "init".to_owned()],
        );
        // The re-arm's own edge — and NOT `paused(true)`: the park never reports the crashed
        // service as merely paused, so the card keeps its `Crashed` alarm (and `afk status`
        // its `crashed` word) right up to the re-arm.
        assert!(count_of(&events, "paused:lunchbox.develop:false") >= 1);
        assert_eq!(
            count_of(&events, "paused:lunchbox.develop:true"),
            0,
            "the crash park must not fold the alarm to stopped; saw {:?}",
            *events.lock().unwrap()
        );

        // A crashed-then-restarted service does not wedge the drain.
        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
        assert!(!groups.killed());
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                "init".to_owned(),
                "cleanup".to_owned(),
                "init".to_owned(),
                "cleanup".to_owned()
            ],
        );
    }

    // ---- a trigger that fails its own service: the crash park's second entry point ----

    /// The condition a fatal claim verdict reports, verbatim in shape — an
    /// operator-facing sentence naming the tracker's *definite* answer, with the label's
    /// own curly quotes and a status in it, not `boom`.
    const DRIVE_FAULT: &str =
        "label “afkd/claimed” cannot be created on acme/widgets: 403 forbidden";

    /// A trigger that gives up on its own service: its first `faults` drives return
    /// [`DriveOutcome::Faulted`], and every later one parks on the clock until the stop
    /// and drains — so a re-arm *after* the crash is expressible on the one retained
    /// trigger (a spec is retained across arms, so the counter must live here).
    struct FaultingTrigger {
        reason: String,
        remaining: AtomicUsize,
    }

    impl FaultingTrigger {
        fn new(reason: &str, faults: usize) -> Self {
            Self {
                reason: reason.to_owned(),
                remaining: AtomicUsize::new(faults),
            }
        }
    }

    impl Trigger for FaultingTrigger {
        fn drive(
            &self,
            _runner: &(dyn StepsRunner + Sync),
            clock: &dyn Clock,
            stop: &StopToken,
        ) -> DriveOutcome {
            if self
                .remaining
                .try_update(SeqCst, SeqCst, |n| n.checked_sub(1))
                .is_ok()
            {
                return DriveOutcome::Faulted(self.reason.clone());
            }
            // Armed and healthy: park until the graceful drain, like any other trigger.
            clock.wait(Duration::from_secs(3600), stop);
            DriveOutcome::Drained
        }
    }

    /// A runner that records **every step** of every lifecycle body it is handed (plus
    /// each run), so "`cleanup` ran in full" is read off the log rather than inferred
    /// from its first step — which is all [`RecordingRunner`]'s one-tag-per-body log can
    /// say. A step that ran under an already-flipped `stop` is recorded `<step>
    /// (stopped)`: the fault path must not flip the token (only the graceful drain does),
    /// or a `sleep` in `cleanup` would wake early on a path that is not a shutdown.
    struct StepLogRunner {
        seen: Arc<Mutex<Vec<String>>>,
    }

    impl StepLogRunner {
        fn new() -> Self {
            Self {
                seen: Arc::new(Mutex::new(Vec::new())),
            }
        }

        /// A handle to the ordered step log, shared with the runner the supervisor
        /// consumed.
        fn log(&self) -> Arc<Mutex<Vec<String>>> {
            Arc::clone(&self.seen)
        }

        /// A body whose steps are tagged `tags`, in order — the multi-step sibling of
        /// [`RecordingRunner::body`].
        fn body(tags: &[&str]) -> Body {
            code_body(tags.iter().map(|tag| shell_stmt(tag)).collect())
        }

        /// The recorded steps with the `(stopped)` annotations dropped — for a run whose
        /// interrupt lands at an unscripted moment, where whether a given step observed the
        /// flip is a race rather than a property. The park test reads the raw log instead.
        fn plain(log: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
            log.lock()
                .unwrap()
                .iter()
                .map(|step| step.replace(" (stopped)", ""))
                .collect()
        }

        fn record(&self, base: &RunContext, tag: &str) {
            let stopped = if base.stop.is_stopped() {
                " (stopped)"
            } else {
                ""
            };
            self.seen.lock().unwrap().push(format!("{tag}{stopped}"));
        }
    }

    impl StepsRunner for StepLogRunner {
        fn run_once(&self, base: &RunContext) -> Signal {
            self.record(base, "run");
            Signal::Proceed
        }

        fn run_body(&self, base: &RunContext, body: &Body) -> Signal {
            for cmd in shell_lines(body) {
                self.record(base, cmd);
            }
            Signal::Proceed
        }
    }

    /// A service whose trigger fails itself `faults` times, with a **two-step** `cleanup`
    /// so "cleanup ran in full" is a reading of the log. Its clock has no script, so a
    /// non-faulting drive parks on the exhausted-script `UntilStop` until the drain.
    fn drive_faulting_service(
        name: &str,
        runner: StepLogRunner,
        faults: usize,
        sink: Arc<dyn LogSink>,
    ) -> SupervisedService {
        SupervisedService {
            name: name.to_owned(),
            configuration: None,
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(FaultingTrigger::new(DRIVE_FAULT, faults)),
            runner: Arc::new(runner),
            clock: Arc::new(FakeClock::new(Vec::new())),
            init: StepLogRunner::body(&["init"]),
            cleanup: StepLogRunner::body(&["cleanup", "cleanup-2"]),
            on_fail: Body::default(),
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink,
            trace: TraceHandle::noop(),
            queue: None,
        }
    }

    #[test]
    fn a_drive_fault_parks_the_service_so_a_start_re_arms_it() {
        // The drive side, end to end: the faulted arm announces itself, the supervisor joins
        // it and parks the entry `Stopped`, and a `Start` genuinely re-arms: the operator
        // fixes the tracker permission and starts the service again. Were nothing to join a
        // trigger that returns, the entry would stay `Running` over a dead handle and refuse
        // every later `Start`.
        let runner = StepLogRunner::new();
        let log = runner.log();
        let sink = RecordingSink::shared();
        // Only the FIRST drive faults; the second arm parks until the shutdown.
        let svc = drive_faulting_service("svc", runner, 1, Arc::clone(&sink) as Arc<dyn LogSink>);
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let (sender, inbox) = control_channel();
        let supervisor = Supervisor::new(vec![svc])
            .with_reporter(reporter)
            .with_control(Some(inbox));

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(&sig_for_run, groups_for_run.as_ref(), &|_| {}));

        // The alarm the operator sees, emitted the instant the drive gives up — while the
        // crashed thread is still in its `cleanup`.
        let crash = format!("crashed:svc:{DRIVE_FAULT}");
        wait_for(&events, &crash);
        // The one asymmetry with an init fault (`init_fault_emits_service_crashed_and_never_armed`)
        // is deliberate: this service genuinely *armed* before it failed.
        let seen = events.lock().unwrap().clone();
        let armed = seen.iter().position(|e| e == "armed:svc");
        assert!(
            armed.is_some() && armed < seen.iter().position(|e| *e == crash),
            "the service armed before it failed, got {seen:?}"
        );
        // The **park** re-announces that same crash once the thread is joined, and only
        // after the entry is `Stopped` — so the `Start` sent in response is deterministically
        // admitted. A trigger fault that skipped the notice would hang this wait forever.
        wait_for_count(&events, &crash, 2);
        sender.send(ServiceControl::Start {
            name: "svc".into(),
            recipe: None,
        });
        // The **second** arm's `armed` — the first one emitted it too, before it failed.
        wait_for_count(&events, "armed:svc", 2);

        // The second `init` can only follow the first `cleanup`'s **last** step: the re-arm
        // rode a genuine join of the faulted thread, and that thread's `cleanup` ran in full
        // with its token untouched (no `(stopped)`) before the notice landed.
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                "init".to_owned(),
                "cleanup".to_owned(),
                "cleanup-2".to_owned(),
                "init".to_owned()
            ],
        );
        // The crash alarm is never folded to a merely-paused service, so the card keeps its
        // `Crashed` badge right up to the re-arm.
        assert!(count_of(&events, "paused:svc:false") >= 1);
        assert_eq!(
            count_of(&events, "paused:svc:true"),
            0,
            "the crash park must not fold the alarm to stopped; saw {:?}",
            *events.lock().unwrap()
        );

        // A crashed-then-restarted service does not wedge the drain, and the second arm's
        // `cleanup` runs on the graceful path — under the flipped token this time (§6).
        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
        assert!(!groups.killed());
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                "init".to_owned(),
                "cleanup".to_owned(),
                "cleanup-2".to_owned(),
                "init".to_owned(),
                "cleanup (stopped)".to_owned(),
                "cleanup-2 (stopped)".to_owned()
            ],
        );
        // One fault, one line, the `[name] …\n` shape every supervisor fault diagnostic
        // writes with the vendor's sentence carried through untouched: the healthy second
        // arm says nothing.
        assert_eq!(
            sink.texts(),
            vec![format!(
                "[svc] trigger failed, stopping this service: {DRIVE_FAULT}\n"
            )],
        );
    }

    /// A fault in the shape a failing `init` step reports — a step-qualified reason with a
    /// command and an exit status in it, not `boom`.
    const INIT_FAULT: &str = "init step 2 (docker start lunchbox-mongodb) failed: exit status 1";

    #[test]
    fn a_crash_notice_joins_the_matching_thread_and_parks_it_stopped() {
        // At the state level: the notice hands the crashed arm's handle to a joiner
        // (`Running → Crashing`) and the terminal `Event::Stopped` parks the entry
        // `Stopped`, re-announcing the crash rather than reporting a paused service. And
        // the identity guard: the crash notice is asynchronous (it is posted after the
        // crashed arm's `cleanup`, which can run for seconds), so a *stale* one can arrive
        // after an operator `[r]` already re-armed the service. Parking that fresh thread
        // would wedge a healthy service, so a notice naming a different thread is dropped.
        let recorder = Arc::new(RecordingReporter::new());
        let events = recorder.events();
        let reporter: Arc<dyn Reporter> = recorder;
        let (sender, _inbox) = control_channel();
        let (tx, rx) = mpsc::channel();

        let spec = build_retained(
            self_terminating_service("lunchbox.develop"),
            &reporter,
            &sender,
            &Roster::default(),
        );
        let (handle, stop) = spec.arm(None);
        let armed = handle.thread().id();
        let mut services = HashMap::new();
        services.insert(
            "lunchbox.develop".to_owned(),
            Service {
                forget_due_on_settle: false,
                orphan: false,
                spec,
                staged: None,
                state: ServiceState::Running { stop, handle },
            },
        );
        // The arm's own `service_armed` is this test's only pre-existing event; wait it out
        // so what the dispatches below emit can be read exactly.
        wait_for(&events, "armed:lunchbox.develop");

        // A stale notice — this is the *test's* thread, not the armed one — parks nothing.
        dispatch(
            ServiceControl::Crashed {
                name: "lunchbox.develop".into(),
                reason: INIT_FAULT.into(),
                thread: thread::current().id(),
            },
            &mut services,
            &tx,
            &reporter,
            &sender,
        );
        assert!(
            matches!(
                services["lunchbox.develop"].state,
                ServiceState::Running { .. }
            ),
            "a notice naming another thread must not park the live arm",
        );

        // The matching notice: the join is off-loaded and the entry goes `Crashing`.
        dispatch(
            ServiceControl::Crashed {
                name: "lunchbox.develop".into(),
                reason: INIT_FAULT.into(),
                thread: armed,
            },
            &mut services,
            &tx,
            &reporter,
            &sender,
        );
        assert!(matches!(
            services["lunchbox.develop"].state,
            ServiceState::Crashing { .. }
        ));

        // The joiner reports the thread joined; the settle parks it `Stopped` — so a
        // `Start` is now admitted — and re-announces the crash, never a paused service, so
        // the card keeps its `Crashed` alarm (and `afk status` its `crashed` word).
        let Ok(Event::Stopped(name)) = rx.recv() else {
            panic!("the crash park must off-load a joiner that reports the join");
        };
        assert_eq!(name, "lunchbox.develop");
        assert!(finish_stop(&name, &mut services, None));
        assert!(matches!(services[&name].state, ServiceState::Stopped));
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "armed:lunchbox.develop".to_owned(),
                format!("crashed:lunchbox.develop:{INIT_FAULT}"),
            ],
            "the park re-announces the crash and nothing else",
        );
    }

    #[test]
    fn a_start_racing_the_crash_window_is_answered_by_the_park() {
        // The ordering that actually strands a card. The crash is announced the
        // instant `init` faults, but the notice only lands after the crashed arm's
        // `cleanup` — a `docker stop`-shaped cleanup runs for seconds. An operator who sees
        // the `Crashed` alarm and presses `[s]` in that window sends a `Start` that meets a
        // still-`Running` entry: refused, silently. The front-end has already applied its
        // optimistic `Starting` badge, and on `Starting` every one of `[s]`/`[x]`/`[r]` is
        // gated off — so with a silent park that card is unrecoverable short of
        // reattaching. The park's re-announcement is the edge that folds it back to the
        // startable `Crashed`.
        let recorder = Arc::new(RecordingReporter::new());
        let events = recorder.events();
        let reporter: Arc<dyn Reporter> = recorder;
        let (sender, _inbox) = control_channel();
        let (tx, rx) = mpsc::channel();

        let spec = build_retained(
            self_terminating_service("lunchbox.develop"),
            &reporter,
            &sender,
            &Roster::default(),
        );
        let (handle, stop) = spec.arm(None);
        let armed = handle.thread().id();
        let mut services = HashMap::new();
        services.insert(
            "lunchbox.develop".to_owned(),
            Service {
                forget_due_on_settle: false,
                orphan: false,
                spec,
                staged: None,
                state: ServiceState::Running { stop, handle },
            },
        );

        // The arm's own `service_armed` is this test's only pre-existing event.
        wait_for(&events, "armed:lunchbox.develop");

        // `[s]` inside the crash window: the notice has not been dispatched yet, so this
        // meets `Running` and is refused without a word — the card is now stranded in its
        // optimistic `Starting`, waiting for an edge that must come from the park.
        dispatch(
            ServiceControl::Start {
                name: "lunchbox.develop".into(),
                recipe: None,
            },
            &mut services,
            &tx,
            &reporter,
            &sender,
        );
        assert_eq!(
            *events.lock().unwrap(),
            vec!["armed:lunchbox.develop".to_owned()],
            "a Start refused mid-crash emits nothing",
        );

        // `cleanup` finished: the notice lands, the thread is joined, and the settle speaks.
        dispatch(
            ServiceControl::Crashed {
                name: "lunchbox.develop".into(),
                reason: INIT_FAULT.into(),
                thread: armed,
            },
            &mut services,
            &tx,
            &reporter,
            &sender,
        );
        let Ok(Event::Stopped(name)) = rx.recv() else {
            panic!("the crash park must off-load a joiner that reports the join");
        };
        assert!(finish_stop(&name, &mut services, None));

        // The edge that takes the stranded card out of `Starting` — and lands it on the
        // one terminal badge `can_start()` admits, so the operator's next `[s]` works
        // against an entry that is genuinely `Stopped`.
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "armed:lunchbox.develop".to_owned(),
                format!("crashed:lunchbox.develop:{INIT_FAULT}"),
            ],
        );
        assert!(matches!(services[&name].state, ServiceState::Stopped));
    }

    #[test]
    fn a_crash_notice_never_resurrects_an_abandoned_service() {
        // The crash park must not widen the poison gate. A force-abandoned service's
        // leaked thread could still post a crash notice; it must leave `Abandoned` exactly
        // as it found it, so the subsequent `Start` is refused just as it was before.
        let recorder = Arc::new(RecordingReporter::new());
        let events = recorder.events();
        let reporter: Arc<dyn Reporter> = recorder;
        let (sender, _inbox) = control_channel();
        let (tx, _rx) = mpsc::channel();

        let spec = build_retained(
            self_terminating_service("svc"),
            &reporter,
            &sender,
            &Roster::default(),
        );
        let mut services = HashMap::new();
        services.insert(
            "svc".to_owned(),
            Service {
                forget_due_on_settle: false,
                orphan: false,
                spec,
                staged: None,
                state: ServiceState::Abandoned,
            },
        );

        dispatch(
            ServiceControl::Crashed {
                name: "svc".into(),
                reason: INIT_FAULT.into(),
                thread: thread::current().id(),
            },
            &mut services,
            &tx,
            &reporter,
            &sender,
        );
        assert!(matches!(services["svc"].state, ServiceState::Abandoned));

        dispatch(
            ServiceControl::Start {
                name: "svc".into(),
                recipe: None,
            },
            &mut services,
            &tx,
            &reporter,
            &sender,
        );
        assert!(
            matches!(services["svc"].state, ServiceState::Abandoned),
            "the poison gate still refuses a re-Start",
        );
        assert!(
            events.lock().unwrap().is_empty(),
            "a poisoned service neither re-arms nor reports; saw {:?}",
            *events.lock().unwrap()
        );
    }

    #[test]
    fn a_reclaimed_abandoned_service_parks_stopped_and_re_arms() {
        // At the state level: the abandoned thread's late join is a **reclaim**, not a
        // swallow. `finish_stop` keeps the `Stopped` its `mem::replace` wrote, emits the
        // terminal `service_paused(true)` every poison carrier clears on, and returns
        // `false` (the drain never counted an abandoned service). The `Start` that was
        // refused while the entry was `Abandoned` then re-arms it — no daemon restart.
        let recorder = Arc::new(RecordingReporter::new());
        let events = recorder.events();
        let reporter: Arc<dyn Reporter> = recorder;
        let (sender, _inbox) = control_channel();
        let (tx, _rx) = mpsc::channel();

        let spec = build_retained(
            self_terminating_service("svc"),
            &reporter,
            &sender,
            &Roster::default(),
        );
        let mut services = HashMap::new();
        services.insert(
            "svc".to_owned(),
            Service {
                forget_due_on_settle: false,
                orphan: false,
                spec,
                staged: None,
                state: ServiceState::Abandoned,
            },
        );

        assert!(
            !finish_stop("svc", &mut services, None),
            "the reclaim is uncounted: a `true` would decrement a drain that never counted it",
        );
        assert!(
            matches!(services["svc"].state, ServiceState::Stopped),
            "the join retires the hazard, so the entry parks Stopped",
        );
        assert_eq!(
            *events.lock().unwrap(),
            vec!["paused:svc:true".to_owned()],
            "the reclaim announces itself as the ordinary terminal-stop edge, and nothing else",
        );

        dispatch(
            ServiceControl::Start {
                name: "svc".into(),
                recipe: None,
            },
            &mut services,
            &tx,
            &reporter,
            &sender,
        );
        assert!(
            matches!(services["svc"].state, ServiceState::Running { .. }),
            "a reclaimed service is plainly Stopped, so `[s]` re-arms it",
        );
        wait_for(&events, "armed:svc");
        // The first three, not the whole list: the re-armed thread may report on past
        // `armed` (this fixture's `ManualTrigger` does not, but the order is what is pinned).
        assert_eq!(
            events.lock().unwrap()[..3],
            [
                "paused:svc:true".to_owned(),
                "paused:svc:false".to_owned(),
                "armed:svc".to_owned(),
            ],
            "the re-arm is an ordinary one: un-pause then armed",
        );
    }

    #[test]
    fn a_late_abandoned_join_does_not_short_circuit_a_graceful_drain() {
        // The reclaim's `false` return is load-bearing. A drain counting one real
        // `Stopping` service meets the *abandoned* service's late join first; if that
        // reclaim decremented `draining`, the drain would return with `slow` still
        // `Stopping` and its own `Event::Stopped` never consumed. Both events are
        // pre-queued (ghost first) so the ordering is deterministic and no thread is needed.
        let recorder = Arc::new(RecordingReporter::new());
        let events = recorder.events();
        let reporter: Arc<dyn Reporter> = recorder;
        let (sender, _inbox) = control_channel();
        let (tx, rx) = mpsc::channel();

        let mut services = HashMap::new();
        services.insert(
            "slow".to_owned(),
            Service {
                forget_due_on_settle: false,
                orphan: false,
                spec: build_retained(
                    self_terminating_service("slow"),
                    &reporter,
                    &sender,
                    &Roster::default(),
                ),
                staged: None,
                state: ServiceState::Stopping {
                    acks: Vec::new(),
                    stop: StopToken::new(),
                },
            },
        );
        services.insert(
            "ghost".to_owned(),
            Service {
                forget_due_on_settle: false,
                orphan: false,
                spec: build_retained(
                    self_terminating_service("ghost"),
                    &reporter,
                    &sender,
                    &Roster::default(),
                ),
                staged: None,
                state: ServiceState::Abandoned,
            },
        );
        tx.send(Event::Stopped("ghost".into())).unwrap();
        tx.send(Event::Stopped("slow".into())).unwrap();

        let groups = MockProcessGroups::new();
        assert_eq!(
            drain_table(&rx, &tx, &mut services, &groups, None),
            Shutdown::Graceful
        );

        assert!(
            matches!(services["slow"].state, ServiceState::Stopped),
            "the drain waited for the one service it counted, then settled it",
        );
        assert!(
            matches!(services["ghost"].state, ServiceState::Stopped),
            "the mid-drain join still reclaims the abandoned entry",
        );
        let seen = events.lock().unwrap().clone();
        assert!(
            seen.contains(&"paused:ghost:true".to_owned())
                && seen.contains(&"paused:slow:true".to_owned()),
            "both settles announce themselves; saw {seen:?}",
        );
        assert!(
            rx.try_recv().is_err(),
            "an early return would have left `slow`'s Stopped unconsumed on the channel",
        );
        assert!(!groups.killed());
    }

    #[test]
    fn force_abandons_a_wedged_stopping_service_and_reclaims_it_on_the_join() {
        // The manual-abandon proof, through a **real** joiner: a service
        // wedged in `Stopping` (its stop join blocked on a run that never drains) is
        // force-settled into a poisoned `Abandoned` state *now* — its parked `wait true`
        // ack resolves `Undelivered` (the stop can no longer be honestly answered), a
        // `service_abandoned` fires, and a `Start` issued while the thread is genuinely
        // still wedged is a no-op (re-arm refused).
        //
        // The other half: release the wedge **without** shutting down. The leaked thread
        // finally exits, its surviving joiner posts the late `Event::Stopped`, and
        // `finish_stop` reclaims the entry — `paused:svc:true` — so the *same* `Start` that
        // was refused a moment ago now re-arms it. Only then does the daemon drain, still
        // gracefully, with nothing left in `Stopping`.
        let runner = GatedRunner::new();
        let entered = runner.entered_signal();
        let gate = runner.gate();
        let loop_stop = runner.loop_stop();
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let (sender, inbox) = control_channel();
        // A `probe` service gives `barrier` a FIFO witness that the `Force`/`Start` were
        // dispatched before we assert about them.
        // Pre-seed the shared registry with the wedged service's in-flight run token, as the
        // run path would have on the stuck run: Force must resolve it and cut the group.
        let active_runs = ActiveRuns::new();
        active_runs.register("svc", "tok-svc");
        let supervisor = Supervisor::new(vec![gated_service("svc", runner), probe_service()])
            .with_reporter(reporter)
            .with_control(Some(inbox))
            .with_active_runs(Arc::clone(&active_runs));

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(&sig_for_run, groups_for_run.as_ref(), &|_| {}));

        // A run is in flight and stuck on the gate; it has published this loop's stop token.
        wait_flag(&entered, "entered");
        let stop = loop_stop
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .expect("the in-flight run publishes its loop stop before signalling entered");

        // Stop the service **with a `wait true` ack** parked on the stop — the run ignores
        // the token flip, so the off-loaded joiner blocks and the service pins `Stopping`.
        let waiter_stop = StopToken::new();
        let (ack, waiter) = AckWaiter::pair(&waiter_stop);
        sender.send_request(ControlRequest {
            command: ServiceControl::Stop("svc".into()),
            ack: Some(ack),
            scope: ControlScope::One,
        });
        assert!(
            await_stop_flip(&stop),
            "the control-Stop must flip the token (the service is now Stopping) before we force it",
        );
        // A plain stop only winds the run down — it would run to its end if it returned.
        assert!(
            stop.is_stopped() && !stop.is_cancelled(),
            "a control Stop winds the token down and never cancels it: {stop:?}",
        );
        // A thread blocks on the parked ack, unbounded (the wedge never joins on its own).
        let ack_thread = thread::spawn(move || {
            waiter.wait(&FakeClock::new(vec![Tick::UntilStop]), &waiter_stop, None)
        });

        // Force the wedged service, then attempt a re-arm — both must be dispatched before
        // the `barrier` witness settles.
        sender.send(ServiceControl::Force("svc".into()));
        sender.send(ServiceControl::Start {
            name: "svc".into(),
            recipe: None,
        });
        barrier(&sender, &events);

        // The abandon ran with the poison reason; the parked ack resolved `Undelivered`.
        wait_for(&events, &format!("abandoned:svc:{FORCE_ABANDON_REASON}"));
        // The abandon is the one hard cut: it cancels the token the stop wound down, so the
        // leaked run faults at its next statement instead of carrying on.
        assert!(
            stop.is_cancelled(),
            "a Force cancels the wound-down token: {stop:?}",
        );
        assert_eq!(
            ack_thread.join().unwrap(),
            LifecycleOutcome::Undelivered,
            "the parked stop ack loses its join target and resolves Undelivered",
        );
        // The `Start` was a no-op: the service did not re-arm (only the one boot `armed`).
        assert_eq!(
            count_of(&events, "armed:svc"),
            1,
            "a Start on an Abandoned service must not re-arm; saw {:?}",
            *events.lock().unwrap()
        );

        // Release the gate ONLY — no shutdown. The wedged run completes, the drive loop
        // sees the token it was already asked to stop on, the thread exits, and the joiner
        // that survived the `Force` posts its late `Event::Stopped`. `finish_stop` reclaims
        // the entry: the poison lifts and the service parks `Stopped`.
        set_flag(&gate);
        wait_for(&events, "paused:svc:true");

        // The reclaim is the whole point: the `Start` that was refused above now re-arms
        // the service, with the daemon still up.
        sender.send(ServiceControl::Start {
            name: "svc".into(),
            recipe: None,
        });
        wait_for_count(&events, "armed:svc", 2);

        // The re-armed instance parks on its stop token (its `FakeClock` script is spent, so
        // it replies `Tick::UntilStop`) and the gate flag is still set, so it drains normally.
        signals.release();
        let outcome = run.join().unwrap();
        assert_eq!(
            outcome,
            Shutdown::Graceful,
            "the daemon stays up and drains gracefully — nothing is left in Stopping",
        );
        assert!(!groups.killed());
        // The core fix: Force resolved the wedged service's in-flight run token via the
        // shared registry and cut its child group through the same `ProcessGroups` seam
        // `kill_all` reaps — so the live agent dies instead of running on. (`killed()`
        // tracks only the whole-daemon `kill_all`, which never ran; the per-token cut
        // is recorded in `killed_groups`.)
        assert_eq!(
            groups.killed_groups(),
            vec!["tok-svc".to_owned()],
            "Force must SIGKILL the wedged service's in-flight run group; saw {:?}",
            groups.killed_groups(),
        );
        assert!(
            count_of(&events, "paused:svc:true") >= 1,
            "the late join reclaims the abandoned service: it parks Stopped and un-poisons",
        );
    }

    #[test]
    fn a_drain_during_a_restart_parks_instead_of_rearming() {
        // The subtle correctness point: a Ctrl-C racing an in-flight restart must NOT
        // spawn a brand-new service thread mid-shutdown (the drain has already stopped
        // counting). `drain_or_force`'s prelude downgrades `Restarting → Stopping`, so the
        // settle parks. Sequenced with zero sleeps: the published loop-stop flips inside
        // the `Restart` dispatch, and `notify` fires after Phase 1 has exited — and since
        // EVERY state transition happens on the supervisor thread, once Phase 1 is out the
        // drain prelude is guaranteed to observe `Restarting`. The downgrade cancels the
        // pending re-arm, so the restart's waiter hears `Superseded`, not `Completed`,
        // which would claim a re-arm that never was.
        let stop = StopToken::new();
        let runner = GatedRunner::new();
        let entered = runner.entered_signal();
        let gate = runner.gate();
        let published = runner.loop_stop();
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let (sender, inbox) = control_channel();
        let supervisor = Supervisor::new(vec![gated_service("svc", runner)])
            .with_reporter(reporter)
            .with_control(Some(inbox));

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        // `notify` runs between Phase 1 and the drain prelude: its flag is the "the drain
        // has begun" signal.
        let draining = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let notified = Arc::clone(&draining);
        let run = thread::spawn(move || {
            supervisor.run(&sig_for_run, groups_for_run.as_ref(), &|_| {
                set_flag(&notified);
            })
        });

        // A run is in flight; restart it, and wait for the dispatch to flip this loop's
        // stop — the deterministic "the service is now `Restarting`" witness.
        wait_flag(&entered, "entered");
        let loop_stop = published.lock().unwrap().clone().unwrap();
        let restart = pending(
            &sender,
            ServiceControl::Restart { name: "svc".into() },
            &stop,
        );
        assert!(
            await_stop_flip(&loop_stop),
            "the Restart dispatch flips the stop"
        );

        // Interrupt: Phase 1 exits, the prelude downgrades `Restarting → Stopping`.
        signals.release();
        wait_flag(&draining, "draining");
        assert_eq!(settle(restart, &stop), LifecycleOutcome::Superseded);

        // Only now release the run, so the joiner's Event::Stopped meets the downgrade.
        set_flag(&gate);
        let outcome = run.join().unwrap();
        assert_eq!(outcome, Shutdown::Graceful);
        assert!(!groups.killed(), "a graceful drain must not kill");
        assert_eq!(
            count_of(&events, "armed:svc"),
            1,
            "a drain must never re-arm an in-flight restart; saw {:?}",
            *events.lock().unwrap()
        );
        assert_eq!(count_of(&events, "paused:svc:true"), 1, "it parked, once");
        assert_eq!(count_of(&events, "paused:svc:false"), 0);
    }

    // ---- ADR-0052 §5/§6: the seeded write-side handle + `self` identity -------

    /// One body a [`CapturingRunner`] ran: its tag, plus the identity and control
    /// attachment the supervisor stamped onto that body's context.
    type Stamped = (String, Option<String>, bool);

    /// A [`StepsRunner`] double recording what [`ReportingRunner`] stamped, per body.
    /// Deliberately private to this module rather than added to
    /// [`crate::testutil::RecordingRunner`]: that double's tag log is asserted by
    /// exact-match vectors across the whole suite, and a shared new field would perturb
    /// them.
    struct CapturingRunner {
        seen: Arc<Mutex<Vec<Stamped>>>,
    }

    impl CapturingRunner {
        fn new() -> Self {
            Self {
                seen: Arc::new(Mutex::new(Vec::new())),
            }
        }

        /// A handle to the ordered log, shared with the runner the supervisor consumed.
        fn seen(&self) -> Arc<Mutex<Vec<Stamped>>> {
            Arc::clone(&self.seen)
        }

        fn record(&self, tag: &str, base: &RunContext) {
            self.seen
                .lock()
                .unwrap()
                .push((tag.to_owned(), base.service.clone(), attached(base)));
        }
    }

    impl StepsRunner for CapturingRunner {
        fn run_once(&self, base: &RunContext) -> Signal {
            // The `on_trigger` context — built by the TRIGGER, not by `lifecycle_base`.
            self.record("run", base);
            Signal::Proceed
        }

        fn run_body(&self, base: &RunContext, body: &Body) -> Signal {
            if let Some(cmd) = shell_line(body) {
                self.record(cmd, base);
            }
            Signal::Proceed
        }
    }

    /// A service whose every body records the seams stamped onto its context.
    fn capturing_service(name: &str, runner: Arc<CapturingRunner>) -> SupervisedService {
        SupervisedService {
            name: name.to_owned(),
            configuration: None,
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            runner,
            // One run, then park until this service's stop.
            clock: Arc::new(FakeClock::new(vec![Tick::Elapsed, Tick::UntilStop])),
            init: RecordingRunner::body("init"),
            cleanup: RecordingRunner::body("cleanup"),
            on_fail: Body::default(),
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: stdio_sink(),
            trace: TraceHandle::noop(),
            queue: None,
        }
    }

    /// Whether `base`'s control handle reaches the supervisor, observed the way production
    /// does: a detached handle has no supervisor to resolve a request, so it hands back no
    /// waiter. The probe is a `Run` at a name no fixture registers, whose dispatch arm is
    /// an unknown-service `NoOp` — it touches no lifecycle state and emits no event, so it
    /// cannot perturb the event assertions these tests turn on.
    fn attached(base: &RunContext) -> bool {
        base.control
            .send_family_awaiting(
                ServiceControl::Run {
                    name: "__attachment_probe__".into(),
                },
                &base.stop,
            )
            .is_some()
    }

    /// Asserts every recorded body saw an attached control handle and knew its own name.
    fn assert_seeded(seen: &[Stamped], service: &str) {
        for (tag, identity, attached) in seen {
            assert_eq!(
                identity.as_deref(),
                Some(service),
                "`{tag}` must resolve `self` to {service:?}",
            );
            assert!(attached, "`{tag}` must carry an attached control handle");
        }
    }

    #[test]
    fn the_supervisor_seeds_a_control_handle_and_identity_into_every_body() {
        // ADR-0052 §5/§6: the supervisor's channel reaches every body it brackets a service
        // with. `run` is the load-bearing row: `on_trigger` runs on a context the *trigger*
        // owns, so seeding the retained spec's `lifecycle_base` (which feeds only
        // `init`/`cleanup`) would leave the ADR's primary use case, a `self` step inside
        // `on_trigger`, holding a detached handle. `build_retained`, not `arm_all`, is the
        // seam: a service that never existed at boot, arriving as an ADR-0028 reload
        // `Insert` recipe, gets the same handle and identity as a boot-armed one. (The
        // headless channel, with no front-end attached, is
        // `a_service_can_stop_itself_through_the_seeded_handle_headless`.)
        let booted = Arc::new(CapturingRunner::new());
        let booted_seen = booted.seen();
        let added = Arc::new(CapturingRunner::new());
        let added_seen = added.seen();
        let recipe = capturing_service("added", added);
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let (sender, inbox) = control_channel();
        let supervisor = Supervisor::new(vec![capturing_service("svc", booted)])
            .with_reporter(reporter)
            .with_control(Some(inbox));

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(&sig_for_run, groups_for_run.as_ref(), &|_| {}));

        // Reload "added": park the recipe, then arm it.
        sender.send(ServiceControl::Insert(Box::new(recipe)));
        sender.send(ServiceControl::Start {
            name: "added".into(),
            recipe: None,
        });
        wait_for_count(&events, "run_ok:svc", 1);
        wait_for_count(&events, "run_ok:added", 1);
        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
        assert!(!groups.killed());

        for (name, seen) in [("svc", booted_seen), ("added", added_seen)] {
            let seen = seen.lock().unwrap().clone();
            assert_eq!(
                seen.iter()
                    .map(|(tag, ..)| tag.as_str())
                    .collect::<Vec<_>>(),
                ["init", "run", "cleanup"],
                "{name}: the lifecycle bracket ran init → on_trigger → cleanup",
            );
            assert_seeded(&seen, name);
        }
    }

    #[test]
    fn a_service_can_stop_itself_through_the_seeded_handle_headless() {
        // The write-side seam closed end-to-end with NO front-end: a body sends
        // `Stop(self)` on `ctx.control`, the supervisor's internal forwarder delivers it to
        // the same `dispatch_control` a dashboard would reach, and the service parks. This
        // is what ADR-0052 §5 means by "a lifecycle step works identically under `run` and
        // `run -i`". A test double writes the handle, as `afkd.stop(self)` does when a
        // slot's code ends.
        struct SelfStoppingRunner;
        impl StepsRunner for SelfStoppingRunner {
            fn run_once(&self, _base: &RunContext) -> Signal {
                Signal::Proceed
            }

            fn run_body(&self, base: &RunContext, body: &Body) -> Signal {
                if let (Some(cmd), Some(name)) = (shell_line(body), base.service.as_ref()) {
                    if cmd == "init" {
                        // The deferred enqueue an `afkd_stop self` step will make: name
                        // ourselves from the context, hand the command over, return.
                        base.control.send(ServiceControl::Stop(name.clone()));
                    }
                }
                Signal::Proceed
            }
        }

        let svc = SupervisedService {
            name: "svc".to_owned(),
            configuration: None,
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            runner: Arc::new(SelfStoppingRunner),
            // Park in the drive until the self-sent Stop flips this loop's token.
            clock: Arc::new(FakeClock::new(vec![Tick::UntilStop])),
            init: RecordingRunner::body("init"),
            cleanup: Body::default(),
            on_fail: Body::default(),
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: stdio_sink(),
            trace: TraceHandle::noop(),
            queue: None,
        };
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        // No `with_control`: the headless `run` path, exactly as the binary builds it.
        let supervisor = Supervisor::new(vec![svc]).with_reporter(reporter);

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(&sig_for_run, groups_for_run.as_ref(), &|_| {}));

        // The service stopped ITSELF: nothing else ever sent a control on this run.
        wait_for(&events, "paused:svc:true");

        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
        assert!(!groups.killed());
    }

    // ---- ADR-0052 §5a: the completion (ack) seam ----------------------------
    //
    // These drive the **real** select loop: a `ControlRequest` carrying an `AckSender`
    // rides the front-end channel, and the test thread blocks on the paired `AckWaiter`
    // exactly as a `wait true` step's service thread would. The resolution table is thus
    // read off the supervisor, not off a re-implementation of it.

    /// A [`Clock`] that really waits on the token. It gives an ack test a **failure
    /// bound**, not a semantic: a resolve flips the ack's wake child and returns at once,
    /// so the deadline is never reached on a passing run. A bug that leaves an ack
    /// unresolved fails the assertion after [`ACK_DEADLINE`] rather than hanging the suite.
    struct BoundedClock;

    impl Clock for BoundedClock {
        fn now(&self) -> std::time::Instant {
            std::time::Instant::now()
        }

        fn wait(&self, dur: Duration, stop: &StopToken) -> WaitOutcome {
            stop.wait_timeout(dur)
        }
    }

    const ACK_DEADLINE: Duration = Duration::from_secs(5);

    /// Enqueues an awaited `command` and hands back its waiter **without** blocking — for
    /// the tests that must land a second control while the first is still in flight.
    fn pending(sender: &ControlSender, command: ServiceControl, stop: &StopToken) -> AckWaiter {
        pending_scoped(sender, command, stop, ControlScope::One)
    }

    /// [`pending`] with the scope spelled out — the family tests' entry, and the only place
    /// a test mints a [`ControlScope::Family`] request onto the real select loop.
    fn pending_scoped(
        sender: &ControlSender,
        command: ServiceControl,
        stop: &StopToken,
        scope: ControlScope,
    ) -> AckWaiter {
        let (ack, waiter) = AckWaiter::pair(stop);
        sender.send_request(ControlRequest {
            command,
            ack: Some(ack),
            scope,
        });
        waiter
    }

    /// Blocks on a pending waiter, bounded so a lost ack fails rather than hangs.
    fn settle(waiter: AckWaiter, stop: &StopToken) -> LifecycleOutcome {
        waiter.wait(&BoundedClock, stop, Some(ACK_DEADLINE))
    }

    /// Sends `command` with a completion handle attached and blocks on the answer — what
    /// `ControlHandle::send_family_awaiting` + `AckWaiter::wait` do inside a `wait true`
    /// step.
    fn awaited(
        sender: &ControlSender,
        command: ServiceControl,
        stop: &StopToken,
    ) -> LifecycleOutcome {
        settle(pending(sender, command, stop), stop)
    }

    /// Blocks until every control sent before this call has been **dispatched**: enqueues one
    /// more control the dispatch resolves on sight — a `Run` at a name no service carries,
    /// whose `_ => NoOp` leg touches no state and emits nothing — and waits for its ack. The
    /// ack is resolved *inside* `dispatch_control` and the channel is FIFO onto the one
    /// select loop, so a resolved ack proves the whole queue ahead of it has already run
    /// through the dispatch. Bounded by [`ACK_DEADLINE`], so a lost barrier fails rather
    /// than hangs.
    ///
    /// The ack-seam sibling of [`barrier`], which proves the same FIFO fact by stopping an
    /// idle `probe` service and waiting for its settle in the reporter log. This one is for
    /// the single-service fixtures: it needs no extra service in the table (no extra
    /// thread, no extra drain), it emits nothing into the very event log those tests count,
    /// and it rides the dispatch itself rather than a settle that happens after it.
    ///
    /// The token is minted fresh, not borrowed from the caller: [`AckWaiter::pair`] makes
    /// the wake a **child** of the token it is given, and a child of an already-flipped
    /// parent is born flipped — `wait` would return `Interrupted` at once and barrier
    /// nothing.
    fn dispatched(sender: &ControlSender) {
        let stop = StopToken::new();
        assert_eq!(
            awaited(
                sender,
                ServiceControl::Run {
                    name: "barrier".into(),
                },
                &stop,
            ),
            LifecycleOutcome::NoOp,
            "the barrier control must resolve as an untouched no-op",
        );
    }

    /// Spawns a supervisor over `services` with a control channel and the private
    /// [`StoppingRecorder`], returning the sender, its event log, the interrupt gate, and
    /// the run handle.
    #[expect(
        clippy::type_complexity,
        reason = "a fixture's handles, destructured at every call"
    )]
    fn spawn_run(
        services: Vec<SupervisedService>,
    ) -> (
        ControlSender,
        Arc<Mutex<Vec<String>>>,
        Arc<GatedSignals>,
        thread::JoinHandle<Shutdown>,
    ) {
        let reporter = Arc::new(StoppingRecorder::new());
        let events = reporter.events();
        let (sender, inbox) = control_channel();
        let supervisor = Supervisor::new(services)
            .with_reporter(reporter)
            .with_control(Some(inbox));
        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let run =
            thread::spawn(move || supervisor.run(&sig_for_run, &MockProcessGroups::new(), &|_| {}));
        (sender, events, signals, run)
    }

    /// Every dispatch guard *acks* at once with `NoOp`: it does not hang the step, and it is
    /// not `Undelivered` (which is what dropping the ack into the `mem::replace`
    /// placeholder would quietly produce). A `Start` on a running service
    /// re-runs no init and a `Stop` on a stopped one no cleanup (no double-spawn, no
    /// double-cleanup), and a `Run` of a stopped service has no live drive to run. A
    /// `Stop` still SETTLES, whatever it lands on: a front-end applies the optimistic
    /// `Stopping` badge to whatever name it sent a Stop for and folds `service_paused(true)`,
    /// not the ack, into a `Stopped` settle, so without the emit a badge strands, for a
    /// ghost (a pool's copy not minted yet is one reachable) and for an
    /// already-stopped service alike.
    #[test]
    fn a_guard_no_op_acks_at_once_and_a_stop_still_settles() {
        let runner = RecordingRunner::new();
        let log = runner.log();
        let svc = recording_service(
            "svc",
            runner,
            vec![Tick::UntilStop],
            RecordingRunner::body("init"),
            RecordingRunner::body("cleanup"),
            SandboxStack::default(),
        );
        let stop = StopToken::new();
        let (sender, events, signals, run) = spawn_run(vec![svc]);
        wait_for(&events, "armed:svc");

        let start = || ServiceControl::Start {
            name: "svc".into(),
            recipe: None,
        };
        let rows = [
            (
                "start a running service",
                start(),
                LifecycleOutcome::NoOp,
                None,
            ),
            (
                "stop a ghost",
                ServiceControl::Stop("ghost".into()),
                LifecycleOutcome::NoOp,
                Some(("paused:ghost:true", 1)),
            ),
            (
                "stop a running service",
                ServiceControl::Stop("svc".into()),
                LifecycleOutcome::Completed,
                Some(("paused:svc:true", 1)),
            ),
            (
                "stop a stopped service",
                ServiceControl::Stop("svc".into()),
                LifecycleOutcome::NoOp,
                Some(("paused:svc:true", 2)),
            ),
            (
                "run a stopped service",
                ServiceControl::Run { name: "svc".into() },
                LifecycleOutcome::NoOp,
                None,
            ),
        ];
        for (label, command, outcome, settle) in rows {
            assert_eq!(awaited(&sender, command, &stop), outcome, "{label}");
            if let Some((event, count)) = settle {
                wait_for_count(&events, event, count);
            }
        }

        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
        assert_eq!(
            *log.lock().unwrap(),
            ["init", "cleanup"],
            "the redundant Start and Stop changed nothing"
        );
    }

    #[test]
    fn remove_drops_only_a_stopped_entry() {
        // ADR-0047's `auto` retire, second half: `Remove` drops the table entry — but
        // **only** from `Stopped`. On a live service it is a no-op (the service keeps
        // running), on an unknown name a no-op, and after a real remove the name is gone:
        // a following `Start` finds no entry, acks `NoOp`, and arms nothing.
        let stop = StopToken::new();
        let runner = RecordingRunner::new();
        let log = runner.log();
        let svc = recording_service(
            "pool_1",
            runner,
            vec![Tick::Elapsed, Tick::UntilStop],
            RecordingRunner::body("init"),
            RecordingRunner::body("cleanup"),
            SandboxStack::default(),
        );
        let (sender, events, signals, run) = spawn_run(vec![svc, probe_service()]);
        wait_for(&events, "armed:pool_1");
        wait_for_count(&log, "run", 1);

        assert_eq!(
            awaited(&sender, ServiceControl::Remove("ghost".into()), &stop),
            LifecycleOutcome::NoOp,
            "an unknown name is a no-op",
        );
        assert_eq!(
            awaited(&sender, ServiceControl::Remove("pool_1".into()), &stop),
            LifecycleOutcome::NoOp,
            "a running entry is never dropped out from under its thread",
        );
        // Still there and still live: a `Run` reaches its gate and a second run executes.
        assert_eq!(
            awaited(
                &sender,
                ServiceControl::Run {
                    name: "pool_1".into()
                },
                &stop
            ),
            LifecycleOutcome::Completed,
            "the refused `Remove` left the service running",
        );
        wait_for_count(&log, "run", 2);

        // Stop it — the cooperative stop runs `cleanup` — then the remove lands.
        assert_eq!(
            awaited(&sender, ServiceControl::Stop("pool_1".into()), &stop),
            LifecycleOutcome::Completed,
        );
        wait_for_count(&log, "cleanup", 1);
        assert_eq!(
            awaited(&sender, ServiceControl::Remove("pool_1".into()), &stop),
            LifecycleOutcome::Completed,
            "a stopped entry is dropped",
        );

        // The entry is gone, retained spec and all: a `Start` no-ops rather than
        // re-arming from the recipe the removed entry held.
        assert_eq!(
            awaited(
                &sender,
                ServiceControl::Start {
                    name: "pool_1".into(),
                    recipe: None,
                },
                &stop
            ),
            LifecycleOutcome::NoOp,
            "nothing remains to re-arm",
        );
        // FIFO barrier: `probe` settling proves the `Start` was dispatched, so the
        // absent second arm below is a decision, not a race.
        barrier(&sender, &events);
        let seen = events.lock().unwrap().clone();
        assert_eq!(
            seen.iter().filter(|e| *e == "armed:pool_1").count(),
            1,
            "the removed service must never arm again, saw {seen:?}",
        );
        assert_eq!(
            log.lock().unwrap().iter().filter(|t| *t == "init").count(),
            1,
        );

        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
    }

    #[test]
    fn insert_on_a_parked_name_takes_its_new_recipe() {
        // A reload that drops a stopped service leaves its entry parked, and a later reload
        // that adds it back sends `Insert`. That `Insert` replaces the parked recipe, and the
        // one a `Restage` staged while it was parked, so the next `Start` arms the newest.
        let stop = StopToken::new();
        let old_runner = RecordingRunner::new();
        let old_log = old_runner.log();
        let svc = recording_service(
            "svc",
            old_runner,
            vec![Tick::UntilStop],
            RecordingRunner::body("init"),
            RecordingRunner::body("cleanup"),
            SandboxStack::default(),
        );
        let (sender, events, signals, run) = spawn_run(vec![svc, probe_service()]);
        wait_for(&events, "armed:svc");
        assert_eq!(
            awaited(&sender, ServiceControl::Stop("svc".into()), &stop),
            LifecycleOutcome::Completed,
        );
        wait_for_count(&old_log, "cleanup", 1);

        let staged_runner = RecordingRunner::new();
        let staged_log = staged_runner.log();
        sender.send(ServiceControl::Restage {
            name: "svc".into(),
            recipe: Box::new(recording_service(
                "svc",
                staged_runner,
                vec![Tick::UntilStop],
                RecordingRunner::body("init-staged"),
                RecordingRunner::body("cleanup-staged"),
                SandboxStack::default(),
            )),
        });
        let new_runner = RecordingRunner::new();
        let new_log = new_runner.log();
        sender.send(ServiceControl::Insert(Box::new(recording_service(
            "svc",
            new_runner,
            vec![Tick::UntilStop],
            RecordingRunner::body("init-new"),
            RecordingRunner::body("cleanup-new"),
            SandboxStack::default(),
        ))));
        assert_eq!(
            awaited(
                &sender,
                ServiceControl::Start {
                    name: "svc".into(),
                    recipe: None,
                },
                &stop
            ),
            LifecycleOutcome::Completed,
        );
        wait_for_count(&new_log, "init-new", 1);

        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
        assert_eq!(
            *old_log.lock().unwrap(),
            ["init", "cleanup"],
            "the parked recipe never arms again"
        );
        assert!(
            staged_log.lock().unwrap().is_empty(),
            "the recipe staged while parked is replaced too"
        );
        assert_eq!(
            new_log.lock().unwrap().first().map(String::as_str),
            Some("init-new"),
            "the re-added recipe is the one that arms"
        );
    }

    #[test]
    fn restart_on_a_running_target_resolves_after_the_rearm_and_never_pauses() {
        // A `Restart`'s `Completed` rides the re-arm, and the transition stream carries no
        // `paused:true` — a front-end sees no stop flicker. `Completed` is *armed*, not
        // "`init` finished" (§5a), so arm 2's `armed:svc` may still be in flight here; the
        // claim is about `paused`.
        let stop = StopToken::new();
        let runner = RecordingRunner::new();
        let log = runner.log();
        let svc = recording_service(
            "svc",
            runner,
            vec![Tick::UntilStop, Tick::UntilStop],
            RecordingRunner::body("init"),
            RecordingRunner::body("cleanup"),
            SandboxStack::default(),
        );
        let (sender, events, signals, run) = spawn_run(vec![svc]);
        wait_for(&events, "armed:svc");

        assert_eq!(
            awaited(
                &sender,
                ServiceControl::Restart { name: "svc".into() },
                &stop
            ),
            LifecycleOutcome::Completed,
        );
        let seen = lifecycle_of(&events, "svc");
        assert!(
            seen.contains(&"paused:svc:false".to_owned()),
            "the re-arm had already un-paused when the waiter was released: {seen:?}",
        );
        assert!(
            !seen.contains(&"paused:svc:true".to_owned()),
            "a restart never parks: {seen:?}",
        );

        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                "init".to_owned(),
                "cleanup".to_owned(),
                "init".to_owned(),
                "cleanup".to_owned(),
            ],
            "both arms ran their full bracket",
        );
    }

    #[test]
    fn controls_after_every_bucket_has_stopped_are_dropped() {
        // Under ADR-0026, once every stage of the quit has begun and settled, the drain
        // lingers only on stops adopted at the quit, and a control other than a stop or a
        // force is **dropped**, whose `AckSender::drop` releases the waiter as `Undelivered`
        // rather than hanging it. This is why a `cleanup` body waiting on such a control at
        // the end of a quit proceeds instead of wedging it; a stop or a force is still served
        // (`a_stop_or_force_after_every_bucket_has_stopped_is_still_served`).
        let stop = StopToken::new();
        let runner = GatedRunner::new();
        let entered = runner.entered_signal();
        let gate = runner.gate();
        let (sender, events, signals, run) = spawn_run(vec![
            gated_service("svc", runner),
            service("idle", vec![Tick::UntilStop]),
        ]);
        wait_flag(&entered, "entered");

        // A control `Stop` before the quit: `svc` is `Stopping`, its gated run in flight,
        // and the quit adopts it in no stage. The quit's one stage holds `idle` alone.
        sender.send(ServiceControl::Stop("svc".into()));
        wait_for(&events, "stopping:svc");
        signals.release();
        wait_for(&events, "paused:idle:true");
        assert!(
            !events
                .lock()
                .unwrap()
                .iter()
                .any(|e| e == "paused:svc:true"),
            "the adopted stop is still in flight",
        );

        let dropped = pending(
            &sender,
            ServiceControl::Start {
                name: "svc".into(),
                recipe: None,
            },
            &stop,
        );
        assert_eq!(settle(dropped, &stop), LifecycleOutcome::Undelivered);

        set_flag(&gate);
        assert_eq!(join_within(run, RUN_DEADLINE), Shutdown::Graceful);
        assert_eq!(
            events
                .lock()
                .unwrap()
                .iter()
                .filter(|e| *e == "paused:svc:false")
                .count(),
            0,
            "the dropped start never re-armed svc",
        );
    }

    #[test]
    fn a_stop_or_force_after_every_bucket_has_stopped_is_still_served() {
        // A service the quit waits on but did not plan (already `Stopping`, in no stage) is
        // still served `Force` and `Stop` once every stage has begun and settled, so the
        // quit ends gracefully instead of waiting for a second interrupt.
        for force in [true, false] {
            let stop = StopToken::new();
            let runner = GatedRunner::new();
            let entered = runner.entered_signal();
            let gate = runner.gate();
            let (sender, events, signals, run) = spawn_run(vec![
                gated_service("svc", runner),
                service("idle", vec![Tick::UntilStop]),
            ]);
            wait_flag(&entered, "entered");

            sender.send(ServiceControl::Stop("svc".into()));
            wait_for(&events, "stopping:svc");
            signals.release();
            wait_for(&events, "paused:idle:true");

            if force {
                assert_eq!(
                    settle(
                        pending(&sender, ServiceControl::Force("svc".into()), &stop),
                        &stop,
                    ),
                    LifecycleOutcome::Completed,
                    "a force of a service the quit did not plan is served",
                );
                assert_eq!(
                    join_within(run, RUN_DEADLINE),
                    Shutdown::Graceful,
                    "the forced stop lets the quit end gracefully",
                );
                set_flag(&gate);
            } else {
                let waiter = pending(&sender, ServiceControl::Stop("svc".into()), &stop);
                // The stop must be dispatched before the gate opens: a `svc` that settles
                // first ends the quit and drops it. Controls are FIFO, and a start is
                // dropped on sight here, so its answer proves the stop ahead of it landed.
                assert_eq!(
                    awaited(
                        &sender,
                        ServiceControl::Start {
                            name: "svc".into(),
                            recipe: None,
                        },
                        &stop,
                    ),
                    LifecycleOutcome::Undelivered,
                    "a start past the last stage is dropped",
                );
                set_flag(&gate);
                assert_eq!(
                    settle(waiter, &stop),
                    LifecycleOutcome::Completed,
                    "a stop of a service the quit did not plan joins the stop in flight",
                );
                assert_eq!(
                    join_within(run, RUN_DEADLINE),
                    Shutdown::Graceful,
                    "the quit ends gracefully once the stop settles",
                );
            }
        }
    }

    // ---- ADR-0052 §5a: what the wait buys, end to end ------------------------
    //
    // These drive a **real interpreter** (`InterpRunner`) against the supervisor-stamped
    // context, so an `afkd_stop` in a service's `init` is genuinely dispatched, waited on,
    // and resolved through the select loop. Every service's runner shares one `MockFs`, so
    // `fs.deleted()` is a single ordered marker log across services.

    /// `fs.remove_file(<name>, force=true)` — an ordered marker in the shared `MockFs`
    /// deletion log (`MockFs::delete` records the attempt whether or not the path exists,
    /// and `force` keeps a missing path from failing the code).
    fn marker(name: &str) -> ir::Stmt {
        call_stmt(
            "fs",
            "remove_file",
            vec![
                ir::Arg {
                    name: None,
                    mutable: false,
                    value: ir::Expr::Value(Value::Str(name.to_owned())),
                },
                ir::Arg {
                    name: Some("force".into()),
                    mutable: false,
                    value: ir::Expr::Value(Value::Bool(true)),
                },
            ],
        )
    }

    /// `time.sleep(dur)`.
    fn sleep(dur: Duration) -> ir::Stmt {
        let ms = i64::try_from(dur.as_millis()).unwrap();
        call_stmt(
            "time",
            "sleep",
            vec![ir::Arg {
                name: None,
                mutable: false,
                value: ir::Expr::Value(Value::Duration(ms)),
            }],
        )
    }

    /// `afkd.<verb>(<target>)` naming the service `target`, with `wait` left out when
    /// `None`.
    fn lifecycle(action: afkd_lang::LifecycleAction, target: &str, wait: Option<bool>) -> ir::Stmt {
        use afkd_lang::LifecycleAction::{Restart, Start, Stop, Trigger};
        let verb = match action {
            Start => "start",
            Stop => "stop",
            Restart => "restart",
            Trigger => "run",
        };
        let mut args = vec![ir::Arg {
            name: None,
            mutable: false,
            value: ir::Expr::Def(ir::DefRef {
                kind: afkd_lang::ast::DefKind::Service,
                identity: target.to_owned(),
            }),
        }];
        if let Some(wait) = wait {
            args.push(ir::Arg {
                name: Some("wait".into()),
                mutable: false,
                value: ir::Expr::Value(Value::Bool(wait)),
            });
        }
        call_stmt("afkd", verb, args)
    }

    /// The marker names recorded so far, in order.
    fn markers(fs: &StdArc<MockFs>) -> Vec<String> {
        fs.deleted()
            .iter()
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect()
    }

    /// Spins until `needle` has been recorded, up to a generous deadline — the marker-log
    /// sibling of [`wait_for`]. A regression that makes a non-waiting step block fails the
    /// deadline rather than hanging the suite.
    fn wait_for_marker(fs: &StdArc<MockFs>, needle: &str) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if markers(fs).iter().any(|m| m == needle) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for marker {needle:?}; saw {:?}",
                markers(fs)
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// The index of `needle` in the ordered marker log.
    fn marker_at(fs: &StdArc<MockFs>, needle: &str) -> usize {
        let seen = markers(fs);
        seen.iter()
            .position(|m| m == needle)
            .unwrap_or_else(|| panic!("marker {needle:?} never recorded; saw {seen:?}"))
    }

    #[test]
    fn a_waiting_stop_orders_the_targets_cleanup_before_the_next_step() {
        // The ordering, on §4's motivating sequence: `afkd_stop db; afkd_start db2` in one body.
        // The stop's `wait true` is what makes `db`'s cleanup happen-before `db2`'s init — the
        // chain being
        //   db.cleanup → finish_stop's resolve → driver's step 2 → Start dispatch → db2.init.
        //
        // `db`'s cleanup parks on a test-owned switch, which turns the ordering from a
        // race into a **fact**: while the switch is closed, `db`'s terminal edge cannot be
        // reached, so a driver that has moved on to step 2 could only have done so without
        // waiting — and `db2-init` would already be recorded.
        let switch = crate::testutil::ParkSwitch::new();
        let fs = StdArc::new(MockFs::new());
        let driver = interp_service(
            "driver",
            InterpRunner::with_fs(FakeClock::new([]), StdArc::clone(&fs)),
            vec![Tick::UntilStop],
            code_body(vec![
                lifecycle(afkd_lang::LifecycleAction::Stop, "db", Some(true)),
                lifecycle(afkd_lang::LifecycleAction::Start, "db2", Some(true)),
            ]),
            Body::default(),
        );
        let db = interp_service(
            "db",
            InterpRunner::with_fs(
                FakeClock::parkable(vec![Tick::Park], StdArc::clone(&switch)),
                StdArc::clone(&fs),
            ),
            vec![Tick::UntilStop],
            Body::default(),
            code_body(vec![
                marker("db-cleanup-entered"),
                sleep(Duration::from_secs(3600)),
                marker("db-cleanup"),
            ]),
        );
        let mut db2 = interp_service(
            "db2",
            InterpRunner::with_fs(FakeClock::new([]), StdArc::clone(&fs)),
            vec![Tick::UntilStop],
            code_body(vec![marker("db2-init")]),
            Body::default(),
        );
        // Parked at boot, so only the driver's `afkd_start` can run its `init`.
        db2.autostart = false;

        let (sender, _events, signals, run) = spawn_run(vec![driver, db, db2]);
        wait_for_marker(&fs, "db-cleanup-entered");
        assert!(
            !markers(&fs).contains(&"db2-init".to_owned()),
            "the driver is still parked on the stop: it cannot have dispatched the start",
        );

        switch.cancel();
        wait_for_marker(&fs, "db2-init");
        assert!(
            marker_at(&fs, "db-cleanup") < marker_at(&fs, "db2-init"),
            "the waiting stop ordered the target's cleanup before the next step: {:?}",
            markers(&fs),
        );

        drop(sender);
        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
    }

    /// Runs `afkd.start(db, wait=true)` from a `driver`'s `init` against a parked `db` whose
    /// `on_start` is `marker, sleep, marker` followed by `db_tail`. The sleep parks on a
    /// test-owned switch, so while it is closed `on_start` provably has not returned, and a
    /// driver that has moved on could only have done so without waiting.
    ///
    /// Returns the final marker log and the reporter's events as of the moment the driver's
    /// step after the start ran.
    fn run_waiting_start(db_tail: Vec<ir::Stmt>) -> (Vec<String>, Vec<String>) {
        let switch = crate::testutil::ParkSwitch::new();
        let fs = StdArc::new(MockFs::new());
        let driver = interp_service(
            "driver",
            InterpRunner::with_fs(FakeClock::new([]), StdArc::clone(&fs)),
            vec![Tick::UntilStop],
            code_body(vec![
                lifecycle(afkd_lang::LifecycleAction::Start, "db", Some(true)),
                marker("driver-after"),
            ]),
            Body::default(),
        );
        let mut db_init = vec![
            marker("db-init-entered"),
            sleep(Duration::from_secs(3600)),
            marker("db-init"),
        ];
        db_init.extend(db_tail);
        let mut db = interp_service(
            "db",
            InterpRunner::with_fs(
                FakeClock::parkable(vec![Tick::Park], StdArc::clone(&switch)),
                StdArc::clone(&fs),
            ),
            vec![Tick::UntilStop],
            code_body(db_init),
            Body::default(),
        );
        // Parked at boot, so only the driver's `afkd_start` can run its `init`.
        db.autostart = false;

        let (sender, events, signals, run) = spawn_run(vec![driver, db]);
        wait_for_marker(&fs, "db-init-entered");
        assert!(
            !markers(&fs).contains(&"driver-after".to_owned()),
            "the driver is still parked on the start: it cannot have moved on",
        );

        switch.cancel();
        wait_for_marker(&fs, "driver-after");
        let seen = events.lock().unwrap().clone();

        drop(sender);
        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
        (markers(&fs), seen)
    }

    #[test]
    fn a_waiting_start_returns_once_the_targets_on_start_has_run() {
        // The ordering, on `afkd_start db; <next step>` in one body: the start's `wait true`
        // is what makes `db`'s `on_start` happen-before the next step.
        let (order, seen) = run_waiting_start(Vec::new());
        let at = |needle: &str| order.iter().position(|m| m == needle);
        assert!(
            at("db-init").is_some() && at("db-init") < at("driver-after"),
            "the waiting start returned once on_start had run: {order:?}",
        );
        // `StoppingRecorder::service_crashed` records nothing, so the order above is checked
        // through the shared marker log; the arm is the one reporter event that is visible.
        assert!(
            seen.iter().any(|e| e == "armed:db"),
            "an on_start that ended well arms the service before the start returns: {seen:?}",
        );
    }

    #[test]
    fn a_waiting_start_returns_once_a_failing_on_start_has_run() {
        // A failed `on_start` still completes the start: the crash shows on the target as
        // its own state, so the caller's step is not faulted.
        let (order, seen) = run_waiting_start(vec![ir::Stmt {
            kind: ir::StmtKind::Fail(Some(ir::Expr::Value(Value::Str("boom".into())))),
            line: 1,
        }]);
        let at = |needle: &str| order.iter().position(|m| m == needle);
        assert!(
            at("db-init").is_some() && at("db-init") < at("driver-after"),
            "the waiting start returned once the failing on_start had run: {order:?}",
        );
        assert!(
            !seen.iter().any(|e| e == "armed:db"),
            "an on_start that faulted never arms: {seen:?}",
        );
    }

    #[test]
    fn without_the_wait_the_step_returns_before_the_target_stops() {
        // The negative control, as a **liveness** claim rather than a race: `db`'s cleanup
        // is parked on a test-owned switch nothing has released, so its terminal edge
        // provably cannot have been reached. A `wait false` step still reaches its next
        // step; a regression that makes it block fails the deadline instead of hanging.
        let switch = crate::testutil::ParkSwitch::new();
        let fs = StdArc::new(MockFs::new());
        let driver = interp_service(
            "driver",
            InterpRunner::with_fs(FakeClock::new([]), StdArc::clone(&fs)),
            vec![Tick::UntilStop],
            code_body(vec![
                lifecycle(afkd_lang::LifecycleAction::Stop, "db", Some(false)),
                marker("driver-after"),
            ]),
            Body::default(),
        );
        let db = interp_service(
            "db",
            InterpRunner::with_fs(
                FakeClock::parkable(vec![Tick::Park], StdArc::clone(&switch)),
                StdArc::clone(&fs),
            ),
            vec![Tick::UntilStop],
            Body::default(),
            code_body(vec![
                // This sleep blocks on the switch, not on the stop: the terminal edge is held open.
                sleep(Duration::from_secs(3600)),
                marker("db-cleanup"),
            ]),
        );

        let (sender, _events, signals, run) = spawn_run(vec![driver, db]);
        wait_for_marker(&fs, "driver-after");
        assert!(
            !markers(&fs).contains(&"db-cleanup".to_owned()),
            "the step returned while the target's terminal edge was still parked: {:?}",
            markers(&fs),
        );

        // Release the parked cleanup so the drain can settle and no thread leaks.
        drop(sender);
        signals.release();
        switch.cancel();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
        assert!(markers(&fs).contains(&"db-cleanup".to_owned()));
    }

    #[test]
    fn a_global_stop_releases_a_parked_waiter_and_the_step_proceeds() {
        // The ack's wake is a child of the waiting step's own `ctx.stop`, so the drain's
        // token flip cascades in, the wait resolves `Interrupted`, and the step **proceeds**
        // — shutdown is not a run failure. `db`'s cleanup is parked, so nothing but the
        // cascade can release the driver's wait.
        let switch = crate::testutil::ParkSwitch::new();
        let fs = StdArc::new(MockFs::new());
        let driver = interp_service(
            "driver",
            InterpRunner::with_fs(FakeClock::new([]), StdArc::clone(&fs)),
            vec![Tick::UntilStop],
            code_body(vec![
                lifecycle(afkd_lang::LifecycleAction::Stop, "db", Some(true)),
                marker("driver-after"),
            ]),
            Body::default(),
        );
        let db = interp_service(
            "db",
            InterpRunner::with_fs(
                FakeClock::parkable(vec![Tick::Park], StdArc::clone(&switch)),
                StdArc::clone(&fs),
            ),
            vec![Tick::UntilStop],
            Body::default(),
            code_body(vec![
                // Recorded before the park, so the test can observe that `db`'s cleanup
                // has begun — i.e. the driver's `Stop` was dispatched and drained `db`.
                marker("db-cleanup-entered"),
                sleep(Duration::from_secs(3600)),
                marker("db-cleanup"),
            ]),
        );

        let (sender, _events, signals, run) = spawn_run(vec![driver, db]);
        // `db`'s cleanup is parked, so its thread cannot join and the driver's wait cannot
        // resolve `Completed` — and has not: the driver is parked before its next step.
        wait_for_marker(&fs, "db-cleanup-entered");
        assert!(!markers(&fs).contains(&"driver-after".to_owned()));

        // The global drain flips the driver's stop, which cascades into the ack's wake.
        drop(sender);
        signals.release();
        wait_for_marker(&fs, "driver-after");

        switch.cancel();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
    }

    #[test]
    fn a_waiting_stop_blocks_until_the_gated_run_finishes() {
        // A cooperative `Stop` on a service whose run is in flight
        // settles to `Stopped` ONLY when that run finishes — however long it takes — and its
        // `wait true` waiter resolves the real stop (`Completed`), never `Undelivered`. The
        // gated runner holds a run open with **zero wall-clock**: with no join deadline
        // there is nothing to advance past, so the gate *is* the fake clock. With no
        // escalation this settles exactly once, on the run's edge.
        let stop = StopToken::new();
        let runner = GatedRunner::new();
        let entered = runner.entered_signal();
        let gate = runner.gate();
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let (sender, inbox) = control_channel();
        let supervisor = Supervisor::new(vec![gated_service("svc", runner), probe_service()])
            .with_reporter(reporter)
            .with_control(Some(inbox));

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(&sig_for_run, groups_for_run.as_ref(), &|_| {}));

        // Wait until the run is actually in flight, then stop it with a `wait true` waiter.
        wait_flag(&entered, "entered");
        let stopping = pending(&sender, ServiceControl::Stop("svc".into()), &stop);
        // FIFO barrier: observing `probe` settle proves the `Stop` above has already been
        // dispatched (its token flipped, its join off-loaded) — so `svc` is now `Stopping`.
        barrier(&sender, &events);

        // It blocks: while the gated run is in flight the stop has not settled. A short
        // bounded wait on a co-waiter times out rather than resolving, and no early
        // `paused:svc:true` — nor any `service_error:svc` (the escalation is gone) — leaked.
        let co_waiter = pending(&sender, ServiceControl::Stop("svc".into()), &stop);
        assert_eq!(
            co_waiter.wait(&BoundedClock, &stop, Some(Duration::from_millis(50))),
            LifecycleOutcome::TimedOut,
            "a cooperative stop stays pending while its run is still in flight",
        );
        {
            let seen = events.lock().unwrap();
            assert!(
                !seen.iter().any(|e| e == "paused:svc:true"),
                "the stop must not settle before the run finishes, saw {seen:?}",
            );
            assert!(
                !seen.iter().any(|e| e.starts_with("service_error:svc")),
                "no escalation/timeout error may surface, saw {seen:?}",
            );
        }

        // Release the run: its join lands, the stop settles, and the waiter resolves the
        // real stop — `Completed`, never `Undelivered`.
        set_flag(&gate);
        assert_eq!(
            settle(stopping, &stop),
            LifecycleOutcome::Completed,
            "the `wait true` waiter rides the real `Stopped` edge",
        );
        // `Completed` means the thread joined (its `cleanup` ran) and the service is parked.
        // Read *before* any wait: had the ack resolved before `finish_stop`'s work, the park
        // would not be reported yet.
        {
            let seen = events.lock().unwrap();
            assert_eq!(
                seen.iter().filter(|e| *e == "paused:svc:true").count(),
                1,
                "the stop settled exactly once, before its waiter was released; got {seen:?}",
            );
            assert!(
                !seen.iter().any(|e| e.starts_with("service_error:svc")),
                "no timeout error ever surfaced, got {seen:?}",
            );
        }

        signals.release();
        let outcome = join_within(run, RUN_DEADLINE);
        assert_eq!(outcome, Shutdown::Graceful);
        assert!(!groups.killed());
    }

    // ---- ADR-0047 §8: a base name addresses the whole instance family ------------

    /// The `bosse` family plus the neighbours that must never be caught by it: `bossey.1`
    /// shares a prefix but is `bossey`'s copy, `bosse_2` is an ordinary authored name, and
    /// `bosse.10` is past the cap, so no mint produced it.
    const FAMILY: &[&str] = &["bosse.0", "bosse.1", "bosse.2"];
    const OUTSIDERS: &[&str] = &["bossey.1", "bosse_2", "bosse.10"];

    /// One member of the family fixture: a recording service that parks at its gate, and
    /// the tag log its `init`/`run`/`cleanup` bodies land in.
    fn family_member(name: &str) -> (SupervisedService, Arc<Mutex<Vec<String>>>) {
        let runner = RecordingRunner::new();
        let log = runner.log();
        let svc = recording_service(
            name,
            runner,
            vec![Tick::UntilStop],
            RecordingRunner::body("init"),
            RecordingRunner::body("cleanup"),
            SandboxStack::default(),
        );
        (svc, log)
    }

    /// How many times `tag` was recorded in one member's log.
    fn tag_count(log: &Arc<Mutex<Vec<String>>>, tag: &str) -> usize {
        log.lock().unwrap().iter().filter(|t| *t == tag).count()
    }

    /// Sends `command` addressed at a **family** and blocks on the folded answer — what a
    /// `wait true` `afkd_stop <base>` does inside a step.
    fn family_awaited(
        sender: &ControlSender,
        command: ServiceControl,
        stop: &StopToken,
    ) -> LifecycleOutcome {
        settle(
            pending_scoped(sender, command, stop, ControlScope::Family),
            stop,
        )
    }

    #[test]
    fn a_family_verb_reaches_the_base_and_every_live_copy() {
        // ADR-0047 §8 over the **real** select loop: naming the base acts on the base and
        // on every live copy of it, and the members' acks fold into the one answer the
        // waiting step hears. The fourth copy is minted the way a pool
        // mints one — `Insert` then `Start`, at run time, with no load-time expansion — so
        // the rule is shown to be lexical: neither the dispatch nor this fixture knows the
        // word `instances`.
        let stop = StopToken::new();
        let mut services = Vec::new();
        let mut logs = Vec::new();
        for name in FAMILY {
            let (svc, log) = family_member(name);
            services.push(svc);
            logs.push(log);
        }
        let outsiders: Vec<_> = OUTSIDERS
            .iter()
            .map(|name| {
                let (svc, log) = family_member(name);
                services.push(svc);
                log
            })
            .collect();
        let (sender, events, signals, run) = spawn_run(services);
        for name in FAMILY.iter().chain(OUTSIDERS) {
            wait_for(&events, &format!("armed:{name}"));
        }

        let (copy, copy_log) = family_member("bosse.3");
        sender.send(ServiceControl::Insert(Box::new(copy)));
        assert_eq!(
            awaited(
                &sender,
                ServiceControl::Start {
                    name: "bosse.3".into(),
                    recipe: None,
                },
                &stop,
            ),
            LifecycleOutcome::Completed,
        );
        wait_for(&events, "armed:bosse.3");
        logs.push(copy_log);
        let members: Vec<&str> = FAMILY.iter().copied().chain(["bosse.3"]).collect();

        // `afkd_trigger bosse`: one forced run **per live copy**, the honest reading of
        // "force a run of this service" when the service is four copies.
        assert_eq!(
            family_awaited(
                &sender,
                ServiceControl::Run {
                    name: "bosse".into()
                },
                &stop,
            ),
            LifecycleOutcome::Completed,
        );
        for log in &logs {
            wait_for_count(log, "run", 1);
        }
        for (name, log) in OUTSIDERS.iter().zip(&outsiders) {
            assert_eq!(tag_count(log, "run"), 0, "{name} is not in bosse's family");
        }

        // `afkd_stop bosse`: every copy parks, and the fold answers only once the last of
        // them has — each member's `cleanup` has already run when the waiter returns.
        assert_eq!(
            family_awaited(&sender, ServiceControl::Stop("bosse".into()), &stop),
            LifecycleOutcome::Completed,
        );
        let seen = events.lock().unwrap().clone();
        for name in &members {
            assert!(
                seen.contains(&format!("paused:{name}:true")),
                "{name} never parked: {seen:?}",
            );
        }
        for (name, log) in members.iter().zip(&logs) {
            assert_eq!(
                tag_count(log, "cleanup"),
                1,
                "{name} settled before the fold"
            );
        }
        for name in OUTSIDERS {
            assert!(
                !seen.contains(&format!("paused:{name}:true")),
                "{name} was parked by a verb that never named it: {seen:?}",
            );
        }

        // A family in which nothing is running answers `no-op`, exactly as one stopped
        // service does — the fold takes the strongest thing that happened anywhere.
        assert_eq!(
            family_awaited(&sender, ServiceControl::Stop("bosse".into()), &stop),
            LifecycleOutcome::NoOp,
        );

        // `afkd_start bosse` re-arms all four; `afkd_restart bosse` then drains and re-arms
        // all four again.
        assert_eq!(
            family_awaited(
                &sender,
                ServiceControl::Start {
                    name: "bosse".into(),
                    recipe: None,
                },
                &stop,
            ),
            LifecycleOutcome::Completed,
        );
        for name in &members {
            wait_for_count(&events, &format!("armed:{name}"), 2);
        }
        assert_eq!(
            family_awaited(
                &sender,
                ServiceControl::Restart {
                    name: "bosse".into()
                },
                &stop,
            ),
            LifecycleOutcome::Completed,
        );
        for name in &members {
            wait_for_count(&events, &format!("armed:{name}"), 3);
        }
        for (name, log) in OUTSIDERS.iter().zip(&outsiders) {
            assert_eq!(
                tag_count(log, "init"),
                1,
                "{name} was armed once, at boot, and never touched again",
            );
        }

        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
    }

    #[test]
    fn a_family_operand_reaches_its_live_members() {
        // One row per operand: a pool with nothing minted yet, where only
        // `bosse.0` is live, so the family of `bosse` has one member that is **not** the
        // operand's own name (the single dispatch would look `bosse` up, find nothing and
        // answer `NoOp`; the family dispatch reaches copy 0 and parks it). The fall-through
        // the fan-out rests on: an ordinary service is a family of one, its verb behaving
        // byte for byte as it does without a family, and a name no service carries still resolves
        // `NoOp` at once rather than hanging the step, and reports nothing, as
        // `a_family_operand_no_service_carries_reports_nothing` pins.
        let stop = StopToken::new();
        let (copy0, _log) = family_member("bosse.0");
        let (sender, events, signals, run) =
            spawn_run(vec![copy0, service("svc", vec![Tick::UntilStop])]);
        wait_for(&events, "armed:bosse.0");
        wait_for(&events, "armed:svc");

        let rows = [
            (
                "bosse",
                LifecycleOutcome::Completed,
                Some("paused:bosse.0:true"),
            ),
            ("svc", LifecycleOutcome::Completed, Some("paused:svc:true")),
            ("ghost", LifecycleOutcome::NoOp, None),
        ];
        for (operand, outcome, settled) in rows {
            assert_eq!(
                family_awaited(&sender, ServiceControl::Stop(operand.into()), &stop),
                outcome,
                "{operand}"
            );
            if let Some(event) = settled {
                wait_for(&events, event);
            }
        }

        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
    }

    #[test]
    fn a_family_operand_no_service_carries_reports_nothing() {
        // A run's computed name the daemon has no service by: every verb acks `NoOp`, and none
        // reports a state for it, so the name never becomes a stopped row in `afk status`.
        // `SVC` folds to the live `svc`, whose family of one is `svc` itself, so the exact
        // dispatch would miss it too: it is a name no service carries either.
        let stop = StopToken::new();
        let (copy0, _log) = family_member("bosse.0");
        let (sender, events, signals, run) =
            spawn_run(vec![copy0, service("svc", vec![Tick::UntilStop])]);
        wait_for(&events, "armed:bosse.0");
        wait_for(&events, "armed:svc");

        let commands = [
            ServiceControl::Stop("ghost".into()),
            ServiceControl::Stop("SVC".into()),
            ServiceControl::Start {
                name: "ghost".into(),
                recipe: None,
            },
            ServiceControl::Restart {
                name: "ghost".into(),
            },
            ServiceControl::Run {
                name: "ghost".into(),
            },
        ];
        for command in commands {
            let label = format!("{command:?}");
            assert_eq!(
                family_awaited(&sender, command, &stop),
                LifecycleOutcome::NoOp,
                "{label}"
            );
        }
        dispatched(&sender);

        let seen = events.lock().unwrap().clone();
        assert!(
            !seen
                .iter()
                .any(|e| e.starts_with("paused:ghost:") || e.starts_with("paused:SVC:")),
            "a name no service carries reported a state: {seen:?}",
        );

        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
    }

    /// Keeps the control handle each run was stamped with, so a test judges names through
    /// the very handle a run's lifecycle call reads.
    #[derive(Default)]
    struct HandleRunner {
        handles: Mutex<Vec<ControlHandle>>,
    }

    impl StepsRunner for HandleRunner {
        fn run_once(&self, base: &RunContext) -> Signal {
            self.handles.lock().unwrap().push(base.control.clone());
            Signal::Proceed
        }

        fn run_body(&self, _base: &RunContext, _body: &Body) -> Signal {
            Signal::Proceed
        }
    }

    #[test]
    fn a_runs_handle_judges_names_against_the_table_as_it_changes() {
        // The roster a run judges a name against is the table's: the boot services, a
        // service a reload inserts, and not one `Remove` dropped.
        let stop = StopToken::new();
        let runner = Arc::new(HandleRunner::default());
        let pool = SupervisedService {
            runner: Arc::clone(&runner) as Arc<dyn StepsRunner + Send + Sync>,
            ..service("pool_1", vec![Tick::Elapsed, Tick::UntilStop])
        };
        let (sender, events, signals, run) = spawn_run(vec![pool, probe_service()]);
        wait_for(&events, "armed:pool_1");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let handle = loop {
            if let Some(handle) = runner.handles.lock().unwrap().first() {
                break handle.clone();
            }
            assert!(std::time::Instant::now() < deadline, "pool_1 never ran");
            thread::sleep(Duration::from_millis(5));
        };
        assert!(!handle.lacks_service("pool_1"), "a boot service");
        assert!(!handle.lacks_service("probe"), "its boot sibling");
        assert!(handle.lacks_service("late"), "not inserted yet");
        assert!(handle.lacks_service("ghost"), "a name no service carries");

        let late = service("late", vec![Tick::UntilStop]);
        assert_eq!(
            awaited(&sender, ServiceControl::Insert(Box::new(late)), &stop),
            LifecycleOutcome::NoOp,
        );
        assert!(!handle.lacks_service("late"), "a reload-inserted service");

        assert_eq!(
            awaited(&sender, ServiceControl::Stop("pool_1".into()), &stop),
            LifecycleOutcome::Completed,
        );
        assert!(
            !handle.lacks_service("pool_1"),
            "a stopped service is still the table's"
        );
        assert_eq!(
            awaited(&sender, ServiceControl::Remove("pool_1".into()), &stop),
            LifecycleOutcome::Completed,
        );
        assert!(handle.lacks_service("pool_1"), "a removed service");

        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
    }

    /// Sends, from its run, whether its handle judges `last` a name the daemon lacks.
    struct JudgingRunner(mpsc::Sender<bool>);

    impl StepsRunner for JudgingRunner {
        fn run_once(&self, base: &RunContext) -> Signal {
            let _ = self.0.send(base.control.lacks_service("last"));
            Signal::Proceed
        }

        fn run_body(&self, _base: &RunContext, _body: &Body) -> Signal {
            Signal::Proceed
        }
    }

    /// A reporter that holds the arming at `gate`'s parked report, which `arm_all` makes on
    /// the supervisor thread, until a run's judgement arrives on `judged` (bounded), and then
    /// passes it on to `verdict`: `None` when no run judged in time.
    struct ParkGate {
        judged: Mutex<mpsc::Receiver<bool>>,
        verdict: mpsc::Sender<Option<bool>>,
    }

    impl Reporter for ParkGate {
        fn service_armed(&self, _service: &str) {}
        fn service_paused(&self, service: &str, paused: bool) {
            if service == "gate" && paused {
                let judged = self.judged.lock().unwrap();
                let _ = self
                    .verdict
                    .send(judged.recv_timeout(Duration::from_secs(5)).ok());
            }
        }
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

    #[test]
    fn every_boot_name_is_on_the_roster_before_the_first_service_runs() {
        // `first` is armed, and runs, while the arming is held at `gate`, before `last` is
        // armed. Its run already finds `last`: a command it sent would be dispatched once
        // the whole table is built, so its judgement must not miss a boot sibling.
        let (judged_tx, judged) = mpsc::channel();
        let (verdict_tx, verdict) = mpsc::channel();
        let first = SupervisedService {
            runner: Arc::new(JudgingRunner(judged_tx)),
            ..service("first", vec![Tick::Elapsed, Tick::UntilStop])
        };
        let gate = SupervisedService {
            autostart: false,
            ..service("gate", vec![Tick::UntilStop])
        };
        let last = service("last", vec![Tick::UntilStop]);
        let supervisor =
            Supervisor::new(vec![first, gate, last]).with_reporter(Arc::new(ParkGate {
                judged: Mutex::new(judged),
                verdict: verdict_tx,
            }));
        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let run =
            thread::spawn(move || supervisor.run(&sig_for_run, &MockProcessGroups::new(), &|_| {}));

        assert_eq!(
            verdict.recv_timeout(Duration::from_secs(10)),
            Ok(Some(false)),
            "`first`'s run judged `last` before it was armed",
        );

        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
    }

    #[test]
    fn the_family_fan_in_terminates_when_the_members_states_drop() {
        // The termination argument as a **bounded** assertion. The fan-in holds a token
        // nothing ever flips, so it can only end by resolution — and resolution is total
        // because every member's `AckSender` is either resolved on a dispatch edge or
        // dropped with the state that parked it, whose `Drop` fills `Undelivered`. Dropping
        // the table exercises that second path for all three members at once.
        let reporter: Arc<dyn Reporter> = Arc::new(RecordingReporter::new());
        let (sender, _inbox) = control_channel();
        let (tx, _rx) = mpsc::channel();
        let mut services = armed_table(FAMILY, &reporter, &sender);
        let dispatch_family_awaiting = |command, services: &mut HashMap<String, Service>| {
            let conn = StopToken::new();
            let (ack, waiter) = AckWaiter::pair(&conn);
            dispatch_control(
                ControlRequest {
                    command,
                    ack: Some(ack),
                    scope: ControlScope::Family,
                },
                services,
                &Dispatch {
                    tx: &tx,
                    reporter: &reporter,
                    control: &sender,
                    roster: &Roster::default(),
                    groups: &MockProcessGroups::new(),
                    active_runs: &ActiveRuns::new(),
                    due: None,
                },
            );
            (waiter, conn)
        };

        // First, the resolving path: a `Run` resolves on the dispatch edge itself, so the
        // caller hears the **folded** answer rather than the `Undelivered` a merely-dropped
        // ack would give.
        let (waiter, conn) = dispatch_family_awaiting(
            ServiceControl::Run {
                name: "bosse".into(),
            },
            &mut services,
        );
        assert_eq!(
            waiter.wait(&BoundedClock, &conn, Some(ACK_DEADLINE)),
            LifecycleOutcome::Completed,
        );

        let (waiter, conn) =
            dispatch_family_awaiting(ServiceControl::Stop("bosse".into()), &mut services);
        // Every member really was dispatched: each `Running` stop flips its token and parks
        // its minted `AckSender` on the `Stopping` state. Nothing resolves them here —
        // there is no select loop to deliver `Event::Stopped`.
        for name in FAMILY {
            assert!(
                matches!(services[*name].state, ServiceState::Stopping { .. }),
                "{name} was not dispatched: it is not Stopping",
            );
        }

        drop(services);
        assert_eq!(
            waiter.wait(&BoundedClock, &conn, Some(ACK_DEADLINE)),
            LifecycleOutcome::Undelivered,
            "the fan-in must wake on each member's fill, fold, resolve the caller and exit",
        );
    }

    #[test]
    fn the_family_fold_ranks_the_strongest_outcome_and_empties_to_no_op() {
        use LifecycleOutcome::*;
        // The precedence the caller's one answer is folded through, highest first —
        // `Completed` (something really happened somewhere) down to `NoOp` (nothing did).
        let fold = |outcomes: &[LifecycleOutcome]| fold_outcomes(outcomes.iter().copied());
        assert_eq!(fold(&[]), NoOp, "no member, nothing happened");
        for outcome in [Completed, Superseded, Interrupted, Undelivered, NoOp] {
            assert_eq!(fold(&[outcome]), outcome, "a family of one folds to itself");
        }
        // The row the family case really produces: three copies were already stopped and
        // the fourth really parked, so the step narrates `completed`, not `no-op`.
        assert_eq!(fold(&[NoOp, NoOp, Completed, NoOp]), Completed);
        assert_eq!(fold(&[NoOp, Superseded, Interrupted]), Superseded);
        assert_eq!(fold(&[NoOp, Undelivered, Interrupted]), Interrupted);
        assert_eq!(fold(&[NoOp, Undelivered]), Undelivered);
        assert_eq!(fold(&[NoOp, NoOp]), NoOp);
        // `TimedOut` is unreachable here (only a bounded wait mints one, and every member
        // waits unbounded) and ranks below everything, so it can never mask a real answer.
        assert_eq!(fold(&[TimedOut, NoOp]), NoOp);
        assert_eq!(fold(&[TimedOut, Completed]), Completed);
    }

    // ---- the `queue NAME` lane, driven through the real `build_retained` wiring ----

    /// A [`StepsRunner`] that logs `Enter`/`Exit` around every entry it is asked for,
    /// tagged `<service>/<kind>`, and holds the body for a beat so an overlap has room
    /// to happen. It also tracks the number of bodies live at once and keeps the
    /// **high-water mark**, so any overlap — however brief, and on whatever thread —
    /// is caught by a value, not by a panic the supervisor would swallow.
    struct LaneRunner {
        service: String,
        log: Arc<Mutex<Vec<String>>>,
        live: Arc<AtomicUsize>,
        peak: Arc<AtomicUsize>,
        /// Released before the body runs, so a test can pin a run inside the lane.
        gate: Option<Arc<Gate>>,
    }

    impl LaneRunner {
        fn new(service: &str, shared: &LaneLog) -> Self {
            Self {
                service: service.to_owned(),
                log: Arc::clone(&shared.log),
                live: Arc::clone(&shared.live),
                peak: Arc::clone(&shared.peak),
                gate: None,
            }
        }

        fn gated(mut self, gate: &Arc<Gate>) -> Self {
            self.gate = Some(Arc::clone(gate));
            self
        }

        fn enter(&self, kind: &str) -> Signal {
            let tag = format!("{}/{kind}", self.service);
            lock(&self.log).push(format!("enter {tag}"));
            let live = self.live.fetch_add(1, SeqCst) + 1;
            self.peak.fetch_max(live, SeqCst);
            if let Some(gate) = &self.gate {
                gate.wait();
            }
            thread::sleep(Duration::from_millis(20));
            self.live.fetch_sub(1, SeqCst);
            lock(&self.log).push(format!("exit {tag}"));
            Signal::Proceed
        }
    }

    impl StepsRunner for LaneRunner {
        fn run_once(&self, _base: &RunContext) -> Signal {
            self.enter("run")
        }

        fn run_body(&self, _base: &RunContext, body: &Body) -> Signal {
            // An empty body is the ADR-0012 no-op: nothing is logged and nothing is
            // held, exactly as `CountingRunner`/`RecordingRunner` treat it.
            match shell_line(body) {
                Some(cmd) => self.enter(cmd),
                None => Signal::Proceed,
            }
        }
    }

    /// The state every [`LaneRunner`] on one lane shares: the flat enter/exit log, the
    /// live-body count, and its high-water mark.
    #[derive(Default)]
    struct LaneLog {
        log: Arc<Mutex<Vec<String>>>,
        live: Arc<AtomicUsize>,
        peak: Arc<AtomicUsize>,
    }

    impl LaneLog {
        fn entries(&self) -> Vec<String> {
            lock(&self.log).clone()
        }

        /// Blocks until `needle` is in the log, panicking past a generous deadline. A
        /// `LaneRunner` pushes its `enter` *before* it parks on its gate, so this is how
        /// "the lane-mate really is mid-run, holding the lane" becomes a fact a test
        /// reads rather than a sleep it hopes for.
        fn wait_for_entry(&self, needle: &str) {
            let deadline = std::time::Instant::now() + RUN_DEADLINE;
            while !self.entries().iter().any(|e| e == needle) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "{needle:?} never landed: {:?}",
                    self.entries()
                );
                thread::sleep(Duration::from_millis(5));
            }
        }

        /// The log **filtered to one body kind** is well-nested iff every `enter X` is
        /// immediately followed by its own `exit X` — which is exactly "no `kind` body
        /// overlapped another `kind` body", asserted over the whole cross product the run
        /// produced rather than one hand-picked pair.
        ///
        /// Filtered, not whole: only runs take the lane now, so lifecycle bodies may
        /// legitimately interleave with anything and would break an un-filtered pairing.
        /// The `peak` high-water mark is for the same reason not asserted here — it
        /// counts every kind — and is read directly by the unqueued-overlap companion.
        fn assert_well_nested_over(&self, kind: &str) {
            let suffix = format!("/{kind}");
            let entries: Vec<String> = self
                .entries()
                .into_iter()
                .filter(|e| e.ends_with(&suffix))
                .collect();
            assert!(!entries.is_empty(), "no {kind} ran");
            for pair in entries.chunks(2) {
                let [open, close] = pair else {
                    panic!("an unpaired entry: {entries:?}");
                };
                let tag = open.strip_prefix("enter ").unwrap_or_else(|| {
                    panic!("expected an `enter`, got {open:?} in {entries:?}");
                });
                assert_eq!(close, &format!("exit {tag}"), "interleaved: {entries:?}");
            }
        }
    }

    /// A one-shot latch a test releases: a body blocks here so the test can pin it
    /// inside the lane while it drives the rest of the scenario.
    #[derive(Default)]
    struct Gate {
        open: Mutex<bool>,
        changed: std::sync::Condvar,
    }

    impl Gate {
        fn wait(&self) {
            let mut open = lock(&self.open);
            while !*open {
                open = self
                    .changed
                    .wait(open)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        }

        fn open(&self) {
            *lock(&self.open) = true;
            self.changed.notify_all();
        }
    }

    /// A service wired the way the app wires a queued one: the shared slot and tagged
    /// `init`/`cleanup` bodies (an empty `Vec` for "no body"), over any runner — a
    /// [`LaneRunner`] for the overlap tests, a [`RecordingRunner`] for the ones that
    /// need a body to *fault*.
    fn queued_service(
        name: &str,
        runner: Arc<dyn StepsRunner + Send + Sync>,
        ticks: Vec<Tick>,
        init: Body,
        cleanup: Body,
        slot: Option<Arc<QueueSlot>>,
    ) -> SupervisedService {
        SupervisedService {
            name: name.to_owned(),
            configuration: None,
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            runner,
            clock: Arc::new(FakeClock::new(ticks)),
            init,
            cleanup,
            on_fail: Body::default(),
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: stdio_sink(),
            trace: TraceHandle::noop(),
            // These fixtures assert exclusion, not order, so every one of them joins
            // the lane at the default level (`Lane::from`) — which is exactly what a
            // bare `queue NAME` buys. The priority ordering is asserted in `queue.rs`,
            // over the primitive itself.
            queue: slot.map(Lane::from),
        }
    }

    /// [`queued_service`] over a [`LaneRunner`] — the shape every enter/exit overlap test
    /// wants.
    fn lane_service(
        name: &str,
        runner: LaneRunner,
        ticks: Vec<Tick>,
        init: Body,
        cleanup: Body,
        slot: Option<Arc<QueueSlot>>,
    ) -> SupervisedService {
        queued_service(name, Arc::new(runner), ticks, init, cleanup, slot)
    }

    #[test]
    fn two_services_on_one_queue_never_overlap_in_a_run() {
        // Through the production `build_retained` wrap (so a broken wire order
        // fails here too): two services sharing one lane, each running a non-empty
        // `init`, one run, and a non-empty `cleanup`. The lane covers the **runs**, so
        // that is what the disjointness is asserted over. The lifecycle bodies stay in
        // the fixture deliberately — they are what a real queued service has, and the
        // wrap has to keep working with them there — but they are free to overlap.
        let shared = LaneLog::default();
        let slot = QueueSlot::new("heavy");
        let services = vec![
            lane_service(
                "a",
                LaneRunner::new("a", &shared),
                vec![Tick::Elapsed, Tick::UntilStop],
                RecordingRunner::body("init"),
                RecordingRunner::body("cleanup"),
                Some(Arc::clone(&slot)),
            ),
            lane_service(
                "b",
                LaneRunner::new("b", &shared),
                vec![Tick::Elapsed, Tick::UntilStop],
                RecordingRunner::body("init"),
                RecordingRunner::body("cleanup"),
                Some(Arc::clone(&slot)),
            ),
        ];
        let supervisor = Supervisor::new(services);
        // A gated interrupt, not an immediate one: both runs must land *before* the
        // drain, or the flipped stop would end each drive loop before it ever ran and
        // the test would assert disjointness over `init`/`cleanup` alone.
        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let log = Arc::clone(&shared.log);
        let run =
            thread::spawn(move || supervisor.run(&sig_for_run, groups_for_run.as_ref(), &|_| {}));

        let deadline = std::time::Instant::now() + RUN_DEADLINE;
        loop {
            let seen = lock(&log).clone();
            if ["exit a/run", "exit b/run"]
                .iter()
                .all(|tag| seen.iter().any(|e| e == tag))
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "both runs never ran: {seen:?}"
            );
            thread::sleep(Duration::from_millis(5));
        }
        signals.release();
        assert_eq!(join_within(run, RUN_DEADLINE), Shutdown::Graceful);

        shared.assert_well_nested_over("run");
        let entries = shared.entries();
        for tag in [
            "a/init",
            "a/run",
            "a/cleanup",
            "b/init",
            "b/run",
            "b/cleanup",
        ] {
            assert!(
                entries.contains(&format!("enter {tag}")),
                "{tag} never ran: {entries:?}"
            );
        }
    }

    #[test]
    fn a_lifecycle_body_runs_and_arms_while_the_lane_is_held() {
        // No lifecycle body touches the lane, empty or not. The test sits on the
        // lane for the whole run; `a`'s non-empty `init` runs to completion under that
        // hold and `b`'s empty one does too, so **both** arm. If either queued, every
        // service on a busy lane would sit un-armed at boot — trigger not yet watching,
        // an `fswatch` edit in that window gone — for the length of a lane-mate's run.
        let shared = LaneLog::default();
        let slot = QueueSlot::new("heavy");
        let held = slot.hold();
        let services = vec![
            lane_service(
                "a",
                LaneRunner::new("a", &shared),
                vec![Tick::UntilStop],
                RecordingRunner::body("init"),
                RecordingRunner::body("cleanup"),
                Some(Arc::clone(&slot)),
            ),
            lane_service(
                "b",
                LaneRunner::new("b", &shared),
                vec![Tick::UntilStop],
                Body::default(),
                Body::default(),
                Some(Arc::clone(&slot)),
            ),
        ];
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let supervisor = Supervisor::new(services).with_reporter(reporter);
        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(&sig_for_run, groups_for_run.as_ref(), &|_| {}));

        // Both arm while the test still holds the lane — the un-queued `init` is what
        // makes `a`'s arm possible at all.
        wait_for(&events, "armed:a");
        wait_for(&events, "armed:b");
        // …and `a`'s `init` really ran, start to finish, under that hold: `armed:a` is
        // emitted after `run_body(init)` returns, and the enter/exit pair proves the
        // body executed rather than being skipped.
        let entries = shared.entries();
        for tag in ["enter a/init", "exit a/init"] {
            assert!(
                entries.contains(&tag.to_owned()),
                "{tag} never landed under the hold: {entries:?}"
            );
        }
        assert_eq!(slot.waiting(), 0, "a lifecycle body took a ticket");

        signals.release();
        assert_eq!(join_within(run, RUN_DEADLINE), Shutdown::Graceful);
        // The drain, too, ran both `cleanup`s with the lane never released.
        assert!(
            shared.entries().contains(&"exit a/cleanup".to_owned()),
            "`a`'s cleanup never finished under the hold: {:?}",
            shared.entries()
        );
        // …and the whole run, both `init`s and both `cleanup`s under a permanently held
        // lane, is **silent** on the lane: no `Queued` badge ever displaces a `Starting`
        // or a `Stopping`, because there is no lifecycle wait to announce in the first
        // place. Neither service ever took a ticket either (asserted above at boot and
        // again here across the drain), so the silence is structural, not a race won.
        let seen = events.lock().unwrap().clone();
        assert!(
            !seen.iter().any(|e| e.starts_with("queued:")),
            "a lifecycle body announced a lane wait: {seen:?}"
        );
        assert_eq!(slot.waiting(), 0, "a lifecycle body took a ticket");
        drop(held);
    }

    #[test]
    fn a_queued_run_announces_its_wait_before_the_run_bracket() {
        // The wait is visible, and it is visible **before** the run — `queued`,
        // then the `run_started`/`run_ok` bracket of the run that finally happened. That
        // ordering is the whole reason the queue wrap sits *outside* the reporter (it is
        // what lets the front-end paint `Queued` instead of a `Busy` burning nothing), so
        // it is asserted as a sequence, not a set. `svc` is boot-stopped and started only
        // once `holder` is an *observed* fact inside its own gated run, so it provably
        // meets a busy lane rather than racing one for it.
        let shared = LaneLog::default();
        let slot = QueueSlot::new("heavy");
        let gate = Arc::new(Gate::default());
        let mut svc = lane_service(
            "svc",
            LaneRunner::new("svc", &shared),
            vec![Tick::Elapsed, Tick::UntilStop],
            Body::default(),
            Body::default(),
            Some(Arc::clone(&slot)),
        );
        svc.autostart = false;
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let (sender, signals, run) = spawn_lane_run(
            vec![gated_lane_holder(&shared, &gate, &slot), svc],
            reporter,
        );

        shared.wait_for_entry("enter holder/run");
        assert_eq!(
            awaited(
                &sender,
                ServiceControl::Start {
                    name: "svc".into(),
                    recipe: None,
                },
                &StopToken::new()
            ),
            LifecycleOutcome::Completed,
            "`svc` never armed against the held lane"
        );

        // `svc` really is parked behind the holder's run — and it has announced that,
        // with **no** run bracket open yet: the wait is not a run.
        wait_for(&events, "queued:svc:heavy");
        assert!(
            !events
                .lock()
                .unwrap()
                .iter()
                .any(|e| e.starts_with("run_started:svc")),
            "a run was bracketed around the wait: {:?}",
            events.lock().unwrap()
        );

        gate.open();
        wait_for(&events, "run_ok:svc");
        signals.release();
        assert_eq!(join_within(run, RUN_DEADLINE), Shutdown::Graceful);

        let seen = events.lock().unwrap().clone();
        let bracket: Vec<&String> = seen
            .iter()
            .filter(|e| {
                (e.starts_with("run_") || e.starts_with("queued:") || e.starts_with("step:"))
                    && e.contains(":svc")
            })
            .collect();
        assert_eq!(
            bracket,
            vec![
                &"queued:svc:heavy".to_owned(),
                &"run_started:svc".to_owned(),
                &"run_ok:svc".to_owned(),
            ],
            "the wait must be announced before the run bracket, and no crumb after it: \
             {seen:?}"
        );
    }

    #[test]
    fn a_queued_runs_span_excludes_the_wait() {
        // The engine-measured run duration is the **body's**, not body + wait, the first
        // of the two costs a wait inside the span would add. `svc` is parked behind `holder`'s
        // gated run for a measurable stretch; once released, its own body is a
        // `LaneRunner`'s 20 ms. A span that still bracketed the wait would report the
        // whole wait, so the two are orders of magnitude apart and the assertion needs no
        // tight timing.
        const PARKED: Duration = Duration::from_millis(300);

        /// `run_ok`'s engine-measured elapsed, **per service** — `RunSpanRecorder` is
        /// service-blind, and here the whole point is telling the waiter's span from the
        /// holder's.
        #[derive(Default)]
        struct LaneSpans(Mutex<Vec<(String, Duration)>>);

        impl LaneSpans {
            fn of(&self, service: &str) -> Option<Duration> {
                self.0
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|(name, _)| name == service)
                    .map(|(_, elapsed)| *elapsed)
            }
        }

        impl Reporter for LaneSpans {
            fn service_armed(&self, _service: &str) {}
            fn service_paused(&self, _service: &str, _paused: bool) {}
            fn service_stopping(&self, _service: &str) {}
            fn run_started(&self, _service: &str) {}
            fn step_entered(&self, _service: &str, _breadcrumb: &str) {}
            fn run_ok(&self, service: &str, elapsed: Duration) {
                self.0.lock().unwrap().push((service.to_owned(), elapsed));
            }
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

        let shared = LaneLog::default();
        let slot = QueueSlot::new("heavy");
        let gate = Arc::new(Gate::default());
        let mut svc = lane_service(
            "svc",
            LaneRunner::new("svc", &shared),
            vec![Tick::Elapsed, Tick::UntilStop],
            Body::default(),
            Body::default(),
            Some(Arc::clone(&slot)),
        );
        // Boot-stopped and started only once the holder is observably inside its run, so
        // `svc` cannot win the lane first and make the assertion vacuous.
        svc.autostart = false;
        let spans = Arc::new(LaneSpans::default());
        let (sender, signals, run) = spawn_lane_run(
            vec![gated_lane_holder(&shared, &gate, &slot), svc],
            Arc::clone(&spans) as Arc<dyn Reporter>,
        );

        shared.wait_for_entry("enter holder/run");
        assert_eq!(
            awaited(
                &sender,
                ServiceControl::Start {
                    name: "svc".into(),
                    recipe: None,
                },
                &StopToken::new()
            ),
            LifecycleOutcome::Completed,
            "`svc` never armed against the held lane"
        );

        // Park `svc` on the lane for a stretch that dwarfs its own body…
        let waited = std::time::Instant::now();
        while slot.waiting() == 0 {
            assert!(
                waited.elapsed() < RUN_DEADLINE,
                "`svc` never parked on the held lane: {:?}",
                shared.entries()
            );
            thread::sleep(Duration::from_millis(2));
        }
        thread::sleep(PARKED);
        gate.open();
        // …then let both finish and read the span the reporter measured for it.
        shared.wait_for_entry("exit svc/run");
        signals.release();
        assert_eq!(join_within(run, RUN_DEADLINE), Shutdown::Graceful);

        let span = spans.of("svc").expect("`svc`'s run never completed");
        assert!(
            span < PARKED,
            "`svc`'s run span ({span:?}) still brackets its {PARKED:?} wait — it must \
             measure the body alone",
        );
    }

    #[test]
    fn a_drain_of_services_blocked_on_one_queue_completes_without_running_them() {
        // Two services are queued on a lane the test holds; the interrupt flips
        // their loops' `StopToken`, both abandon the wait, and the daemon drains within
        // the normal grace with no hang and no run body run — **without the lane ever
        // being released**. `cleanup` is deliberately non-empty on both, so the drain
        // also has to run two real lifecycle bodies against a lane it will never get
        // too: they do not wait for it, so the hold outlives the join.
        let shared = LaneLog::default();
        let slot = QueueSlot::new("heavy");
        let held = slot.hold();
        let services = vec![
            lane_service(
                "a",
                LaneRunner::new("a", &shared),
                vec![Tick::Elapsed, Tick::UntilStop],
                Body::default(),
                RecordingRunner::body("cleanup"),
                Some(Arc::clone(&slot)),
            ),
            lane_service(
                "b",
                LaneRunner::new("b", &shared),
                vec![Tick::Elapsed, Tick::UntilStop],
                Body::default(),
                RecordingRunner::body("cleanup"),
                Some(Arc::clone(&slot)),
            ),
        ];
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let supervisor = Supervisor::new(services).with_reporter(reporter);
        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(&sig_for_run, groups_for_run.as_ref(), &|_| {}));

        // Both runs announce their wait and then park on the lane the test holds.
        wait_for(&events, "queued:a:heavy");
        wait_for(&events, "queued:b:heavy");
        assert!(
            shared.entries().is_empty(),
            "a body ran while the lane was held: {:?}",
            shared.entries()
        );

        signals.release();
        // The lane is never freed: both `cleanup` bodies run anyway, and the daemon
        // drains with the hold still in place. The queued *runs* must bail on the
        // flipped token rather than wait for it.
        assert_eq!(
            join_within(run, RUN_DEADLINE),
            Shutdown::Graceful,
            "a queue-blocked daemon must drain"
        );
        let entries = shared.entries();
        assert!(
            entries.iter().all(|e| !e.ends_with("/run")),
            "a stop-cut run ran its body anyway: {entries:?}"
        );
        assert_eq!(
            entries
                .iter()
                .filter(|e| e.starts_with("enter") && e.ends_with("/cleanup"))
                .count(),
            2,
            "both queued services must still clean up: {entries:?}"
        );
        // The second cost the flip cancels: a run whose wait the stop cuts short never
        // reaches the reporter at all, so the shutdown logs **no** run for a run that
        // never ran — no `run_started`, no `run_ok`/`run_failed`. The front-end's
        // `runs` counter and `Last run` row are pure folds of exactly those two events,
        // so this is what "the counter does not move" *is*.
        let seen = events.lock().unwrap().clone();
        assert!(
            !seen.iter().any(|e| e.starts_with("run_")),
            "a stop-cut wait was still bracketed as a run: {seen:?}"
        );
        drop(held);
    }

    #[test]
    fn a_control_stop_abandons_a_queued_runs_wait_and_emits_no_run() {
        // The acting half, and the mechanism behind `[x] stop` staying offered on a
        // `Queued` card: a service parked at a held lane's door takes a control `Stop`,
        // which settles `Completed` **while the lane is still held** — so the stop cut
        // the wait rather than the lane freeing it — and the abandoned wait emits no run
        // event at all, so nothing bills a run that never happened.
        let shared = LaneLog::default();
        let slot = QueueSlot::new("heavy");
        let held = slot.hold();
        let svc = lane_service(
            "svc",
            LaneRunner::new("svc", &shared),
            vec![Tick::Elapsed, Tick::UntilStop],
            Body::default(),
            RecordingRunner::body("cleanup"),
            Some(Arc::clone(&slot)),
        );
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let (sender, signals, run) = spawn_lane_run(vec![svc], reporter);

        wait_for(&events, "queued:svc:heavy");
        let stop = StopToken::new();
        assert_eq!(
            awaited(&sender, ServiceControl::Stop("svc".into()), &stop),
            LifecycleOutcome::Completed,
            "the stop never settled while the run was parked on the lane"
        );
        // It really was the stop and not a freed lane: `held` is a live `QueueGuard` and
        // its `drop` is the lane's only release, so the lane cannot have come free here.

        signals.release();
        assert_eq!(join_within(run, RUN_DEADLINE), Shutdown::Graceful);
        let seen = events.lock().unwrap().clone();
        assert!(
            !seen.iter().any(|e| e.starts_with("run_")),
            "an abandoned wait was billed as a run: {seen:?}"
        );
        assert!(
            shared.entries().iter().all(|e| !e.ends_with("/run")),
            "the run body ran on a held lane: {:?}",
            shared.entries()
        );
        drop(held);
    }

    /// [`spawn_run`] with a caller-supplied `reporter`: the lane tests need one that
    /// records the run/queue vocabulary, where [`StoppingRecorder`] deliberately records
    /// only the drain edges. Returns the control sender, the interrupt gate, and the run
    /// handle — the control sender is what lets a test hold a service **boot-stopped** and
    /// start it only once a lane-mate is an observed fact inside its own run, rather than
    /// racing two autostarting services for the lane.
    fn spawn_lane_run(
        services: Vec<SupervisedService>,
        reporter: Arc<dyn Reporter>,
    ) -> (
        ControlSender,
        Arc<GatedSignals>,
        thread::JoinHandle<Shutdown>,
    ) {
        let (sender, inbox) = control_channel();
        let supervisor = Supervisor::new(services)
            .with_reporter(reporter)
            .with_control(Some(inbox));
        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let run =
            thread::spawn(move || supervisor.run(&sig_for_run, &MockProcessGroups::new(), &|_| {}));
        (sender, signals, run)
    }

    /// A lane-mate pinned **inside its run** by `gate`, holding `slot` until the test
    /// opens it — the production hold the lifecycle tests below assert against, as
    /// opposed to a hold the test thread takes itself.
    fn gated_lane_holder(
        shared: &LaneLog,
        gate: &Arc<Gate>,
        slot: &Arc<QueueSlot>,
    ) -> SupervisedService {
        lane_service(
            "holder",
            LaneRunner::new("holder", shared).gated(gate),
            vec![Tick::Elapsed, Tick::UntilStop],
            Body::default(),
            Body::default(),
            Some(Arc::clone(slot)),
        )
    }

    #[test]
    fn a_cleanup_runs_on_a_held_lane_when_init_faults_and_when_the_drive_returns_clean() {
        // Two of the three ways `run_service_lifecycle` reaches its single `cleanup`
        // call: a faulted `init` (which skips the drive entirely) and a drive loop that
        // returned cleanly on the drain. The lane is held by the test thread from before
        // boot and never released, so both `cleanup`s run against a lane they cannot get.
        //
        // Neither service scripts a run: with the lane held for the whole run a run
        // would bail on the flipped token and never reach the inner runner, so scripting
        // one would only add a leg that passes vacuously.
        let slot = QueueSlot::new("heavy");
        let held = slot.hold();
        let bad_init = RecordingRunner::faulting_on("init");
        let bad_init_log = bad_init.log();
        let clean = RecordingRunner::new();
        let clean_log = clean.log();
        let services = vec![
            queued_service(
                "bad_init",
                Arc::new(bad_init),
                vec![Tick::UntilStop],
                RecordingRunner::body("init"),
                RecordingRunner::body("cleanup"),
                Some(Arc::clone(&slot)),
            ),
            queued_service(
                "clean",
                Arc::new(clean),
                vec![Tick::UntilStop],
                RecordingRunner::body("init"),
                RecordingRunner::body("cleanup"),
                Some(Arc::clone(&slot)),
            ),
        ];
        let (_sender, events, signals, run) = spawn_run(services);

        // The faulted-`init` leg, and it lands before any interrupt: `init` faults,
        // the drive is skipped, and `cleanup` runs at once on the held lane.
        let deadline = std::time::Instant::now() + RUN_DEADLINE;
        while *bad_init_log.lock().unwrap() != ["init".to_owned(), "cleanup".to_owned()] {
            assert!(
                std::time::Instant::now() < deadline,
                "the faulted `init`'s cleanup never ran on the held lane: {:?}",
                bad_init_log.lock().unwrap()
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            !events.lock().unwrap().iter().any(|e| e == "armed:bad_init"),
            "a service whose `init` faulted must not arm: {:?}",
            events.lock().unwrap()
        );
        assert_eq!(slot.waiting(), 0, "a lifecycle body queued on the lane");

        // The clean-return leg: `clean` armed, parked in its drive loop, and returns on
        // the drain — with the lane still held.
        wait_for(&events, "armed:clean");
        signals.release();
        assert_eq!(join_within(run, RUN_DEADLINE), Shutdown::Graceful);
        assert_eq!(
            *clean_log.lock().unwrap(),
            vec!["init".to_owned(), "cleanup".to_owned()],
            "a clean drive return must still clean up on a held lane"
        );
        drop(held);
    }

    // ---- a reload's restart waits for the run in flight ---------------------------

    #[test]
    fn a_run_at_a_full_lanes_door_holds_nothing_and_a_run_in_progress_holds_until_it_returns() {
        // The runner stack as `build_retained` wires a queued service: the lane outside the
        // reporting bracket, which holds the latch. A run parked at the door has not entered
        // the bracket, so a retire then winds at once; once the run is inside, the retire
        // waits for it to return.
        let in_flight = Arc::new(InFlight::new(ReportHandle::noop()));
        let gated = GatedRunner::new();
        let entered = gated.entered_signal();
        let gate = gated.gate();
        let reporting = ReportingRunner::new(
            Arc::new(gated),
            ReportHandle::noop(),
            stdio_sink(),
            ControlHandle::noop(),
            "svc".into(),
            None,
            TraceHandle::noop(),
            false,
        )
        .with_in_flight(Arc::clone(&in_flight));
        let slot = QueueSlot::new("heavy");
        let queued = QueuedRunner::new(
            Arc::new(reporting),
            Lane::from(Arc::clone(&slot)),
            ReportHandle::noop(),
        );
        let held = slot.hold();
        thread::scope(|scope| {
            let run = scope.spawn(|| queued.run_once_facts(&base()));
            let deadline = std::time::Instant::now() + RUN_DEADLINE;
            while slot.waiting() == 0 {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the run never reached the lane's door"
                );
                thread::sleep(Duration::from_millis(5));
            }
            let probe = StopToken::new();
            assert_eq!(
                in_flight.retire(&probe),
                Retire::Now,
                "a run waiting at the lane's door holds nothing"
            );
            // The probe wound the latch; reset it as a re-arm would, so the run may enter.
            in_flight.arm();
            drop(held);
            wait_flag(&entered, "entered");
            let probe = StopToken::new();
            assert_eq!(
                in_flight.retire(&probe),
                Retire::AfterRun,
                "a run in progress holds the latch"
            );
            assert!(!probe.is_stopped(), "the retire waits for the run");
            set_flag(&gate);
            run.join().unwrap();
            assert!(probe.is_stopped(), "the run's return dropped the last hold");
        });
    }

    /// A [`GatedRunner`] that also records, as its run returns, whether the run's own stop
    /// was wound by then: `run: live` for a run a reload's restart let finish untouched,
    /// `run: wound down` for one a stop cut.
    struct EndLevelRunner {
        gated: GatedRunner,
        ends: Arc<Mutex<Vec<String>>>,
    }

    impl StepsRunner for EndLevelRunner {
        fn run_once(&self, base: &RunContext) -> Signal {
            let signal = self.gated.run_once(base);
            let level = if base.stop.is_stopped() {
                "wound down"
            } else {
                "live"
            };
            lock(&self.ends).push(format!("run: {level}"));
            signal
        }

        fn run_body(&self, base: &RunContext, body: &Body) -> Signal {
            self.gated.run_body(base, body)
        }
    }

    /// One service pinned mid-run on its old recipe, with a reload's
    /// [`Adopt`](ServiceControl::Adopt) of a `manual` recipe over `next` already waiting on
    /// that run.
    struct WaitingRestart {
        sender: ControlSender,
        events: Arc<Mutex<Vec<String>>>,
        signals: Arc<GatedSignals>,
        run: thread::JoinHandle<Shutdown>,
        /// Opens the old recipe's run.
        gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
        /// The stop the old recipe's run reads.
        loop_stop: StopToken,
        /// What [`EndLevelRunner`] saw as each old run returned.
        ends: Arc<Mutex<Vec<String>>>,
        /// The new recipe's runner.
        next: Arc<CountingRunner>,
    }

    /// Boots one gated service, waits for its run to be in flight, and adopts a new recipe
    /// onto it: the adopt completes, `restart_after_run` is announced, and the run's token
    /// is untouched.
    fn waiting_restart() -> WaitingRestart {
        let gated = GatedRunner::new();
        let entered = gated.entered_signal();
        let gate = gated.gate();
        let published = gated.loop_stop();
        let ends = Arc::new(Mutex::new(Vec::new()));
        let mut old = gated_service("svc", GatedRunner::new());
        old.runner = Arc::new(EndLevelRunner {
            gated,
            ends: Arc::clone(&ends),
        });
        let reporter = Arc::new(RecordingReporter::new().recording_stopping());
        let events = reporter.events();
        let (sender, signals, run) = spawn_lane_run(vec![old], reporter);
        wait_flag(&entered, "entered");
        let loop_stop = lock(&published)
            .clone()
            .expect("the run published its stop");
        let next = Arc::new(CountingRunner::new());
        let stop = StopToken::new();
        assert_eq!(
            awaited(
                &sender,
                ServiceControl::Adopt {
                    name: "svc".into(),
                    recipe: Box::new(manual_service("svc", &next)),
                },
                &stop,
            ),
            LifecycleOutcome::Completed,
            "the restart is under way"
        );
        assert_eq!(
            count_of(&events, "restart_after_run:svc"),
            1,
            "a run is in flight, so the restart waits for it"
        );
        assert!(!loop_stop.is_stopped(), "the run in flight keeps its token");
        WaitingRestart {
            sender,
            events,
            signals,
            run,
            gate,
            loop_stop,
            ends,
            next,
        }
    }

    /// A reload's restart of `svc` onto a `manual` recipe over `next`, awaited.
    fn adopt(sender: &ControlSender, next: &Arc<CountingRunner>) -> LifecycleOutcome {
        awaited(
            sender,
            ServiceControl::Adopt {
                name: "svc".into(),
                recipe: Box::new(manual_service("svc", next)),
            },
            &StopToken::new(),
        )
    }

    /// Runs `svc` once through its live gate, then waits for `next` to count it.
    fn run_next(sender: &ControlSender, next: &CountingRunner) {
        assert_eq!(
            awaited(
                sender,
                ServiceControl::Run { name: "svc".into() },
                &StopToken::new()
            ),
            LifecycleOutcome::Completed,
            "the re-armed service is running"
        );
        wait_for_runs(next, 1);
    }

    #[test]
    fn a_reload_restart_of_an_idle_service_restarts_it_at_once_on_the_new_recipe() {
        let reporter = Arc::new(RecordingReporter::new().recording_stopping());
        let events = reporter.events();
        let (sender, signals, run) =
            spawn_lane_run(vec![service("svc", vec![Tick::UntilStop])], reporter);
        wait_for(&events, "armed:svc");
        let next = Arc::new(CountingRunner::new());
        assert_eq!(adopt(&sender, &next), LifecycleOutcome::Completed);
        wait_for_count(&events, "armed:svc", 2);
        assert_eq!(
            count_of(&events, "stopping:svc"),
            1,
            "an idle service winds at once, announced as a restart is"
        );
        assert_eq!(
            count_of(&events, "restart_after_run:svc"),
            0,
            "nothing was in flight"
        );
        assert_eq!(
            count_of(&events, "paused:svc:true"),
            0,
            "a restart never parks"
        );
        run_next(&sender, &next);

        signals.release();
        assert_eq!(join_within(run, RUN_DEADLINE), Shutdown::Graceful);
    }

    #[test]
    fn a_reload_restart_lets_the_run_in_flight_finish_on_its_old_recipe() {
        let rig = waiting_restart();
        dispatched(&rig.sender);
        assert_eq!(
            count_of(&rig.events, "stopping:svc"),
            0,
            "nothing winds while the run holds"
        );
        assert_eq!(count_of(&rig.events, "armed:svc"), 1, "and nothing re-arms");

        set_flag(&rig.gate);
        wait_for_count(&rig.events, "armed:svc", 2);
        assert_eq!(
            *lock(&rig.ends),
            ["run: live"],
            "the run ended on its old recipe with its token untouched"
        );
        assert_eq!(
            count_of(&rig.events, "stopping:svc"),
            1,
            "the run's end announced the restart's stop, once"
        );
        assert_eq!(
            count_of(&rig.events, "paused:svc:true"),
            0,
            "a restart never parks"
        );
        run_next(&rig.sender, &rig.next);

        rig.signals.release();
        assert_eq!(join_within(rig.run, RUN_DEADLINE), Shutdown::Graceful);
        assert_eq!(*lock(&rig.ends), ["run: live"], "the old recipe ran once");
    }

    #[test]
    fn a_reload_restart_of_a_service_at_a_full_lanes_door_restarts_it_at_once() {
        let shared = LaneLog::default();
        let slot = QueueSlot::new("heavy");
        let held = slot.hold();
        let svc = lane_service(
            "svc",
            LaneRunner::new("svc", &shared),
            vec![Tick::Elapsed, Tick::UntilStop],
            Body::default(),
            Body::default(),
            Some(Arc::clone(&slot)),
        );
        let reporter = Arc::new(RecordingReporter::new().recording_stopping());
        let events = reporter.events();
        let (sender, signals, run) = spawn_lane_run(vec![svc], reporter);
        wait_for(&events, "queued:svc:heavy");

        let next = Arc::new(CountingRunner::new());
        assert_eq!(adopt(&sender, &next), LifecycleOutcome::Completed);
        wait_for_count(&events, "armed:svc", 2);
        assert_eq!(
            count_of(&events, "stopping:svc"),
            1,
            "a run at the door claimed nothing, so the restart winds at once"
        );
        assert_eq!(count_of(&events, "restart_after_run:svc"), 0);
        // Read before the new recipe's own run, which reports `run_` events.
        let seen = events.lock().unwrap().clone();
        assert!(
            !seen.iter().any(|e| e.starts_with("run_")),
            "the run waiting at the door never started: {seen:?}"
        );
        run_next(&sender, &next);

        signals.release();
        assert_eq!(join_within(run, RUN_DEADLINE), Shutdown::Graceful);
        assert!(
            shared.entries().iter().all(|e| !e.ends_with("/run")),
            "the old recipe's run body ran: {:?}",
            shared.entries()
        );
        drop(held);
    }

    #[test]
    fn a_stop_or_a_quit_on_a_waiting_restart_winds_the_run_now_and_parks_it() {
        // A stop.
        let rig = waiting_restart();
        let stop = StopToken::new();
        let stopping = pending(&rig.sender, ServiceControl::Stop("svc".into()), &stop);
        assert!(
            await_stop_flip(&rig.loop_stop),
            "the stop winds the run now"
        );
        dispatched(&rig.sender);
        assert_eq!(
            count_of(&rig.events, "stopping:svc"),
            1,
            "the cut announces the stop"
        );
        set_flag(&rig.gate);
        assert_eq!(settle(stopping, &stop), LifecycleOutcome::Completed);
        wait_for(&rig.events, "paused:svc:true");
        assert_eq!(*lock(&rig.ends), ["run: wound down"]);
        dispatched(&rig.sender);
        assert_eq!(
            count_of(&rig.events, "stopping:svc"),
            1,
            "the run's end announced nothing more"
        );
        assert_eq!(count_of(&rig.events, "armed:svc"), 1, "it never re-armed");
        rig.signals.release();
        assert_eq!(join_within(rig.run, RUN_DEADLINE), Shutdown::Graceful);
        assert_eq!(rig.next.runs(), 0, "the staged recipe never ran");

        // A quit.
        let rig = waiting_restart();
        rig.signals.release();
        assert!(
            await_stop_flip(&rig.loop_stop),
            "the quit winds the run now"
        );
        set_flag(&rig.gate);
        assert_eq!(join_within(rig.run, RUN_DEADLINE), Shutdown::Graceful);
        assert_eq!(*lock(&rig.ends), ["run: wound down"]);
        assert_eq!(count_of(&rig.events, "stopping:svc"), 1, "announced once");
        assert_eq!(count_of(&rig.events, "armed:svc"), 1, "it never re-armed");
        assert_eq!(count_of(&rig.events, "paused:svc:true"), 1, "it parked");
        assert_eq!(rig.next.runs(), 0, "the staged recipe never ran");
    }

    #[test]
    fn an_operator_restart_on_a_waiting_restart_winds_the_run_now_and_re_arms() {
        let rig = waiting_restart();
        let stop = StopToken::new();
        let restart = pending(
            &rig.sender,
            ServiceControl::Restart { name: "svc".into() },
            &stop,
        );
        assert!(
            await_stop_flip(&rig.loop_stop),
            "the operator's restart does not wait for the run"
        );
        set_flag(&rig.gate);
        assert_eq!(settle(restart, &stop), LifecycleOutcome::Completed);
        wait_for_count(&rig.events, "armed:svc", 2);
        assert_eq!(*lock(&rig.ends), ["run: wound down"]);
        assert_eq!(count_of(&rig.events, "stopping:svc"), 1, "announced once");
        assert_eq!(
            count_of(&rig.events, "paused:svc:true"),
            0,
            "it never parked"
        );
        run_next(&rig.sender, &rig.next);

        rig.signals.release();
        assert_eq!(join_within(rig.run, RUN_DEADLINE), Shutdown::Graceful);
    }

    #[test]
    fn an_orphan_on_a_waiting_restart_lets_the_run_end_and_parks_it() {
        let rig = waiting_restart();
        rig.sender.send(ServiceControl::Orphan("svc".into()));
        dispatched(&rig.sender);
        assert!(
            !rig.loop_stop.is_stopped(),
            "the orphan mark does not cut the run"
        );
        set_flag(&rig.gate);
        wait_for(&rig.events, "paused:svc:true");
        assert_eq!(*lock(&rig.ends), ["run: live"]);
        assert_eq!(
            count_of(&rig.events, "stopping:svc"),
            1,
            "the run's end announced the stop"
        );
        assert_eq!(count_of(&rig.events, "armed:svc"), 1, "it never re-armed");

        rig.signals.release();
        assert_eq!(join_within(rig.run, RUN_DEADLINE), Shutdown::Graceful);
        assert_eq!(rig.next.runs(), 0, "the staged recipe never ran");
    }

    #[test]
    fn a_force_on_a_waiting_restart_announces_no_stop_after_the_abandon() {
        let rig = waiting_restart();
        assert_eq!(
            awaited(
                &rig.sender,
                ServiceControl::Force("svc".into()),
                &StopToken::new()
            ),
            LifecycleOutcome::Completed,
        );
        assert!(rig.loop_stop.is_cancelled(), "the force cancels the run");
        set_flag(&rig.gate);
        // The leaked thread joins and the reclaim parks the service.
        wait_for(&rig.events, "paused:svc:true");
        let seen = rig.events.lock().unwrap().clone();
        assert!(
            seen.iter().any(|e| e.starts_with("abandoned:svc:")),
            "the force announced its abandon: {seen:?}"
        );
        assert_eq!(
            count_of(&rig.events, "stopping:svc"),
            0,
            "the cut was silent and the run's end announced nothing: {seen:?}"
        );

        rig.signals.release();
        assert_eq!(join_within(rig.run, RUN_DEADLINE), Shutdown::Graceful);
    }
}
