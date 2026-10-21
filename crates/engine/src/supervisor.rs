//! The service supervisor and the shutdown state machine (ADR-0005 decision 4).
//!
//! The supervisor spawns one OS thread per service, each running its trigger's
//! loop, and owns the shutdown machine driven by a [`SignalSource`]:
//!
//! ```text
//! Running ──1st interrupt──▶ Graceful ──2nd interrupt──▶ Forced
//! ```
//!
//! - **Graceful** (1st interrupt of either [`Interrupt`] kind): tell the user and
//!   stop the services in run-time bands, slowest first ([`crate::quit`]): each band
//!   is a batch of ordinary per-service stops — wind the loop down (waking any
//!   [`Clock::wait`]), start no new work, run `on_stop`, join the thread — and the
//!   next band begins once every service in this one has settled. A service in a
//!   later band keeps working until then. A wind-down does not cancel: the run in
//!   flight runs to its end, post-run hooks included. It does **not** kill children.
//! - **Forced** (2nd [`Interrupt::Signal`] during the drain): call
//!   [`ProcessGroups::kill_all`] so no child outlives the parent, then report
//!   the exit-130 **intent** as [`Shutdown::Forced`]. The engine never calls
//!   `process::exit` itself — staying pure and testable — the binary maps the
//!   outcome to the exit code (slice B).

use std::collections::HashMap;
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;

use afkd_lang::{fold_name, instance_family};

use crate::active_runs::ActiveRuns;
use crate::clock::Clock;
use crate::context::RunContext;
use crate::control::{
    control_channel, AckSender, AckWaiter, ControlHandle, ControlRequest, ControlScope,
    ControlSender, LifecycleOutcome, ServiceControl, QUIT_REFUSAL,
};
use crate::duejournal::DueJournal;
use crate::interrupt::{Interrupt, SignalSource};
use crate::log::{stdio_sink, LogSink, LogStream};
use crate::process::ProcessGroups;
use crate::queue::{Lane, QueuedRunner};
use crate::quit::{family_key, typical, Member, NoRunTimes, QuitOrder, RunTimes};
use crate::report::{NoopReporter, ReportHandle, Reporter};
use crate::signal::Signal;
use crate::step::{Body, RunFacts, StepsRunner};
use crate::sync::StopToken;
use crate::trace::TraceHandle;
use crate::trigger::{DriveOutcome, Trigger};

/// One service the supervisor drives: a trigger loop, the runner it runs, the
/// clock it waits on, and the once-per-lifetime `init`/`cleanup` bodies the
/// supervisor brackets the drive with (ADR-0012 §2/§4). The parts are `Send`
/// because each runs on its own thread.
///
/// `Clone` (ADR-0028): every field is `Arc`/`String`/`Vec`/`Clone` ([`RunContext`]
/// and [`Body`] are both `Clone`), so the wiring can keep a recipe map and clone one
/// to send as a [`ServiceControl::Insert`](crate::control::ServiceControl::Insert) /
/// [`Start`](crate::control::ServiceControl::Start) recipe for a cold reload.
#[derive(Clone)]
pub struct SupervisedService {
    /// A label for the service (used to name its thread).
    pub name: String,
    /// Whether the service is armed and running **at process boot** (ADR-0043). This
    /// is the boot-only arming decision, consumed once in [`arm_all`]: `true` (today's
    /// behaviour) arms the service Running; `false` seeds it in the parked `Stopped`
    /// state with its trigger un-armed, so `init` does **not** run at boot. It is
    /// deliberately **not** carried onto [`RetainedSpec`] — a control `Start` always
    /// arms regardless (ADR-0026), so the spec needs no memory of it.
    pub autostart: bool,
    /// Whether the **first** faulted run of the drive body stops the service. `false`
    /// (today's behaviour) reports the fault and runs on; `true` enqueues a
    /// [`ServiceControl::Stop`] for this service the moment a run faults, parking it
    /// `Stopped` by the same route `afkd_stop self` takes. Unlike [`Self::autostart`]
    /// it is **not** boot-only: it rides the retained [`ReportingRunner`], so a
    /// fault-stopped service that is re-armed still carries the policy.
    pub stop_on_error: bool,
    /// Whether the service keeps every run's record on disk (`keep_runs always`, the
    /// default) rather than only its failures. A graceful quit reads it to choose where
    /// the service's typical run time comes from (ADR-0026's 2026-10-07 amendment): the
    /// median of its recorded runs, or — for a service whose records are only failures —
    /// its last run in memory.
    pub keeps_runs: bool,
    /// The trigger owning when this service runs. Held behind an `Arc` so the
    /// supervisor can **retain** it and re-arm the service on a fresh thread after
    /// a control `Stop`/`Start` (ADR-0026): a re-arm reuses the same recipe rather
    /// than rebuilding it. `Send + Sync` because a fresh re-arm thread shares it.
    pub trigger: Arc<dyn Trigger + Send + Sync>,
    /// The step runner the trigger runs each cycle. `Sync` so a fan-out trigger can
    /// share it across the background unit threads it fans `run_once` out onto.
    /// The same runner runs `init`/`cleanup` via [`StepsRunner::run_body`], so
    /// the lifecycle bodies reuse the interpreter wholesale (ADR-0012 §4). Held
    /// behind an `Arc` so the retained spec can re-arm onto a fresh thread (ADR-0026).
    pub runner: Arc<dyn StepsRunner + Send + Sync>,
    /// The clock the trigger waits on. `Arc` (not `Box`) so the retained spec can
    /// re-arm onto a fresh thread (ADR-0026); `Sync` for the shared re-arm.
    pub clock: Arc<dyn Clock + Send + Sync>,
    /// The service's `init` body: run once **before** the trigger arms. An empty
    /// body (the default) is an immediate success that gates nothing — exactly
    /// today's service (ADR-0012 §2/§5).
    pub init: Body,
    /// The service's `cleanup` body: run once on **every** exit path — clean
    /// drain, faulted drive, and faulted/partial `init` (ADR-0012 §5). An empty
    /// body (the default) is a no-op.
    pub cleanup: Body,
    /// The base context the `init`/`cleanup` runs derive their per-run context
    /// from (working dir + scratch root), built by the wiring the same way the
    /// trigger's base is. The runner stamps the service sandbox onto it (§7); the
    /// supervisor stamps this loop's [`StopToken`] before each lifecycle run so
    /// `cleanup`'s waits return early on a drain (ADR-0009 §8 / ADR-0012 §6).
    pub lifecycle_base: RunContext,
    /// `doctor` walks the constructed graph reading this field generically — no
    /// `Worker` supertrait and no per-kind match. The supervisor itself ignores it
    /// (readiness is a `doctor`-only concern, never a run-time one).
    pub host_requirements: Vec<crate::readiness::HostRequirement>,
    /// Where this service's `init`/`cleanup`-fault diagnostics go (ADR-0027). The
    /// default [`StdioSink`](crate::log::StdioSink) (via
    /// [`SupervisedService::stdio_sink`]) `eprintln!`-equivalents them to the console;
    /// the interactive wiring installs this service's capturing sink so a fault line
    /// never corrupts the alternate screen. Per-service so the supervisor routes each
    /// fault to the right service's scrollback without parsing the `[name]` prefix.
    pub sink: Arc<dyn LogSink>,
    /// The service's trace observer handle (ADR-0068), stamped onto every run/lifecycle
    /// context by [`ReportingRunner::stamp`] beside the report handle. The default
    /// zero-cost [`TraceHandle::noop`] (via [`SupervisedService::noop_trace`]) observes
    /// nothing; the run wiring installs a per-service handle over a `JsonlTraceSink` so a
    /// run's node tree is written to `trace.jsonl`. Per-service so each run's nodes are
    /// allocated from one monotonic id source.
    pub trace: TraceHandle,
    /// The cross-service mutual-exclusion lane this service runs its **runs** through
    /// (`queue NAME`), or `None` when it names none — byte-for-byte today's service.
    /// `init`/`cleanup` are not gated on it: the lane serializes jobs, so a service on a
    /// held lane arms as fast as an unqueued one and a `Restart` never waits for it.
    /// **Already resolved** by the wiring: the engine is handed the lane, never a name,
    /// so it neither knows nor resolves queue names. The [`Lane`]'s slot is shared with
    /// every other service on the same lane (and with the next generation across a cold
    /// reload), which is what makes the exclusion hold; the level it carries beside the
    /// slot is this service's own, and decides who the lane goes to next when several
    /// runs are waiting.
    pub queue: Option<Lane>,
}

impl SupervisedService {
    /// The default fault sink — the console [`StdioSink`](crate::log::StdioSink) — for
    /// constructing a [`SupervisedService`] whose faults print as before (headless
    /// `run` and every existing test). The interactive wiring overrides it with a
    /// per-service capturing sink.
    pub fn stdio_sink() -> Arc<dyn LogSink> {
        stdio_sink()
    }

    /// The default no-op trace handle — for constructing a [`SupervisedService`] whose
    /// runs observe no trace (headless `run` without the run-log wiring, and every
    /// existing test). The run wiring overrides it with a per-service handle over a
    /// `JsonlTraceSink`.
    pub fn noop_trace() -> TraceHandle {
        TraceHandle::noop()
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

/// A [`StepsRunner`] decorator that stamps the service's per-run seams — its
/// [`ReportHandle`], its [`ControlHandle`], its identity, and its log sink — onto the
/// per-run/per-body context, and emits the run-boundary events (ADR-0024).
///
/// It is the **single injection point** putting them into both the run
/// context ([`run_once`](StepsRunner::run_once)) and the lifecycle-body context
/// ([`run_body`](StepsRunner::run_body)), so breadcrumbs flow for `on_trigger`,
/// `init`, and `cleanup` alike, and a fan-out trigger's per-`run_once` calls each
/// get correct run events for free. This is why the control handle is stamped *here*
/// and not onto the retained spec's `lifecycle_base` (ADR-0052 §5/§6): that base feeds
/// only `init`/`cleanup`, while a `self` step's primary home is `on_trigger`, whose
/// context the **trigger** owns. With the [`NoopReporter`] default every
/// stamp/emit is zero-cost and the inner [`Signal`] is forwarded **unchanged**, so
/// the wrap is transparent to every existing supervisor test.
pub struct ReportingRunner {
    inner: Arc<dyn StepsRunner + Send + Sync>,
    handle: ReportHandle,
    /// The service's log sink (ADR-0027), stamped onto the per-run/per-body context's
    /// [`log`](RunContext::log) field beside the report handle. So a per-run diagnostic
    /// the interpreter emits through `ctx.log` (e.g. the skill-prepare warnings) routes
    /// into the service's scrollback under a capturing sink, never the alternate screen.
    /// The default console sink keeps those diagnostics on stderr, as printable cells.
    sink: Arc<dyn LogSink>,
    /// The write-side control handle (ADR-0052 §5): the supervisor's **own** sender, so a
    /// lifecycle step reaches `dispatch_control` under headless `run` and `run -i` alike.
    control: ControlHandle,
    /// The service's name, stamped as [`RunContext::service`] so a step can resolve `self`
    /// (ADR-0052 §6). The same name `handle` is bound to.
    service: String,
    /// The service's trace observer handle (ADR-0068), stamped onto the per-run/per-body
    /// context's [`trace`](RunContext::trace) field beside the report handle, so the
    /// interpreter opens/closes one node per instrumented step. The no-op default
    /// observes nothing; the run wiring installs a per-service handle over a
    /// `JsonlTraceSink`.
    trace: TraceHandle,
    /// The service's `stop_on_error` policy: when set, the first faulted run enqueues
    /// a [`ServiceControl::Stop`] for [`Self::service`] through [`Self::control`]. The
    /// flag rides *this* wrapper rather than the drive loops because every run of every
    /// trigger kind — interval/watch/webhook via [`StepsRunner::run_once`], a provider
    /// fan-out via [`StepsRunner::run_once_facts`] — funnels through the one run
    /// bracket below. `init`/`cleanup` go through [`StepsRunner::run_body`], which has
    /// no fault arm, so the policy is `run`-only by construction.
    stop_on_error: bool,
}

impl ReportingRunner {
    /// Wrap `inner`, binding `handle` (the service's report handle), `sink` (the
    /// service's log sink), `control` (the supervisor's control handle), and `service`
    /// (its name) onto every run. `inner` is shared (`Arc`) so the retained spec can
    /// re-arm it onto a fresh thread after a control `Stop`/`Start` (ADR-0026).
    pub fn new(
        inner: Arc<dyn StepsRunner + Send + Sync>,
        handle: ReportHandle,
        sink: Arc<dyn LogSink>,
        control: ControlHandle,
        service: String,
        trace: TraceHandle,
        stop_on_error: bool,
    ) -> Self {
        Self {
            inner,
            handle,
            sink,
            control,
            service,
            trace,
            stop_on_error,
        }
    }

    /// Derive the per-run context from `base` by stamping every service-bound seam onto
    /// it. Shared by [`run_once`](StepsRunner::run_once) and
    /// [`run_body`](StepsRunner::run_body) so the two injection sites cannot drift.
    fn stamp(&self, base: &RunContext) -> RunContext {
        base.clone()
            .with_report(self.handle.clone())
            .with_trace(self.trace.clone())
            .with_log(Arc::clone(&self.sink))
            .with_control(self.control.clone())
            .with_service(self.service.clone())
    }
}

impl StepsRunner for ReportingRunner {
    fn run_once(&self, base: &RunContext) -> Signal {
        // The bare-signal entry (interval/webhook triggers) funnels through the one
        // run bracket in `run_once_facts` and drops the aggregate it does not want.
        self.run_once_facts(base).outcome
    }

    fn run_once_facts(&self, base: &RunContext) -> RunFacts {
        // A run boundary: stamp the service's seams, announce the run, delegate, then
        // map the resulting outcome to run_ok/run_failed — returning the facts with
        // the authoritative span stamped in. Every run — vendor (via this method) or
        // interval/webhook (via `run_once`) — funnels through this one bracket, so the
        // completion event is emitted exactly once.
        let base = self.stamp(base);
        self.handle.run_started();
        // Bracket the run body with a plain wall-clock span: this is the
        // authoritative engine-measured duration the completion event carries as
        // data (ADR-0024). A raw `Instant` (not the engine `Clock` seam) is used —
        // the runner holds no `Clock`, the measurement is engine-internal, and the
        // value never crosses into the deterministic model fold.
        let started = std::time::Instant::now();
        let facts = self.inner.run_once_facts(&base);
        let elapsed = started.elapsed();
        match &facts.outcome {
            Signal::Fault(reason) => {
                self.handle.run_failed(reason, elapsed);
                if self.stop_on_error {
                    // The same route `afkd_stop self` takes (ADR-0052 §6): enqueue,
                    // never re-enter. The supervisor flips this service's `StopToken`,
                    // the drive loop observes it at its next boundary, and `cleanup`
                    // runs on the way out — the in-flight run is never cut short. A
                    // `Stop` for an already-stopping service is a dispatch no-op, so a
                    // fan-out that faults twice before the loop drains does no harm.
                    fault_line(
                        self.sink.as_ref(),
                        &self.service,
                        &format!("stopped after a faulted run: {reason}"),
                    );
                    self.control
                        .send(ServiceControl::Stop(self.service.clone()));
                }
            }
            Signal::Proceed | Signal::Break => self.handle.run_ok(elapsed),
        }
        // Stamp the one authoritative run span onto the inner runner's
        // cost/turns/tokens aggregate (the inner leaves `duration` at ZERO).
        facts.with_duration(elapsed)
    }

    fn run_body(&self, base: &RunContext, body: &Body) -> Signal {
        // `init`/`cleanup` are not runs: stamp the same seams so breadcrumbs, per-body
        // diagnostics, and lifecycle commands inside them still flow, but emit no
        // run-boundary events.
        let base = self.stamp(base);
        self.inner.run_body(&base, body)
    }
}

/// The **retained recipe** for one service (ADR-0026): the parts the supervisor
/// holds onto so a stopped service can be **re-armed** rather than rebuilt. This is
/// the load-bearing structural change — the supervisor keeps the recipe, not just
/// the running thread.
///
/// Everything here is shared (`Arc`) so [`arm`](RetainedSpec::arm) can spawn a fresh
/// thread, with a fresh [`StopToken`], that drives the *same* trigger/runner/clock as
/// the first boot — `Start` is symmetric with first arm (it re-runs `init`).
struct RetainedSpec {
    name: String,
    /// [`SupervisedService::keeps_runs`], kept for the quit's run-time lookup.
    keeps_runs: bool,
    trigger: Arc<dyn Trigger + Send + Sync>,
    /// The runner, already wrapped in the [`ReportingRunner`] decorator so
    /// every (re-)arm routes runs/lifecycle bodies through the observer — and, when
    /// the service names a `queue`, in the [`QueuedRunner`] **outside** that, so a run
    /// takes the lane before the observer brackets it.
    runner: Arc<dyn StepsRunner + Send + Sync>,
    clock: Arc<dyn Clock + Send + Sync>,
    init: Body,
    cleanup: Body,
    lifecycle_base: RunContext,
    report: ReportHandle,
    /// Where this service's `init`/`cleanup`-fault diagnostics go (ADR-0027). The
    /// default [`StdioSink`](crate::log::StdioSink) `eprintln!`s them to the console
    /// exactly as before (headless `run`); the interactive front-end installs a
    /// capturing sink so a fault line never corrupts the alternate screen. Shared
    /// (`Arc`) so every (re-)arm of this service routes faults the same way.
    sink: Arc<dyn LogSink>,
    /// The supervisor's **own** control sender (ADR-0052 §5) — the same channel the
    /// [`ReportingRunner`]'s [`ControlHandle`] wraps. Retained (like `report`/`sink`) so
    /// every (re-)arm's thread can post its terminal
    /// [`Crashed`](ServiceControl::Crashed) notice back to the dispatch when its `init`
    /// faults, whatever arm it is.
    control: ControlSender,
}

impl RetainedSpec {
    /// Arm (or re-arm) the service on a **fresh thread** with a **fresh
    /// [`StopToken`]**: run `init`, drive the trigger, run `cleanup` — the full
    /// ADR-0012 lifecycle bracket. Returns the join handle and the fresh stop the
    /// supervisor flips to drain this one service. Used both for first boot and for
    /// a control `Start` (the two are symmetric — both re-run `init`).
    fn arm(self: &Arc<Self>) -> (thread::JoinHandle<()>, StopToken) {
        let stop = StopToken::new();
        let thread_stop = stop.clone();
        let spec = Arc::clone(self);
        let handle = thread::Builder::new()
            .name(spec.name.clone())
            .spawn(move || {
                // The ADR-0012 §2/§4 lifecycle bracket on the service's own thread:
                // `init` once, then — only if it succeeded — drive the trigger, then
                // always `cleanup`, run through the *same* runner that runs
                // `on_trigger` (`run_body`). The `Trigger`/drive seam is untouched.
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
                )
            })
            // Spawning a handful of supervision threads not succeeding is
            // unrecoverable; surface it as a panic that preserves the io::Error.
            // (`expect` is denied crate-wide, so `panic!` carries the error instead.)
            .unwrap_or_else(|e| panic!("failed to spawn service thread: {e}"));
        (handle, stop)
    }
}

/// One retained service's live control state (ADR-0026): armed on a thread, draining
/// toward a control `Stop` (its `StopToken` flipped, its join off-loaded to a joiner
/// thread), or fully stopped (parked; its thread already joined). The control dispatch
/// reads/transitions this.
///
/// `Stopping` is the load-bearing transitional state for the **off-loaded** control
/// `Stop` (P0-A): a `Stop` flips the token and hands the join to a short-lived joiner
/// thread so the select loop is **never** blocked on `handle.join()`. The loop stays in
/// `rx.recv()`, so a global interrupt still escalates promptly even while a service is
/// `Stopping`. The joiner sends [`Event::Stopped`] back when the join completes, which
/// transitions `Stopping → Stopped` and emits `service_paused(true)` *then*.
///
/// `Restarting` is its [`Restart`](ServiceControl::Restart) twin (ADR-0052 §5): the same
/// in-flight stop, differing only in what the `Stopped` edge does — re-arm rather than
/// park. Modelled as a **state**, not a side `HashSet<String>` of pending restarts,
/// because [`Service`] exists precisely to keep the one name-keyed table the single
/// source of truth (the m6 hazard below).
enum ServiceState {
    /// Armed: driving on `handle`, drained by flipping `stop`.
    Running {
        stop: StopToken,
        handle: thread::JoinHandle<()>,
    },
    /// A control `Stop` is in flight: its token is wound down and a joiner thread owns
    /// the join; the loop is not blocked on it. `service_paused(true)` is deferred until the
    /// joiner reports back via [`Event::Stopped`]. A `Start` arriving while `Stopping`
    /// is rejected (it re-arms only from a fully `Stopped` state) — the safe option,
    /// since the old thread's `cleanup` has not yet finished.
    ///
    /// `acks` are the waiters parked on this stop (ADR-0052 §5a), resolved `Completed` on
    /// the terminal edge — after the thread and its `cleanup` finished. A `Vec`, not one
    /// slot: two services can each write `afkd_stop db { wait true }`, and a second `Stop`
    /// landing here **joins** the first rather than answering `NoOp` (its question is not
    /// yet answered).
    ///
    /// A cooperative stop is **unbounded**: the state persists until the thread's own join
    /// lands, however long the run takes (an agent run has no upper bound). The supervisor
    /// enforces no join deadline — abandoning a live thread and lying `Stopped` is strictly
    /// worse than waiting (ADR-0026). The only stop bound in the system is `TimeoutStopSec`
    /// in the systemd unit, and that governs an *external* stop only.
    ///
    /// `stop` is the token that stop wound down — not cancelled, so the run in flight
    /// runs to its end — kept so a [`Force`](ServiceControl::Force) can cancel it.
    Stopping {
        acks: Vec<AckSender>,
        stop: StopToken,
    },
    /// A control `Restart` is in flight: exactly as `Stopping` — the token is wound down
    /// (and kept for an abandon) and a joiner owns the join — except that the terminal
    /// [`Event::Stopped`] **re-arms** the service instead of parking it. Like `Stopping` it holds no handle (the joiner
    /// took it), and rejects a racing `Start`. A `Stop` landing here cancels the pending
    /// re-arm (last writer wins, and parking is the safe outcome) and resolves these
    /// `acks` `Superseded`; a drain landing here downgrades it to `Stopping` the same way,
    /// so a shutdown never spawns a fresh service thread. A second `Restart` **joins**
    /// these `acks` (its terminal state is the same re-arm). Like `Stopping`, it is
    /// unbounded — the re-arm waits for the in-flight stop's join however long it takes.
    Restarting {
        acks: Vec<AckSender>,
        stop: StopToken,
    },
    /// This arm's thread **crashed on `init`** and announced itself via
    /// [`Crashed`](ServiceControl::Crashed): its join is off-loaded to a joiner exactly as
    /// `Stopping`'s is, and the terminal [`Event::Stopped`] parks the service `Stopped`
    /// while **re-announcing** the carried `reason` as `service_crashed` — not
    /// `service_paused(true)`, which would fold the card's alarm (and `afkd status`) to a
    /// plain `stopped`. The re-announcement is the settle's state edge: a `Start` that
    /// raced the crash window (refused, silently, while the entry was still `Running` and
    /// the crashed thread was in its `cleanup`) would otherwise leave the front-end's
    /// optimistic `Starting` badge stranded with no event to fold it. Holds no `acks`:
    /// nothing *requests* this state (the thread announces it, and the notice carries no
    /// completion handle). Its token is never flipped — the thread is already exiting on
    /// its own — so an init-fault `cleanup` runs uninterrupted, as it always has. An
    /// operator `Stop` landing here is a no-op that emits the idempotent
    /// `service_paused(true)`, folding the alarm to `stopped`: that erasure is what the
    /// operator asked for, so it is left alone.
    Crashing { reason: String },
    /// Stopped via control: the thread has been joined; re-`Start` re-arms it.
    Stopped,
    /// **Force-abandoned** ([`Force`](ServiceControl::Force)): the operator gave up on a
    /// stop that would not complete, so the supervisor stopped waiting on the thread's join
    /// and force-settled the service here **now**. The thread is **leaked** — it keeps
    /// running detached (with whatever socket/fd/children it holds) until the daemon exits;
    /// this state holds no handle to it. **Poisoned**: a re-`Start` is refused (the `Start`
    /// guard admits only `Stopped`), because a zombie poller may still hold the trigger's
    /// board claim and arming a second thread on the same service is a correctness hazard.
    /// The poison is the *thread's* liveness and lasts exactly as long: the joiner spawned
    /// at `Stop`/`Restart` dispatch survives the abandon (neither `Stopping` nor this state
    /// holds the handle), so when the leaked thread finally exits its late
    /// [`Event::Stopped`] is **reclaimed** by [`finish_stop`] — the service parks `Stopped`
    /// with a `service_paused(true)`, un-poisoning every carrier, and `[s]`/`[r]` re-arm it
    /// with no daemon restart (ADR-0026's force-abandon amendment).
    Abandoned,
}

/// The poison message a force-abandoned service carries (Decision 1): honest about the
/// leak, about when it lifts (the abandoned thread's own join), and about the real cure —
/// bounding the trigger I/O, not the force key. Rendered by the front-end as the `Crashed`
/// reason on a poisoned card, and pointed at by the `[s]`/`[r]` re-arm gates the front-end
/// suppresses while the thread runs.
pub(crate) const FORCE_ABANDON_REASON: &str =
    "force-stopped; thread abandoned — it reclaims once the thread finishes (the fix is bounding the trigger I/O)";

/// One supervised service the run loop owns: its retained recipe (so a stopped service
/// is **re-armed**, not rebuilt) paired with its live control [`ServiceState`]. Folding
/// the recipe and the state into one entry removes the keep-two-name-keyed-maps-in-sync
/// hazard (m6): a single `HashMap<String, Service>` is the one source of truth.
struct Service {
    /// afkd parked this service itself, so its durable due record (`catch_up`) must be
    /// forgotten once its thread has **joined** — the dispatch-time clear can be undone by
    /// the drive loop's post-run re-anchor (a `Stop` landing while a run is in flight
    /// returns into `IntervalTrigger`'s unconditional `set_due_in`, which lands *after* the
    /// clear and before the loop notices the flipped token). Set by the [`Stop`
    /// ](ServiceControl::Stop) arms that leave a live thread behind, consumed by
    /// [`finish_stop`], reset by [`rearm`], and **never** set by a drain — which is what
    /// keeps a graceful shutdown clearing nothing by construction.
    forget_due_on_settle: bool,
    /// The generation the armed thread is **actually driving** — and therefore the
    /// [`RunGate`](crate::run::RunGate) its drive loop is parked on. Never swapped
    /// under a live thread, so a [`Run`](ServiceControl::Run) can only ever address the
    /// gate someone is waiting on.
    spec: Arc<RetainedSpec>,
    /// The next recipe, built and parked **beside** the live one by a
    /// [`Restage`](ServiceControl::Restage) (ADR-0028 cold reload) rather than over it.
    /// Inert until the next [`rearm`] consumes it — that arm is the single adoption
    /// point, so a staged recipe's `init` never runs before the operator's `Restart`.
    staged: Option<Arc<RetainedSpec>>,
    state: ServiceState,
}

/// Spawns and supervises a set of [`SupervisedService`]s.
pub struct Supervisor {
    services: Vec<SupervisedService>,
    /// The observer every service's runner and lifecycle is decorated with
    /// (ADR-0024). Defaults to a zero-cost [`NoopReporter`] — so [`Supervisor::new`]
    /// is unchanged and every existing test routes through the decorator
    /// transparently — and is set by [`Supervisor::with_reporter`] when a front-end
    /// (the `afkd-tui` dashboard) attaches. `dyn Reporter` already carries
    /// `Send + Sync` (its supertraits), so the shared `Arc` is thread-safe.
    reporter: Arc<dyn Reporter>,
    /// The control receiver **the front-end** drives per-service start/stop through
    /// (ADR-0026) — the write-side mirror of `reporter`. `None` (the default) means no
    /// front-end channel attached, so the headless `run` path never dispatches a
    /// dashboard command. A plain `Option<Receiver>` rather than a Null-Object
    /// wrapper: the channel is matched once at run start, never on a hot path.
    ///
    /// It is **not** the only producer: [`run`](Supervisor::run) mints a second,
    /// always-present channel of its own whose [`ControlHandle`] it seeds onto every
    /// service's run context, so a lifecycle step reaches the same dispatch headless
    /// (ADR-0052 §5). Both receivers get their own forwarder thread; headless therefore
    /// parks one extra forwarder, through which every lifecycle step dispatches.
    control: Option<mpsc::Receiver<ControlRequest>>,
    /// The service → active-run-token registry the Force arm reads to SIGKILL a
    /// wedged service's in-flight child group (ADR-0026). Defaults to an empty
    /// registry — so [`Supervisor::new`] and every test are unchanged — and is set
    /// to the **shared** `Arc` the run path writes (minted by `build_first`) via
    /// [`Supervisor::with_active_runs`]. The two must be the *same* object: the
    /// runners register a run's token into it, and Force resolves the token here.
    active_runs: Arc<ActiveRuns>,
    /// The durable next-due journal (`catch_up`) the **stop edge** clears through, set
    /// by [`Supervisor::with_due_journal`] to the journal the run path installed. The
    /// supervisor never writes a due instant — the triggers do — it only forgets one, so
    /// a service afkd parked (an operator stop, a `stop_on_error` park, an init crash, a
    /// retired pool copy, an `autostart no` seed) starts a fresh period when it is started
    /// again, while afkd merely not running leaves every record standing. `None` (the
    /// default) makes every clear a no-op.
    due: Option<Arc<dyn DueJournal>>,
    /// Where a graceful quit reads the run times it orders the services by
    /// ([`crate::quit`]), set by [`Supervisor::with_run_times`]. The [`NoRunTimes`]
    /// default knows none, so a quit stops every service in one band, at once.
    run_times: Arc<dyn RunTimes>,
}

/// The one event the `run` select loop blocks on: an interrupt (the shutdown
/// machine), a control command (per-service start/stop), or a service finishing its
/// stop. Interrupt and control arrive on **independent** forwarder threads, so neither
/// path can block the other (ADR-0026).
enum Event {
    /// An interrupt from the [`SignalSource`] (the shutdown machine's input), and its
    /// kind: either begins the quit, and only a second [`Interrupt::Signal`] forces it.
    Interrupt(Interrupt),
    /// A per-service start/stop command from the front-end (ADR-0026), or from a
    /// lifecycle step — the latter optionally carrying the completion handle a
    /// `wait true` blocks on (ADR-0052 §5a).
    Control(ControlRequest),
    /// One service's off-loaded joiner thread finished joining that service's thread.
    /// Posted in two cases, both keyed by name: a control-`Stop`'s joiner (P0-A), where
    /// the loop transitions `Stopping → Stopped` and reports `service_paused(true)`
    /// *then*; and the graceful drain's per-service joiner (ADR-0026 quit frame), where
    /// the drain settles that one card and finishes once every drained service has
    /// reported. Either way the report fires only after the thread (and its `cleanup`)
    /// has finished — never before the join completes.
    Stopped(String),
    /// The terminal of a **vacuous** drain — one with no still-`Running` service to fan
    /// out, so no per-service [`Stopped`](Event::Stopped) will ever arrive to complete it
    /// (every service was already `Stopping`/`Stopped`, or there were none). Posted by a
    /// spawned barrier so the drain loop still ends gracefully *and* a racing second
    /// interrupt can still escalate to `kill_all` — force-quit stays reachable even when
    /// the only services left are draining via detached control-`Stop` joiners (P0-A).
    Drained,
}

impl Supervisor {
    /// Build a supervisor over `services`, observed by the zero-cost no-op reporter
    /// (the default) and with no control channel attached. Unchanged from before the
    /// observer/control seams existed.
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

    /// Attach `reporter` as the observer every service is decorated with
    /// (ADR-0024). One shared observer fans out across every service thread.
    pub fn with_reporter(mut self, reporter: Arc<dyn Reporter>) -> Self {
        self.reporter = reporter;
        self
    }

    /// Attach the control receiver the front-end drives per-service start/stop
    /// through (ADR-0026) — the write-side mirror of `with_reporter`. With `None`
    /// attached no front-end command ever reaches the dispatch; the supervisor's own
    /// internal channel (ADR-0052 §5) is unaffected either way.
    pub fn with_control(mut self, control: Option<mpsc::Receiver<ControlRequest>>) -> Self {
        self.control = control;
        self
    }

    /// Attach the **shared** service → active-run-token registry the run path
    /// writes (ADR-0026), so the Force arm can resolve a wedged service's in-flight
    /// run token(s) and SIGKILL the child group. Must be the same `Arc` handed to
    /// every [`ServiceRunner`] (minted once by `build_first`); with the default
    /// empty registry Force finds no token and abandons the thread as before.
    pub fn with_active_runs(mut self, active_runs: Arc<ActiveRuns>) -> Self {
        self.active_runs = active_runs;
        self
    }

    /// Attach the durable next-due journal (`catch_up`) the stop edge clears through —
    /// the **same** journal the trigger factories bound their `DueTracker`s to. The
    /// supervisor clears a record wherever *afkd itself* parked a service (`Stop`,
    /// `Remove`, the init-crash park, an `autostart no` seed), so its next `Start` anchors
    /// a fresh period; a daemon-wide drain dispatches no control at all and so leaves every
    /// record standing, which is what makes "afkd was down" the only thing that catches up.
    /// With no journal attached every clear is a no-op.
    pub fn with_due_journal(mut self, due: Option<Arc<dyn DueJournal>>) -> Self {
        self.due = due;
        self
    }

    /// Attach the run times a graceful quit orders the services by (ADR-0026's
    /// 2026-10-07 amendment): the daemon's run records and its in-memory last run per
    /// service. Read once, at the quit.
    pub fn with_run_times(mut self, run_times: Arc<dyn RunTimes>) -> Self {
        self.run_times = run_times;
        self
    }

    /// Run every service until shutdown, returning the shutdown outcome.
    ///
    /// The main loop **selects** over `{ interrupt, control, per-service stop }` (ADR-0026):
    /// per-service start/stop commands dispatch while the run is live; the first
    /// interrupt begins the drain, which stops the services band by band (ADR-0026's
    /// 2026-10-07 amendment); a second [`Interrupt::Signal`] during the drain escalates
    /// to a forced shutdown. `notify` delivers the user-facing graceful-shutdown message
    /// and the drain's daemon-log lines — each band it begins, each control it refuses
    /// (the binary writes them to stderr; tests capture them), keeping the engine free of
    /// direct I/O.
    pub fn run(
        self,
        signals: Arc<dyn SignalSource + Send + Sync>,
        groups: &dyn ProcessGroups,
        notify: &dyn Fn(&str),
    ) -> Shutdown {
        // The single select channel. The interrupt forwarder, both control forwarders, and
        // each off-loaded joiner (per-service control-`Stop` and per-service drain) all
        // send `Event`s onto it; the main loop blocks on it.
        let (tx, rx) = mpsc::channel::<Event>();

        // The supervisor's **own** control channel (ADR-0052 §5): its sender is seeded
        // into every service's run context, so a lifecycle step enqueues onto the very
        // channel `dispatch_control` drains — under `run` and `run -i` alike. It is
        // minted here rather than taken from the front-end because a `Sender` cannot be
        // recovered from a `Receiver`, and the ADR is explicit that channel ownership must
        // not sit with the front-end. `self_tx` lives for the whole run and is threaded
        // into `build_retained`, so a reload-inserted service is seeded like a boot-armed
        // one; when `run` returns, it and every clone on a retained spec drop, the internal
        // forwarder's `recv` errs, and that thread exits.
        let (self_tx, self_rx) = control_channel();

        // Build the one source-of-truth service table and arm each service on its own
        // thread. The recipe is retained (not consumed) so a stopped service is
        // re-armed (§retain).
        let due = self.due.as_deref();
        let mut services = arm_all(self.services, &self.reporter, &self_tx, due);

        spawn_forwarders(&tx, &signals, self.control, self_rx);

        // The run is a **two-phase** sequence: Phase 1 (running) → Phase 2 (drain), which
        // ends the run. `services` is owned here; `rx`/`tx` are shared by reference.
        //
        // Phase 1 — Running: dispatch control (including off-loaded `Stop`s) until the
        // first interrupt arrives. The reporter is threaded through so a recipe-carrying
        // `Insert`/`Start` can build a retained spec the same way `arm_all` does.
        if run_until_interrupt(
            &rx,
            &tx,
            &mut services,
            &self.reporter,
            &self_tx,
            groups,
            &self.active_runs,
            due,
        )
        .is_none()
        {
            // Every sender gone without an interrupt (cannot happen while a forwarder
            // holds a sender): treat as a completed drain.
            return Shutdown::Graceful;
        }

        notify(
            "Interrupt received: stopping after current work. \
             Press interrupt again to force quit.",
        );
        // Announce the drain on the observer seam, once, at this single edge every
        // interrupt (SIGINT/SIGTERM/`systemctl stop`/`afkd_quit`) crosses — so an attached
        // `afkd top` reads `Quitting` for every drain, not only the `afkd_quit` one. The
        // vacuous "all senders gone" path above returns before here, so it never fires.
        self.reporter.draining();

        // Phase 2 — Drain: stop the services band by band and race the joins against a
        // second interrupt. Either way it ends the run — `Graceful` when every service
        // settles, `Forced` when a second interrupt escalates to `kill_all`. The drain
        // serves some controls, so it takes everything the dispatch does.
        drain_or_force(
            &rx,
            &tx,
            &mut services,
            &self.reporter,
            &self_tx,
            groups,
            &self.active_runs,
            self.run_times.as_ref(),
            notify,
            due,
        )
    }
}

/// Build the run's single service table. Each [`SupervisedService`] becomes
/// a [`Service`] — its retained recipe paired with its live [`ServiceState`] — so the
/// run loop owns one source of truth. An `autostart` service is armed Running on its
/// own thread (today's path); an `autostart false` service is seeded parked `Stopped`,
/// un-armed, its trigger never running until a manual `Start` (ADR-0043) — and, like every
/// other service afkd parks itself, seeded with **no** durable due record (`catch_up`), so
/// that first `Start` anchors a fresh period rather than making a run up.
fn arm_all(
    services: Vec<SupervisedService>,
    reporter: &Arc<dyn Reporter>,
    control: &ControlSender,
    due: Option<&dyn DueJournal>,
) -> HashMap<String, Service> {
    let mut table: HashMap<String, Service> = HashMap::new();
    for service in services {
        let name = service.name.clone();
        // Read the boot-only arming decision before `build_retained` consumes the
        // recipe (ADR-0043); the retained spec does not carry it.
        let autostart = service.autostart;
        // Build the retained spec identically to a control `Insert`/`Start{recipe}`
        // (the one `build_retained` home, ADR-0028).
        let spec = build_retained(service, reporter, control);
        let state = if autostart {
            // Today's path: arm the trigger on its own thread (runs `init`, drives, then
            // `cleanup`).
            let (handle, stop) = spec.arm();
            ServiceState::Running { stop, handle }
        } else {
            // ADR-0043: seed the service parked `Stopped`, un-armed — structurally
            // identical to a reload-added `Insert`, so the trigger never arms and `init`
            // never runs at boot. Announce the parked state so an interactive
            // front-end settles the card `Starting → Stopped`; a no-op under the
            // headless `NoopReporter`.
            spec.report.service_paused(true);
            // Parked by afkd, not missed by it: forget any record a previous run left, so
            // the manual `Start` — however much later — starts the period over (the same
            // rule a hand-stopped service gets, `dispatch_control`'s `Stop` arm).
            clear_due(due, &spec.name);
            ServiceState::Stopped
        };
        table.insert(
            name,
            Service {
                forget_due_on_settle: false,
                spec,
                staged: None,
                state,
            },
        );
    }
    table
}

/// Forget `name`'s durable next-due record, if a journal is attached — the one shape
/// every "afkd parked this service itself" edge takes (`Stop`, `Remove`, the init-crash
/// park, an `autostart no` seed). A no-op without a journal, which is every `catch_up`-free
/// run and every test that does not wire one.
fn clear_due(due: Option<&dyn DueJournal>, name: &str) {
    if let Some(due) = due {
        due.clear(name);
    }
}

/// Wrap one [`SupervisedService`] recipe into a retained spec (ADR-0024/0028): bind
/// the shared observer to the service's name, wrap the runner once in the
/// [`ReportingRunner`] decorator (so each run/lifecycle body routes through the
/// observer *and* carries the supervisor's `control` handle plus the service's identity,
/// ADR-0052 §5/§6), and assemble the [`RetainedSpec`] the supervisor re-arms from. The
/// **single** home for spec construction, so first-boot ([`arm_all`]), a control
/// `Insert`, and a `Start{recipe:Some}` all build the spec the same way — a
/// reload-inserted service is seeded exactly like a boot-armed one.
fn build_retained(
    service: SupervisedService,
    reporter: &Arc<dyn Reporter>,
    control: &ControlSender,
) -> Arc<RetainedSpec> {
    let SupervisedService {
        name,
        // The boot-only arming decision is read in `arm_all` before this build; the
        // retained spec deliberately does not carry it (a `Start` always arms).
        autostart: _,
        stop_on_error,
        keeps_runs,
        trigger,
        runner,
        clock,
        init,
        cleanup,
        lifecycle_base,
        // `doctor`-only build-time data; the run-time supervisor ignores it.
        host_requirements: _,
        sink,
        trace,
        queue,
    } = service;
    // The service's report handle (ADR-0024): bind the shared observer to this
    // service's name. Wrap the runner once so each run/lifecycle body routes
    // through the observer; the wrapped runner is retained and reused across
    // re-arms. Transparent under the no-op default. Clone the sink: it is also
    // retained on the spec for the init/cleanup-fault path.
    let report = ReportHandle::new(Arc::clone(reporter), name.clone());
    let runner: Arc<dyn StepsRunner + Send + Sync> = Arc::new(ReportingRunner::new(
        runner,
        report.clone(),
        Arc::clone(&sink),
        ControlHandle::new(control.clone()),
        name.clone(),
        trace,
        stop_on_error,
    ));
    // The lane, when the service named one: gate every **run** on it (`init`/`cleanup`
    // pass through untouched), **outside** the reporter wrap above. That order is
    // load-bearing: the wait is announced before the run (`queue_waiting`, the
    // front-end's own `Queued` state), the run span therefore measures body time rather
    // than body + wait, and a wait the stop cuts short never reaches the reporter at all,
    // so no run bracket is emitted for a run that never ran. Sitting above the reporter,
    // the decorator carries its own `report` — the context it is handed has not been
    // stamped yet. A service naming no queue keeps byte-for-byte today's runner.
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
    })
}

/// Spawn the interrupt forwarder (always), the front-end control forwarder (only when a
/// channel is attached), and the supervisor's **internal** control forwarder (always),
/// each turning its source into one `Event` on `tx`. They run on **independent** threads,
/// so no path blocks another (ADR-0026), and both control sources land on the one
/// [`dispatch_control`] sink, whose per-state guards serialize every producer.
///
/// The interrupt forwarder is intentionally **detached** and harmless: there is
/// exactly one [`Supervisor::run`] per process (ADR-0025 removed interactive reload,
/// so no [`SignalSource`] is reused across runs), so it parks on `next_interrupt()`
/// until process exit. There is no cross-run shared-inbox to steal a later run's
/// wake-up — the single-run invariant is the real fix, so the forwarder needs no
/// cancellable signal source.
///
/// The two control forwarders exit on their own: each parks on `recv()`, which errs once
/// every sender has dropped — the front-end's when it drops its [`ControlSender`], the
/// internal one when `run` returns and the retained specs (with them, every cloned sender)
/// drop.
fn spawn_forwarders(
    tx: &mpsc::Sender<Event>,
    signals: &Arc<dyn SignalSource + Send + Sync>,
    control: Option<mpsc::Receiver<ControlRequest>>,
    internal: mpsc::Receiver<ControlRequest>,
) {
    // The interrupt forwarder: each interrupt the source delivers becomes one
    // `Event::Interrupt`, its kind passed through. Detached for the process's single run
    // (see above).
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

    // The front-end's control forwarder (only when a channel is attached). With none
    // attached no dashboard command can reach the dispatch.
    if let Some(rx_control) = control {
        spawn_control_forwarder(tx, rx_control, "supervisor-control");
    }

    // The supervisor's own control forwarder (ADR-0052 §5): the receiving end of the
    // channel whose sender every service's `RunContext` carries, so a lifecycle step's
    // command reaches the same dispatch with no front-end present.
    spawn_control_forwarder(tx, internal, "supervisor-control-internal");
}

/// Spawn one forwarder thread named `thread_name` turning every [`ControlRequest`] on
/// `control` into one [`Event::Control`] on `tx`, and exiting when either end closes.
///
/// A request the closed select channel hands back is dropped, so any ack it carried
/// resolves [`Undelivered`](LifecycleOutcome::Undelivered) rather than stranding its
/// waiter (ADR-0052 §5a).
fn spawn_control_forwarder(
    tx: &mpsc::Sender<Event>,
    control: mpsc::Receiver<ControlRequest>,
    thread_name: &str,
) {
    let control_tx = tx.clone();
    let _ = thread::Builder::new()
        .name(thread_name.to_string())
        .spawn(move || {
            while let Ok(request) = control.recv() {
                if control_tx.send(Event::Control(request)).is_err() {
                    return;
                }
            }
        });
}

/// Phase 1 — Running: dispatch control commands (and the off-loaded `Stop` joiner's
/// `Stopped` events) until the **first** interrupt arrives. Returns `Some(())` when an
/// interrupt broke the loop (proceed to drain), or `None` when every sender is gone
/// without an interrupt (treat as a completed drain). The loop stays continuously in
/// `rx.recv()`, so even while a service is `Stopping` an interrupt is processed
/// promptly (P0-A).
// One pass-through per collaborator the dispatch needs; bundling them into a context
// struct would churn every call site and the test helper for no behavioural gain.
#[allow(clippy::too_many_arguments)]
fn run_until_interrupt(
    rx: &mpsc::Receiver<Event>,
    tx: &mpsc::Sender<Event>,
    services: &mut HashMap<String, Service>,
    reporter: &Arc<dyn Reporter>,
    control: &ControlSender,
    groups: &dyn ProcessGroups,
    active_runs: &Arc<ActiveRuns>,
    due: Option<&dyn DueJournal>,
) -> Option<()> {
    loop {
        // Block indefinitely for the next event: a cooperative stop is unbounded, so an
        // in-flight `Stopping`/`Restarting` service settles exactly when its off-loaded
        // joiner posts `Event::Stopped`, however long the run takes (ADR-0026).
        match rx.recv() {
            Ok(Event::Control(request)) => {
                dispatch_control(
                    request,
                    services,
                    tx,
                    reporter,
                    control,
                    groups,
                    active_runs,
                    due,
                );
            }
            // An off-loaded control-`Stop`'s (or a resumed-from-abort drain's) join
            // completed: finish the transition — parking a `Stopping` service, re-arming a
            // `Restarting` one. Phase 1 tracks no count, so the settle return is ignored.
            Ok(Event::Stopped(name)) => {
                finish_stop(&name, services, due);
            }
            // The first interrupt, of either kind: move to draining.
            Ok(Event::Interrupt(_)) => return Some(()),
            // `Drained` only arises during the drain phase; ignore it defensively here.
            Ok(Event::Drained) => {}
            // Every sender gone without an interrupt: treat as a completed drain.
            Err(_) => return None,
        }
    }
}

/// Phase 2 — Drain: stop every still-running service **band by band**, slowest first
/// (ADR-0026's 2026-10-07 amendment, [`crate::quit`]), racing the joins against a second
/// interrupt and reporting each service's stop **per card** as its own thread joins
/// (ADR-0026 quit frame), not as one aggregate "all drained".
///
/// A quit may only change the order services stop in, never what they show, so:
///
/// 1. **Prelude.** A `Running` entry stays `Running` — it is ordered, not stopped yet. A
///    control-`Stop` already in flight (`Stopping`) or an init-crashed arm being joined
///    (`Crashing`) is adopted as it is: its dispatch-time joiner posts the terminal
///    [`Event::Stopped`] on this same channel, and its waiters settle `Completed` at their
///    own edge — the drain does not cancel a stop. A control-`Restart` in flight is
///    **downgraded** to `Stopping`, so its settle parks the service rather than re-arming
///    it, and its waiters resolve `Superseded` (ADR-0052 §5a). These are in no band, but
///    the drain waits for them.
/// 2. **Plan.** Every `Running` entry is ordered by its family's typical run time
///    ([`typical`] over `run_times`) and whether it keeps a detached process alive
///    ([`ProcessGroups::keeps_detached_alive`]), into the [`QuitOrder`]'s stages.
/// 3. **Stages.** [`advance`] begins the first stage: every member is stopped exactly as
///    a control `Stop` stops one service ([`begin_stop`]: wound down, never cancelled, so
///    the run in flight finishes; announced `stopping`; its join off-loaded to a
///    `supervisor-drain-{name}` joiner). Each join settles that card through
///    [`finish_stop`] — `Stopping → Stopped`, `service_paused(true)` **then**, after its
///    thread and `on_stop` have finished — and once every member of the stage has settled
///    the next stage begins. Meanwhile a service in a later stage keeps firing and
///    running with its real state and next run. The drain ends [`Shutdown::Graceful`]
///    once every stage has begun and every entry in the table has settled.
///
/// **Controls** are served or refused per stage while the quit is under way, and dropped
/// once it has stopped everything it will ([`quit_control`]).
///
/// **Vacuous completion**: when nothing is running or stopping at the quit no joiner will
/// ever post a `Stopped`, so a spawned barrier posts a terminal [`Event::Drained`] —
/// **through the channel, not a synchronous return** — so the loop still ends gracefully
/// *and* a racing second interrupt can still escalate to [`ProcessGroups::kill_all`]
/// (P0-A: force-quit stays reachable even when every service was already
/// `Stopping`/`Stopped`).
///
/// A second [`Interrupt::Signal`] during any stage escalates to `kill_all` — reachable
/// promptly because the loop is always back in `rx.recv()` (P0-A). A second
/// [`Interrupt::Request`] (another `daemon.quit()`, a second self-update) changes nothing:
/// the quit it asks for is under way. `rx`/`tx` are shared by reference.
///
/// `due` is threaded only so the settles below reach [`finish_stop`]'s park clear: a
/// control-`Stop` whose join lands inside the drain must still forget its record. The drain
/// itself raises `forget_due_on_settle` on nobody, so a shutdown clears **nothing** by
/// construction — only *afkd not running* earns a `catch_up` make-up, so a drain must leave
/// every record standing.
// The dispatch's pass-throughs plus the quit's own collaborators; bundling them into a
// context struct would churn every call site for no behavioural gain.
#[allow(clippy::too_many_arguments)]
fn drain_or_force(
    rx: &mpsc::Receiver<Event>,
    tx: &mpsc::Sender<Event>,
    services: &mut HashMap<String, Service>,
    reporter: &Arc<dyn Reporter>,
    control: &ControlSender,
    groups: &dyn ProcessGroups,
    active_runs: &Arc<ActiveRuns>,
    run_times: &dyn RunTimes,
    notify: &dyn Fn(&str),
    due: Option<&dyn DueJournal>,
) -> Shutdown {
    for service in services.values_mut() {
        // Only a pending restart changes here: the drain intent wins over it, so the
        // terminal `Stopped` parks the service instead of re-arming it — a shutdown never
        // spawns a fresh service thread it did not ask for.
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
        // Block indefinitely for the next event: a graceful drain is unbounded, waiting for
        // each in-flight service's join to land however long its run takes (ADR-0026). A
        // second interrupt still escalates promptly — the loop is always back in `rx.recv()`.
        match rx.recv() {
            // A service's thread joined — a stage member, an adopted stop, or a stop a
            // control served mid-quit: settle THIS card now via `finish_stop`, then begin
            // the next stage if this one is done. A `name` that no longer transitions is a
            // late/racing `Stopped`, which `finish_stop` ignores.
            Ok(Event::Stopped(name)) => {
                finish_stop(&name, services, due);
                if advance(&mut order, services, tx, notify) {
                    return Shutdown::Graceful;
                }
            }
            // The vacuous-drain barrier: nothing was left to stop, so finish gracefully.
            Ok(Event::Drained) => return Shutdown::Graceful,
            // A second OS interrupt won the race: forced shutdown.
            Ok(Event::Interrupt(Interrupt::Signal)) => {
                groups.kill_all();
                return Shutdown::Forced;
            }
            // A second graceful request asks for the quit already under way.
            Ok(Event::Interrupt(Interrupt::Request)) => {}
            // A control mid-quit: served, refused, or dropped by the stage it targets. A
            // served one can settle a stage (a `Force` abandoning its last member).
            Ok(Event::Control(request)) => {
                quit_control(
                    request,
                    &order,
                    services,
                    tx,
                    reporter,
                    control,
                    groups,
                    active_runs,
                    notify,
                    due,
                );
                if advance(&mut order, services, tx, notify) {
                    return Shutdown::Graceful;
                }
            }
            // Senders gone without a stop/interrupt message: treat as drained.
            Err(_) => return Shutdown::Graceful,
        }
    }
}

/// Order the quit (step 2 of [`drain_or_force`]): every `Running` entry, by its typical
/// run time and whether it keeps a detached process alive.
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

/// Whether `state` has settled for good: joined (`Stopped`) or given up on (`Abandoned`,
/// whose leaked thread the drain never waits for).
fn settled(state: &ServiceState) -> bool {
    matches!(state, ServiceState::Stopped | ServiceState::Abandoned)
}

/// Whether every member of the stage the quit is waiting on has settled — vacuously so
/// before the first stage.
fn stage_settled(order: &QuitOrder, services: &HashMap<String, Service>) -> bool {
    let Some(stage) = order.current() else {
        return true;
    };
    services
        .values()
        .filter(|service| stage.keys.contains(&family_key(&service.spec.name)))
        .all(|service| settled(&service.state))
}

/// Begin every stage whose predecessor has settled (step 3 of [`drain_or_force`]), and
/// answer whether the quit is over: every stage begun and every entry in the table
/// settled — the adopted stops included.
///
/// Beginning a stage writes its line to the daemon log through `notify` —
/// `quit: stopping <band> - <services>` — so the journal says what the quit is waiting
/// on, then stops each member that is still up: a `Running` one through [`begin_stop`], a
/// `Restarting` one (a restart served while its stage was pending) by downgrading it as
/// the prelude does. A member already stopping is waited for; a settled one needs nothing.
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
                    downgrade_restart(service);
                }
                prev => service.state = prev,
            }
        }
    }
    false
}

/// Downgrade a `Restarting` entry to `Stopping` for the quit: its in-flight stop's joiner
/// now parks the service instead of re-arming it. The downgrade cancels the pending
/// re-arm, so its waiters resolve `Superseded` (ADR-0052 §5a); the `Stopping` written in
/// its place starts with none and keeps the restart's token for an abandon. Emits no
/// `service_stopping()`: the restart announced its drain at its own token flip.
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

/// Serve, refuse or drop one control that arrived during the quit (ADR-0026's 2026-10-07
/// amendment). The target is resolved to its family, which shares one stage, so a
/// family-addressed request is decided for every member at once.
///
/// - Once every stage has begun and settled — only stops adopted at the quit are left —
///   every control is **dropped**, resolving its ack `Undelivered` (ADR-0052 §5a), as a
///   drain always has: an `on_stop` that stops another service cannot wedge the quit.
/// - `Start`, `Run` and `Restart` of a service whose stage has not begun are **served**:
///   it works as if no quit were pending. Of any other service — its stage has begun, or
///   it is in no stage because it was not running at the quit — they are **refused**:
///   they would start work the quit has stopped or is stopping.
/// - `Stop`, `Force`, `Crashed` and `Remove` are always served: none starts work, and none
///   can wedge the quit.
/// - `Insert` and `Restage` are refused: nothing a reload adds or restages belongs to a
///   stage, and the restart reads the config anyway.
///
/// A refusal answers the ack [`Refused`](LifecycleOutcome::Refused). With no ack to
/// answer, it writes the refusal on the target's own log sink when the target is known —
/// so the service's scrollback says why it did not start — and always writes a line to
/// the daemon log through `notify`, so it is never silent.
// The dispatch's pass-throughs plus the quit's own; see `drain_or_force`.
#[allow(clippy::too_many_arguments)]
fn quit_control(
    request: ControlRequest,
    order: &QuitOrder,
    services: &mut HashMap<String, Service>,
    tx: &mpsc::Sender<Event>,
    reporter: &Arc<dyn Reporter>,
    control: &ControlSender,
    groups: &dyn ProcessGroups,
    active_runs: &Arc<ActiveRuns>,
    notify: &dyn Fn(&str),
    due: Option<&dyn DueJournal>,
) {
    if order.begun_all() && stage_settled(order, services) {
        return;
    }
    let pending = |name: &str| order.pending(&family_key(name));
    let refused = match &request.command {
        ServiceControl::Start { name, .. } => (!pending(name)).then_some(("start", name)),
        ServiceControl::Run { name } => (!pending(name)).then_some(("run", name)),
        ServiceControl::Restart { name } => (!pending(name)).then_some(("restart", name)),
        ServiceControl::Insert(svc) => Some(("insert", &svc.name)),
        ServiceControl::Restage { name, .. } => Some(("restage", name)),
        ServiceControl::Stop(_)
        | ServiceControl::Force(_)
        | ServiceControl::Crashed { .. }
        | ServiceControl::Remove(_) => None,
    };
    let Some((verb, name)) = refused else {
        dispatch_control(
            request,
            services,
            tx,
            reporter,
            control,
            groups,
            active_runs,
            due,
        );
        return;
    };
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

/// Finish an off-loaded control-`Stop`/`Restart` **or** graceful-drain settle (P0-A /
/// ADR-0026 / ADR-0052 §5): its joiner thread reported the join complete via
/// [`Event::Stopped`], so take the terminal edge — the one place `Stopping` and
/// `Restarting` diverge:
///
/// - `Stopping → Stopped`, emitting the badge-driving `service_paused(true)` **now**,
///   after the thread (and its `cleanup`) has finished, never before.
/// - `Restarting → Running`, re-arming from the retained spec ([`rearm`]) — the
///   supervisor-side "re-arm on the `Stopped` edge" a headless lifecycle step needs, and
///   the reason a step cannot just send `Stop` then `Start` (the eager `Start` would land
///   while `Stopping` and be dropped).
///
/// Either edge then resolves the waiters parked on it `Completed` (ADR-0052 §5a) —
/// **after** that edge's own work, so `Completed` implies the park (or the re-arm) is done.
///
/// A third, **uncounted** edge settles a force-abandoned service: `Abandoned → Stopped`,
/// emitting the same `service_paused(true)` — the reclaim that lifts the poison once the
/// leaked thread's join finally lands (see [`ServiceState::Abandoned`]).
///
/// Every edge first consumes [`Service::forget_due_on_settle`]: a `Stop` that landed while
/// a run was in flight already cleared the durable due record at dispatch, but the drive
/// loop re-anchors it on the way out of that run — *after* the clear. The join is the one
/// point at which no further write can race, so the park's "forget this instant" is
/// honoured here rather than only at the dispatch. Taken before the state match, so a
/// force-abandoned service still forgets when its leaked thread finally exits.
///
/// Returns `true` iff it actually took one of the stop/restart/crash edges — a **real**
/// settle. A `Stopped` that races a global shutdown — the entry is gone, or is already
/// `Running`/`Stopped` — returns `false` and is ignored, as does the abandon reclaim. Both
/// loops ignore the return: the drain reads the settled table itself ([`advance`]). The
/// drain meets `Restarting` here only for a restart it served while that service's quit
/// stage was pending, which re-arms it as in Phase 1.
fn finish_stop(
    name: &str,
    services: &mut HashMap<String, Service>,
    due: Option<&dyn DueJournal>,
) -> bool {
    let Some(service) = services.get_mut(name) else {
        return false;
    };
    // The thread has joined, so its drive loop can no longer write: this is the one point
    // where "forget this service's due instant" is race-free.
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
            // `rearm` overwrites the `Stopped` placeholder with a fresh `Running`.
            rearm(service);
            resolve_acks(acks, LifecycleOutcome::Completed);
            true
        }
        // The init-crash park: the `Stopped` placeholder left by the `mem::replace` *is* the
        // parked state, and the edge that announces it is the crash itself, re-announced now
        // that the entry is genuinely re-startable — never `service_paused(true)`, which
        // would fold the card's `Crashed` alarm (and `afkd status`) to a plain `stopped`.
        // Re-announcing rather than staying silent is what keeps a `Start` that raced the
        // crash window — refused while the entry was still `Running`, emitting nothing —
        // from stranding the front-end's optimistic `Starting` badge: this edge folds it
        // back to `Crashed`, which is startable again. No acks to resolve (the notice never
        // carries one). `true`: a real settle.
        ServiceState::Crashing { reason } => {
            service.spec.report.service_crashed(&reason);
            true
        }
        // The force-abandon reclaim: the leaked thread finally joined, so the one hazard the
        // poison guards against — a zombie poller still holding the trigger's claim — is
        // over. The `Stopped` placeholder the `mem::replace` left *is* the parked state, and
        // `service_paused(true)` is the edge that announces it: the terminal-stop edge every
        // carrier of the poison bit (the host snapshot entry, the tui card, the headless
        // reload set) clears on. Holds no acks — the `Force` resolved them `Undelivered`.
        //
        // Returns **`false`**: the abandon already counted as settled, so this is a reclaim,
        // not a settle.
        ServiceState::Abandoned => {
            service.spec.report.service_paused(true);
            false
        }
        // A late/racing `Stopped`: nothing to transition — restore what was there.
        prev => {
            service.state = prev;
            false
        }
    }
}

/// Resolve one optional completion handle, if the request carried one (ADR-0052 §5a).
fn resolve_ack(ack: Option<AckSender>, outcome: LifecycleOutcome) {
    if let Some(ack) = ack {
        ack.resolve(outcome);
    }
}

/// Resolve every waiter parked on one terminal edge with the same `outcome` — the
/// co-waiters that joined an in-flight stop/restart all observe it together.
fn resolve_acks(acks: Vec<AckSender>, outcome: LifecycleOutcome) {
    for ack in acks {
        ack.resolve(outcome);
    }
}

/// Re-arm `service` from its retained spec: **adopt** a staged recipe if one is parked,
/// report the un-pause (the badge leaves `stop`), then spawn a fresh thread with a fresh
/// stop, which re-runs `init` and arms the trigger (emitting `service_armed` on a
/// successful init, ADR-0026).
///
/// Shared by the [`Start`](ServiceControl::Start) arm, a [`Restart`](ServiceControl::Restart)
/// landing on an already-`Stopped` service, and the `Restarting` settle in [`finish_stop`],
/// so all three arm identically. Note a `Restart` therefore emits `paused(false)` then
/// `armed` and **never** `paused(true)`: it never parks, so a front-end sees no stop flicker.
///
/// This is also the **one** ADR-0028 adoption point: a [`Restage`](ServiceControl::Restage)
/// only parks the new recipe in `staged`, so the live `spec` (and the gate its thread is
/// parked on) survives until an arm swaps it here — never before, which is what keeps a
/// staged recipe's `init` waiting for the operator's `Restart`.
fn rearm(service: &mut Service) {
    // An arm means no stop is in flight for this entry, so the park intent is void by
    // definition — the invariant made local, not a second mechanism.
    service.forget_due_on_settle = false;
    if let Some(next) = service.staged.take() {
        service.spec = next;
    }
    service.spec.report.service_paused(false);
    let (handle, stop) = service.spec.arm();
    service.state = ServiceState::Running { stop, handle };
}

/// Begin stopping one `Running` service and return its `Stopping` state — the one
/// per-service stop, shared by a control [`Stop`](ServiceControl::Stop) and each stage of
/// a graceful quit ([`advance`]), so a quit stops a service exactly as `afkd stop` does.
///
/// Wind down the service's token — never a cancel: the run in flight runs every
/// statement to its end and decides its own outcome, no further attempt, round, poll or
/// claim starts, the trigger's `drive` returns, and `cleanup` runs on the service thread
/// under the wound-down token (the lifecycle bracket), so `on_stop` runs in full. Only a
/// `Force` cancels it. The token flip is the real `Running → Stopping` transition, so it
/// is announced (`service_stopping`) at the flip, before the join is off-loaded, and the
/// badge shows for the whole stop window — the engine is the sole source on the DSL
/// path, and on the operator path it folds idempotently onto the client's optimistic
/// edge. Then the join is off-loaded to a joiner named `thread_name`, so the select loop
/// is never blocked on it; its `Event::Stopped` is what settles the card. `acks` are the
/// waiters that settle with it.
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

/// Off-load `handle`'s join to a short-lived thread named `thread_name` that posts
/// [`Event::Stopped(name)`] once the service thread (and its `cleanup`) has finished — so
/// the select loop is **never** blocked on `handle.join()` (P0-A). The one exit notifier,
/// shared by the control `Stop`/`Restart` dispatch arms and the graceful drain.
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

/// The five verbs a [`Family`](ControlScope::Family) request may fan out — the ones an
/// operator or a lifecycle step addresses **by name** (ADR-0047 decision #8).
///
/// Split from the name it carries because [`ServiceControl`] is not `Clone` (it holds
/// trait objects), so each member's command is rebuilt rather than copied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FanVerb {
    Start,
    Stop,
    Restart,
    Run,
    Force,
}

impl FanVerb {
    /// This verb's command for one family member.
    fn command(self, name: String) -> ServiceControl {
        match self {
            FanVerb::Start => ServiceControl::Start { name, recipe: None },
            FanVerb::Stop => ServiceControl::Stop(name),
            FanVerb::Restart => ServiceControl::Restart { name },
            FanVerb::Run => ServiceControl::Run { name },
            FanVerb::Force => ServiceControl::Force(name),
        }
    }
}

/// The verb and base name a `Family` request fans out over, or `None` for a command that
/// must **never** fan out however it was addressed.
///
/// Everything not in the five is engine-internal plumbing aimed at exactly one entry:
/// reconcile's `Insert`/`Remove`/`Restage` and its recipe-bearing `Start` each carry one
/// service's own recipe, and a `Crashed` notice names the one thread that raised it. A
/// `Family` request carrying one of those is a programming error — it is dispatched as a
/// [`One`](ControlScope::One) and left at that, since fanning a recipe across a family
/// would arm every copy onto one copy's spec.
fn fanned(command: &ServiceControl) -> Option<(FanVerb, &str)> {
    match command {
        ServiceControl::Start { name, recipe: None } => Some((FanVerb::Start, name)),
        ServiceControl::Stop(name) => Some((FanVerb::Stop, name)),
        ServiceControl::Restart { name } => Some((FanVerb::Restart, name)),
        ServiceControl::Run { name } => Some((FanVerb::Run, name)),
        ServiceControl::Force(name) => Some((FanVerb::Force, name)),
        _ => None,
    }
}

/// Fold the members' outcomes into the one the caller hears: the strongest thing that
/// happened anywhere in the family, ranked `Refused > Completed > Superseded >
/// Interrupted > Undelivered > NoOp`. An empty iterator is `NoOp` — nothing happened.
///
/// So a `wait true` `afkd_stop bosse` over four armed copies narrates `completed`, and one
/// over a family with nothing running narrates `no-op`, exactly as the same verb does for
/// a single service.
fn fold_outcomes(outcomes: impl Iterator<Item = LifecycleOutcome>) -> LifecycleOutcome {
    fn rank(outcome: LifecycleOutcome) -> u8 {
        match outcome {
            // A quit refuses a whole family at once (`quit_control` decides by the
            // family's stage before any fan-out), so a fold never mixes it with another
            // outcome; ranked first all the same, so a refusal is never hidden.
            LifecycleOutcome::Refused => 6,
            LifecycleOutcome::Completed => 5,
            LifecycleOutcome::Superseded => 4,
            LifecycleOutcome::Interrupted => 3,
            LifecycleOutcome::Undelivered => 2,
            LifecycleOutcome::NoOp => 1,
            // Unreachable: only a **bounded** wait mints a `TimedOut` (`AckWaiter::wait`),
            // and every member waits unbounded. Ranked below `NoOp` rather than
            // `unreachable!`d, which keeps the fold total and lets nothing else lose to it.
            LifecycleOutcome::TimedOut => 0,
        }
    }
    outcomes
        .max_by_key(|&outcome| rank(outcome))
        .unwrap_or(LifecycleOutcome::NoOp)
}

/// Dispatch `verb` once per family member, and — when the caller is waiting — fold the
/// members' acks into its one (ADR-0047 decision #8).
///
/// Each member goes through [`dispatch_control`] as an ordinary `One` request with its
/// **own** `AckSender`, so the existing parking machinery (the `acks` vec on
/// `Stopping`/`Restarting`) is reused unchanged and every arm's decision is byte for byte
/// the single-service one.
// The same pass-throughs `dispatch_control` takes, for the same reason.
#[allow(clippy::too_many_arguments)]
fn dispatch_family(
    verb: FanVerb,
    ack: Option<AckSender>,
    members: Vec<String>,
    services: &mut HashMap<String, Service>,
    tx: &mpsc::Sender<Event>,
    reporter: &Arc<dyn Reporter>,
    sender: &ControlSender,
    groups: &dyn ProcessGroups,
    active_runs: &Arc<ActiveRuns>,
    due: Option<&dyn DueJournal>,
) {
    // The fan-in waits on the **base's** retained clock — the injected `Clock` seam every
    // other supervisor wait rides — taken before the member dispatches so this signature
    // does not have to grow one. A missing entry is impossible (the members are the
    // table's own keys); answering `NoOp` below keeps the fn total rather than panicking.
    let clock = services.get(&members[0]).map(|s| Arc::clone(&s.spec.clock));
    let mut dispatch = |command, ack| {
        dispatch_control(
            ControlRequest {
                command,
                ack,
                scope: ControlScope::One,
            },
            services,
            tx,
            reporter,
            sender,
            groups,
            active_runs,
            due,
        );
    };
    // Fire and forget: nothing to fan back in, so this is the whole of it.
    let Some(ack) = ack else {
        for name in members {
            dispatch(verb.command(name), None);
        }
        return;
    };
    let Some(clock) = clock else {
        resolve_ack(Some(ack), LifecycleOutcome::NoOp);
        return;
    };
    // `AckWaiter::pair` parents each wake on a token, and the dispatch holds no global
    // stop, so mint one purely to parent them. It is never flipped: termination comes from
    // resolution alone, and that is total — every member's `AckSender` is either resolved
    // on a dispatch edge or dropped with the state that parked it, and its `Drop` fills
    // `Undelivered`.
    let token = StopToken::new();
    let base = members[0].clone();
    let mut waiters = Vec::with_capacity(members.len());
    for name in members {
        let (member_ack, waiter) = AckWaiter::pair(&token);
        waiters.push(waiter);
        dispatch(verb.command(name), Some(member_ack));
    }
    // Fold on a short-lived thread ([`spawn_join_notifier`]'s idiom): a member's ack parks
    // on its `Stopping`/`Restarting` state until the join lands, and the select loop must
    // never block on that. Each member is waited **unbounded** — the step's own `timeout`
    // is enforced by the caller's waiter in `interp`, so a fan-in outliving the step just
    // resolves into an abandoned cell, which `fill` handles.
    let _ = thread::Builder::new()
        .name(format!("supervisor-family-{base}"))
        .spawn(move || {
            let outcome = fold_outcomes(waiters.into_iter().map(|w| w.wait(&*clock, &token, None)));
            resolve_ack(Some(ack), outcome);
        });
}

/// Dispatch one [`ControlRequest`] against the service table (ADR-0026), the
/// **control-dispatch** concern kept separate from lifecycle and shutdown.
///
/// - `Stop(name)`: flip *that* service's stop (only that one — not the global
///   broadcast) so its in-flight run drains and its `cleanup` runs under the flipped
///   token, mark it `Stopping`, and **off-load the join to a joiner thread** that sends
///   [`Event::Stopped`] back when the join completes (P0-A — the select loop is never
///   blocked on `handle.join()`). A `Stop` on a `Stopped`/unknown service is an **ack** no-op,
///   but it still emits one `service_paused(true)` settle so an optimistic front-end `Stopping`
///   badge can never strand (the badge fold consumes the reporter event, not the ack). A
///   `Stop` on a `Restarting` service **cancels the pending re-arm** and parks it: last
///   writer wins, and stopped is the safe outcome.
/// - `Restart { name }`: `Stop`'s twin (ADR-0052 §5) — flip the stop and off-load the
///   join identically, but mark it `Restarting`, so [`finish_stop`] re-arms on the
///   `Stopped` edge rather than parking. On an already-`Stopped` service there is nothing
///   to drain, so it re-arms at once. A no-op on a `Stopping`/unknown service — never race
///   a thread whose `cleanup` has not finished, mirroring the `Start` guard.
/// - `Start { name, recipe }`: only from a fully `Stopped` state, re-arm on a fresh
///   thread with a fresh stop (which re-runs `init`, ADR-0026 decision). With
///   `recipe: Some(_)` the retained spec is **replaced** by the supplied recipe before
///   arming — discarding any staged one, which is necessarily older (ADR-0028 cold reload
///   — a reloaded service arms onto the current config); with `None` it arms from the
///   staged spec if one is parked, else from the retained one. A `Start` on a
///   `Running`, still-`Stopping`, or unknown service is a no-op — guarding against a
///   double-spawn and against racing a thread whose `cleanup` has not yet finished.
/// - `Run { name }`: route an operator run signal to a `Running` service's retained
///   trigger via [`Trigger::run_now`](crate::trigger::Trigger::run_now) (the `[t]` key, which
///   forces one run of any idle service). A no-op for a `Stopping`/`Stopped`/unknown
///   service — only a live drive can be run.
/// - `Force(name)`: the manual abandon (Decision 1) — force-settle a service **wedged in
///   `Stopping`/`Restarting`** into a terminal poisoned `Abandoned` state now, resolving its
///   parked waiters `Undelivered` (the stop can no longer be honestly answered) and emitting
///   `service_abandoned`. The thread is leaked, not joined; when it finally exits, its late
///   `Event::Stopped` lands on `Abandoned` and is **reclaimed** by [`finish_stop`] — the
///   service parks `Stopped` with a `service_paused(true)` (uncounted by the drain) and the
///   poison lifts, so a re-arm works again. A no-op on any other state (a
///   plain `Stop` handles a live service; a `Stopped` one has nothing to force) or unknown name.
/// - `Crashed { name, reason, thread }`: the engine-internal init-crash park — join the
///   thread that announced it (off-loaded like every other exit) and settle the entry
///   `Stopped` via [`finish_stop`], which re-announces `reason` as `service_crashed`, so a
///   later `Start` re-arms the service and a `Start` that raced the crash window is folded
///   out of its optimistic `Starting` badge. Guarded on the announcing thread's identity: a
///   notice that lands after the service was already re-armed finds a different
///   `JoinHandle` and is dropped. A no-op on every non-`Running` state — `Abandoned` in
///   particular stays poisoned — and on an unknown name.
/// - `Insert(svc)`: park a brand-new service as `Stopped` carrying its arm-recipe
///   (ADR-0028 reload "added" case) — a later `Start` arms it. A no-op if a service of
///   that name already exists (defensive).
/// - `Restage { name, recipe }`: park `recipe` **beside** an existing service's retained
///   spec, leaving both the live spec and the live `state` untouched (ADR-0028 cold reload —
///   a changed running service is *staged*, not bounced). The running thread keeps driving
///   the old recipe **and its live run gate**, so an operator `Run` still lands while
///   staged; the next re-arm ([`rearm`]) adopts the staged spec. A no-op on an unknown name.
///
/// **Every request acks** (ADR-0052 §5a). Not one dispatch *decision* above changes; each
/// arm additionally resolves the request's completion handle — immediately for a guard
/// no-op, a `Run`, or a `rearm` — or **parks** it on the in-flight `Stopping`/`Restarting`
/// state, to be resolved `Completed` by [`finish_stop`] on the terminal edge. A guard
/// no-op therefore resolves rather than hanging, and the select loop never blocks.
///
/// Co-waiters **join**: a `Stop` landing on `Stopping` (or a `Restart` on `Restarting`)
/// has not had its question answered yet, so it parks alongside the in-flight one and
/// resolves at the same edge, rather than acking `NoOp`. This is why the states hold a
/// `Vec`. (ADR-0052 §5a's resolution table reads `NoOp` in those two cells; it also argues
/// for the `Vec` on the grounds that two services can each await one stop — only the join
/// makes both true. A `Restart` on `Stopping` stays `NoOp`: that restart really is dropped.)
///
/// **The hazard the ADR names**, and how it is structurally avoided: the `mem::replace`
/// placeholder is always constructed with an **empty** `acks` vec, and this request's ack
/// is installed only *after* `prev` has been matched and drained of its own acks.
/// Installing it into the placeholder would silently drop it on the restore arm — releasing
/// the waiter as `Undelivered` instead of `NoOp`, a quiet bug.
///
/// **A [`Family`](ControlScope::Family) request fans out first** (ADR-0047 decision #8):
/// the family is read off the live table's own keys and the command is re-dispatched, once
/// per member, as an ordinary [`One`](ControlScope::One) — so not one arm below knows the
/// word `instances`, and a service with no copies takes today's path byte for byte.
// One pass-through per collaborator an arm needs; bundling them into a context struct
// would churn every call site and the test helper for no behavioural gain.
#[allow(clippy::too_many_arguments)]
fn dispatch_control(
    request: ControlRequest,
    services: &mut HashMap<String, Service>,
    tx: &mpsc::Sender<Event>,
    reporter: &Arc<dyn Reporter>,
    sender: &ControlSender,
    groups: &dyn ProcessGroups,
    active_runs: &Arc<ActiveRuns>,
    due: Option<&dyn DueJournal>,
) {
    let ControlRequest {
        command,
        ack,
        scope,
    } = request;
    if scope == ControlScope::Family {
        if let Some((verb, base)) = fanned(&command) {
            let members = instance_family(base, services.keys().map(String::as_str));
            // The operand alone is an ordinary service, which takes the single dispatch
            // unchanged. **No** member means no copy 0 is in the table — a family is
            // anchored on its copy 0, so the command falls through to the single dispatch
            // and hits its unknown-name `NoOp` even if other copies are live. Not
            // reachable in practice (a removal arrives through reconcile, which removes a
            // family together), and the right reading if it ever were: nothing here names
            // a service the operator did not. Anything else fans out — including an
            // `auto` pool whose only live copy is `bosse.0`, a family of one that is not
            // the operand's own name.
            let alone = members.len() == 1 && fold_name(&members[0]) == fold_name(base);
            if !members.is_empty() && !alone {
                dispatch_family(
                    verb,
                    ack,
                    members,
                    services,
                    tx,
                    reporter,
                    sender,
                    groups,
                    active_runs,
                    due,
                );
                return;
            }
        }
    }
    match command {
        ServiceControl::Stop(name) => {
            // A stop is a park, whoever sent it — the operator's `[x]`, an `afkd_stop` step,
            // a `stop_on_error` park, a pool retire — so forget the service's durable due
            // instant (`catch_up`): its next `Start` anchors a fresh period rather than
            // running on arrival. Cleared **before** the unknown-service guard so every
            // sub-state is covered, including the idempotent stop of an already-`Stopped`
            // service. Only `Restart` (a separate arm) keeps the record: nothing was missed.
            //
            // On a service with a **live thread** this clear is not the last word: that
            // thread may be inside a run right now, and its drive loop re-anchors the
            // record when the run returns — after this clear. So each of those branches
            // also raises `forget_due_on_settle`, and [`finish_stop`] clears again once the
            // thread has genuinely joined, which is the one point no further write can race.
            clear_due(due, &name);
            // Idempotent: only a Running (or Restarting) entry transitions; Stopped/unknown
            // are ack no-ops (but still emit one settle, below), a Stopping one is on its way.
            // Get-first (no remove/reinsert): we replace the state in place.
            let Some(service) = services.get_mut(&name) else {
                // Unknown service: the lifecycle waiter has nothing to join (NoOp), but the
                // front-end applied an optimistic `Stopping` badge the instant this control
                // was sent, and folds only the `service_paused(true)` event — not the ack —
                // into a `Stopped` settle. Emit it so the badge can never strand. The two
                // seams are orthogonal: the ack answers "did a live stop happen?" (no), the
                // reporter answers "is it stopped?" (yes — there is nothing here to run).
                reporter.service_paused(&name, true);
                resolve_ack(ack, LifecycleOutcome::NoOp); // no live stop to join
                return;
            };
            // Take the previous state out, leaving a transient `Stopped` placeholder that
            // every arm overwrites; a state with nothing to stop is restored unchanged (the
            // ack no-op).
            match std::mem::replace(&mut service.state, ServiceState::Stopped) {
                ServiceState::Running { stop, handle } => {
                    // Stop ONLY this service — the one stop a quit's stages reuse
                    // ([`begin_stop`]): wound down, never cancelled, announced `stopping`,
                    // its join off-loaded. `service_paused(true)` is deliberately NOT
                    // emitted here — only after the thread (and its cleanup) has finished.
                    // The waiter parks until that same edge.
                    service.state = begin_stop(
                        &service.spec,
                        stop,
                        handle,
                        ack.into_iter().collect(),
                        format!("supervisor-stop-{name}"),
                        tx,
                    );
                    // The run this token just wound down may still re-anchor the record on
                    // its way out; carry the park intent to the join, which wins.
                    service.forget_due_on_settle = true;
                }
                // A stop is already in flight and this one asks the same question ("is it
                // stopped?"), unanswered so far: join its waiters and settle together.
                ServiceState::Stopping { mut acks, stop } => {
                    acks.extend(ack);
                    service.state = ServiceState::Stopping { acks, stop };
                    // Idempotent with the first stop's own flag: whichever joiner reports,
                    // the settle forgets the record exactly once.
                    service.forget_due_on_settle = true;
                }
                // A `Restart` is in flight: its token is already wound down and its joiner
                // already owns the join. Writing `Stopping` (i.e. NOT restoring
                // `Restarting`) cancels the pending re-arm — that joiner's
                // `Event::Stopped` now finds a `Stopping` service and parks it. Last
                // writer wins, and stopped is the safe outcome; the restart's waiters are
                // `Superseded`, and this stop's waiter parks on the surviving `Stopping`,
                // which keeps the restart's token for an abandon.
                ServiceState::Restarting { acks, stop } => {
                    resolve_acks(acks, LifecycleOutcome::Superseded);
                    service.state = ServiceState::Stopping {
                        acks: ack.into_iter().collect(),
                        stop,
                    };
                    // Silent, deliberately: a `Restarting` entry is reachable only from the
                    // `Restart` `Running` arm below, which announces its drain at the token
                    // flip — so the card already reads `Stopping` and this downgrade would be
                    // a re-announce, exactly what the already-`Stopping` arm above refuses.
                    // The restart's own joiner owns the join, and it now reports onto a
                    // `Stopping` entry: that settle is where this park forfeits the make-up.
                    service.forget_due_on_settle = true;
                }
                // Force-abandoned: restore the poison and ack `NoOp`, emitting **nothing**.
                // `service_paused(true)` is the reclaim edge — every carrier of the poison
                // bit clears on it — so it must mean "genuinely parked `Stopped`", never
                // "a stale client stopped a service whose thread is still leaked". Only the
                // leaked thread's own join (via `finish_stop`) lifts the poison. Unreachable
                // from the UI (`Badge::can_stop()` refuses a poisoned `Crashed` card, so
                // `[x]` is never offered on one); this is the daemon-side backstop.
                ServiceState::Abandoned => {
                    service.state = ServiceState::Abandoned;
                    resolve_ack(ack, LifecycleOutcome::NoOp);
                }
                // Already Stopped: restore the state and ack `NoOp` (no live stop to join),
                // but still emit `service_paused(true)` so a front-end that applied the
                // optimistic `Stopping` badge folds it to `Stopped`. Idempotent — the
                // service already IS stopped, and the settle carries no counter — so a
                // repeat emit is harmless (mirrors `finish_stop`'s single emit idiom).
                prev => {
                    service.state = prev;
                    service.spec.report.service_paused(true);
                    resolve_ack(ack, LifecycleOutcome::NoOp);
                }
            }
        }
        ServiceControl::Restart { name } => {
            let Some(service) = services.get_mut(&name) else {
                resolve_ack(ack, LifecycleOutcome::NoOp); // unknown service: no-op
                return;
            };
            // The same take-and-replace idiom as `Stop`, with the same transient `Stopped`
            // placeholder — the only difference is what the `Stopped` edge then does.
            match std::mem::replace(&mut service.state, ServiceState::Stopped) {
                ServiceState::Running { stop, handle } => {
                    // Drain exactly as `Stop` does — wind down, never cancel, so the run in
                    // flight finishes before the re-arm; `finish_stop` re-arms on the edge.
                    stop.wind_down();
                    // …and announce it exactly as `Stop` does, so the coarse state a
                    // reconnecting client seeds from reads `Stopping` for the whole drain
                    // rather than whatever the service was doing before the restart.
                    service.spec.report.service_stopping();
                    spawn_join_notifier(format!("supervisor-restart-{name}"), handle, name, tx);
                    service.state = ServiceState::Restarting {
                        acks: ack.into_iter().collect(),
                        stop,
                    };
                }
                // A restart is already in flight, and its terminal state is the very
                // re-arm this one asks for: join its waiters.
                ServiceState::Restarting { mut acks, stop } => {
                    acks.extend(ack);
                    service.state = ServiceState::Restarting { acks, stop };
                }
                // Nothing to drain — its thread is already joined — so restart *is* start
                // (ADR-0052 §8). `rearm` overwrites the `Stopped` placeholder.
                ServiceState::Stopped => {
                    rearm(service);
                    resolve_ack(ack, LifecycleOutcome::Completed);
                }
                // A stop is already in flight: never race a thread whose `cleanup` has not
                // finished (the `Start` guard's reasoning). Restore, and this restart is
                // genuinely dropped — not deferred — so its waiter hears `NoOp`.
                prev => {
                    service.state = prev;
                    resolve_ack(ack, LifecycleOutcome::NoOp);
                }
            }
        }
        ServiceControl::Run { name } => {
            // Route an operator run signal (the `[t]` key) to the running service's
            // retained trigger, forcing one run whatever its kind. Only a `Running` entry
            // has a live drive loop to run; a `Stopping`/`Stopped`/unknown service has
            // none, so the run is a defensive no-op (the UI already gates `t` to a
            // running idle service).
            // The run never touches lifecycle state — it just wakes the blocked drive.
            // `Completed` means **delivered** to the gate, not that the forced run
            // finished (ADR-0052 §5a: `wait` on a trigger is a weak barrier).
            // `spec` always names the generation the thread is driving (a `Restage` stages
            // beside it, never over it), so the gate requested here is the one the drive loop is
            // parked on — a staged service's `[t]` reaches it, no `Restart` in between.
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
            // The manual abandon (Decision 1/3): force-settle a service **wedged in a stop**
            // into a terminal poisoned `Abandoned` state now, without waiting on its (possibly
            // wedged) thread's join — and SIGKILL its in-flight run's child group first, so the
            // live agent and everything it spawned dies instead of running on to act on the world
            // after the operator killed it. Valid **only** on `Stopping`/`Restarting` — a
            // live/idle service takes a plain `Stop`, a `Stopped` one has nothing to force — so
            // every other state, and an unknown name, is a gated no-op.
            let Some(service) = services.get_mut(&name) else {
                resolve_ack(ack, LifecycleOutcome::NoOp); // unknown service: no-op
                return;
            };
            match std::mem::replace(&mut service.state, ServiceState::Abandoned) {
                // Force-settle out of the in-flight stop: the parked waiters lose their join
                // target (the thread is abandoned, not joined), so the stop question can no
                // longer be honestly answered — resolve them `Undelivered`. The joiner survives
                // the abandon, so when the leaked thread finally exits its `Event::Stopped`
                // lands on `Abandoned` and `finish_stop` **reclaims** it to `Stopped`, lifting
                // the poison. Announce the poisoned terminal so the front-end paints it until
                // then.
                ServiceState::Stopping { acks, stop } | ServiceState::Restarting { acks, stop } => {
                    resolve_acks(acks, LifecycleOutcome::Undelivered);
                    // Cancel the token the stop only wound down, BEFORE the kill below: the
                    // killed step returns into a cancelled evaluator, so the leaked thread
                    // faults `stopped` at its next statement instead of carrying on with the
                    // rest of the run after the operator cut it. The cancel cascades into
                    // every child the run took (a wound-down token keeps its links).
                    stop.stop();
                    // Resolve the token(s) via `active_runs` (the run path registered them for
                    // the run's extent, and a wedge never deregistered) and SIGKILL each
                    // **now** through the same `ProcessGroups` registry `kill_all` reaps — no
                    // escalation grace, so the agent gets no window to finish its mail-send
                    // (ADR-0026). A wedged thread whose child already exited leaves
                    // `tokens_for` empty / the kill a no-op, and the abandon proceeds exactly
                    // as before.
                    for token in active_runs.tokens_for(&name) {
                        groups.kill_group_now(&token);
                    }
                    service.spec.report.service_abandoned(FORCE_ABANDON_REASON);
                    resolve_ack(ack, LifecycleOutcome::Completed);
                }
                // Not mid-stop: nothing to force. Restore what was there and no-op (the UI
                // only offers `Force` on a `Stopping` card, so this is a defensive guard).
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
            // The init-crash park: a service thread whose `init` faulted announced that its
            // arm is over. Nothing else ever joins that thread, so without this the entry
            // stays `Running` on a dead handle and the `Start` guard refuses every later
            // re-arm — the bug this arm fixes. Off-load the join like every other exit
            // (never block the select loop) and let `finish_stop` park it, re-announcing
            // `reason` on that edge. Only ever constructed by `run_service_lifecycle`, so
            // its ack is always `None`; resolved for totality, never observed.
            let Some(service) = services.get_mut(&name) else {
                resolve_ack(ack, LifecycleOutcome::NoOp); // unknown service: no-op
                return;
            };
            match std::mem::replace(&mut service.state, ServiceState::Crashing { reason }) {
                // Still armed on the *announcing* thread: join it. The thread-id match is
                // what makes a late notice safe — the crash notice is asynchronous (it is
                // posted after the crashed arm's `cleanup`, which can run for seconds), so
                // an operator `[r]` may already have drained and re-armed this service in
                // the meantime. Parking *that* fresh thread would wedge a healthy service.
                // `ThreadId`s are never reused within a process, so the match is exact.
                // The crashed arm's `stop` is dropped unflipped: its thread is already one
                // statement from exiting.
                ServiceState::Running { handle, .. } if handle.thread().id() == thread => {
                    // afkd parked this service itself, so forget its durable due instant
                    // (`catch_up`) exactly as a hand stop does: a `Start` days later anchors
                    // fresh rather than running on arrival. Only on the branch that really
                    // parks — a stale notice (below) leaves the live record alone.
                    clear_due(due, &name);
                    spawn_join_notifier(format!("supervisor-crashed-{name}"), handle, name, tx);
                }
                // Every other state restores itself, which is what keeps this arm from
                // widening anything: `Abandoned` stays poisoned, a racing `Stop`/`Restart`
                // keeps its own joiner and its own settle, a `Stopped` entry is untouched,
                // and a stale notice (a thread id that is not the live handle's) is dropped.
                prev => service.state = prev,
            }
            resolve_ack(ack, LifecycleOutcome::NoOp);
        }
        ServiceControl::Start { name, recipe } => {
            let Some(service) = services.get_mut(&name) else {
                resolve_ack(ack, LifecycleOutcome::NoOp); // unknown service: no-op
                return;
            };
            // No double-spawn / no racing an unfinished cleanup: only a fully Stopped
            // entry re-arms. Running or still-Stopping is a clean no-op — and so is a
            // force-abandoned `Abandoned` service (Decision 2): its leaked thread may still
            // hold the trigger's claim, so arming a second is a correctness hazard. The
            // front-end suppresses `[s]` for a poisoned card, so this is also the daemon-side
            // backstop against a stale client sending the `Start` anyway.
            if !matches!(service.state, ServiceState::Stopped) {
                resolve_ack(ack, LifecycleOutcome::NoOp);
                return;
            }
            // ADR-0028 replaceable-spec amendment: a supplied recipe REPLACES the
            // retained spec before arming (so a reloaded service arms onto the current
            // config); `None` re-arms from the retained spec (today's behaviour). The
            // replacement spec is built through the one `build_retained` home, so it is
            // observer-wired identically to the first boot. A supplied recipe is the newest
            // generation, so it also discards any staged one — otherwise `rearm`'s adoption
            // would immediately put the staler staged spec back over it.
            if let Some(recipe) = recipe {
                service.spec = build_retained(*recipe, reporter, sender);
                service.staged = None;
            }
            // `Completed` means **armed** — the fresh thread is spawned and its `init` has
            // begun — not that `init` finished (ADR-0052 §5a).
            rearm(service);
            resolve_ack(ack, LifecycleOutcome::Completed);
        }
        ServiceControl::Insert(svc) => {
            // ADR-0028 reload "added": park a brand-new service as Stopped carrying its
            // arm-recipe; a later `Start` arms it. If the name already exists this is a
            // defensive no-op (the reconcile already routed an existing id elsewhere).
            // Only ever constructed through `ControlSender::send`, so its ack is always
            // `None`; resolved for totality, never observed.
            if !services.contains_key(&svc.name) {
                let name = svc.name.clone();
                let spec = build_retained(*svc, reporter, sender);
                services.insert(
                    name,
                    Service {
                        forget_due_on_settle: false,
                        spec,
                        staged: None,
                        state: ServiceState::Stopped,
                    },
                );
            }
            resolve_ack(ack, LifecycleOutcome::NoOp);
        }
        ServiceControl::Remove(name) => {
            // ADR-0047's `auto` pool: drop a retired copy's entry, but **only** from
            // `Stopped` — the one state where the thread is joined and the retained spec
            // is inert. From any other state (including `Abandoned`, whose thread is
            // leaked but alive, and `Stopping`, whose `cleanup` is still running) this is
            // a no-op, so the verb can never race a live thread; an unknown name is a
            // no-op too. Dropping the entry drops its `RetainedSpec` with it, so nothing
            // is left to re-arm — a later `Start` finds no service and no-ops.
            let removed = matches!(
                services.get(&name).map(|s| &s.state),
                Some(ServiceState::Stopped)
            );
            if removed {
                services.remove(&name);
                // Pool copy names are recycled (ADR-0047): without this a re-created
                // `pool.1` would inherit the retired copy's due instant and run at once.
                // Only on the branch that really removes — clearing on the no-op would
                // wipe a live service's record.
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
            // ADR-0028 cold reload: a changed **running** service keeps running on its old
            // recipe; the new one is parked in `staged` (through the one `build_retained`
            // home, so a restaged service is observer-wired identically to a boot/insert) so
            // the next re-arm adopts it. Staging **beside** the live spec rather than over it
            // is load-bearing: `build_retained` mints a fresh trigger, hence a fresh
            // `RunGate`, and the running thread is parked on the *old* one — overwriting
            // `spec` would leave an operator `Run` requesting a gate nobody waits on, so the
            // `[t]` would be silently dropped until a restart. The live `state` is untouched
            // either way. A second stage overwrites the first (last writer wins), and an
            // unknown name is a defensive no-op.
            if let Some(service) = services.get_mut(&name) {
                service.staged = Some(build_retained(*recipe, reporter, sender));
            }
            resolve_ack(ack, LifecycleOutcome::NoOp);
        }
    }
}

/// The per-service lifecycle bracket (ADR-0012 §2/§4/§5), run on the service's
/// own thread: `init → trigger.drive(on_trigger …) → cleanup`.
///
/// - **`init` runs once, before the trigger arms.** It is run through the *same*
///   runner that runs `on_trigger`, via [`StepsRunner::run_body`], under the
///   service sandbox (§7). An empty `init` (the default) is an immediate success.
/// - **`init` failure gates the drive (§5, the one asymmetry).** If `init`
///   faults, the drive loop is **skipped entirely** — no run ever runs — the
///   fault is logged, and the thread proceeds straight to `cleanup`. This downs
///   only *this* service: it is a normal thread exit, not a panic, so the
///   supervisor and every other service thread are unaffected (thread-per-service
///   isolation, ADR-0005). On its way out — after `cleanup` — the thread posts a
///   [`Crashed`](ServiceControl::Crashed) notice so the supervisor **joins it and parks
///   the entry `Stopped`**; without that the entry stays `Running` over a dead handle and
///   the `Start` guard silently refuses to re-arm the service ever again.
/// - **`cleanup` always runs (§5).** It runs on every exit path — a clean drive
///   return, a faulted drive, **and** a faulted/partial `init`. Its faults are
///   **best-effort**: logged and otherwise ignored, because nothing runs after
///   `cleanup` to abort (the asymmetry — `init` gates, `cleanup` gates nothing).
///
/// **The graceful-drain contract (§6).** `cleanup` is most valuable on shutdown,
/// so it runs on the graceful-drain path, not only on a self-terminating drive
/// loop. On the first interrupt the supervisor stops the services band by band, each
/// with the per-service stop ([`begin_stop`]), which winds this loop's token down;
/// `trigger.drive(...)` observes that flip and returns, and `cleanup` then runs **on
/// this same thread, before the join completes**. Two consequences, both load-bearing
/// here:
///
///   1. **`cleanup` runs under the *run* `StopToken`, already wound down.** The
///      `stop` stamped onto the lifecycle base below is *this loop's* token — the
///      same one the supervisor flips and `drive` waits on (all clones share one
///      `Arc<StopInner>` flag, [`StopToken`]). So by the time `cleanup` runs on a
///      graceful drain, its context's `stop` *is already wound down, not
///      cancelled*: every statement of a v2 `on_stop` runs, and an interruptible
///      wait inside `cleanup` (a `sleep`, ADR-0009 §7) returns at once rather than
///      parking the drain thread for its full nominal duration. Only a foreground
///      command can hold the drain, as lang-v2 §12.3 says. A control `Stop` or
///      `Restart` only winds the token down too, so `on_stop` runs in full there as
///      well; only an abandon ([`ServiceControl::Force`]) cancels it, and then a v2
///      `on_stop` faults `stopped` at its first statement.
///   2. **`cleanup` is best-effort within the drain window, backstopped by the
///      second interrupt.** It is a courtesy on the way down, not a barrier: a
///      `cleanup` that runs long is hard-cut by the second-interrupt escalation in
///      [`Supervisor::run`], which calls [`ProcessGroups::kill_all`] — killing
///      every spawn, including anything `cleanup` itself started. That escalation
///      path is unchanged by the lifecycle bracket.
#[allow(clippy::too_many_arguments)]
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
) {
    // Lifecycle runs observe this loop's stop — the *same* token the trigger
    // waits on and the supervisor flips on the first interrupt (all clones share
    // one flag). On a graceful drain this token is already wound down (not
    // cancelled) by the time `cleanup` runs after `drive` returns, so `cleanup`
    // runs every statement while its interruptible waits (`sleep`) wake
    // immediately and cannot park the drain thread (§6). A control stop or restart
    // winds it down the same way; only an abandon cancels it.
    let lifecycle_base = lifecycle_base.clone().with_stop(stop.clone());

    // init → only drive if it succeeded (§5: an init fault skips the drive loop
    // entirely; an empty init is success and gates nothing).
    // `Some(reason)` iff this service faulted — from `init` here, or from the drive loop
    // below. The reason is retained past the drive/cleanup so the terminal `Crashed`
    // notice can re-announce it on the park: one terminal path, two entry points.
    let mut fault = match runner.run_body(&lifecycle_base, init) {
        Signal::Fault(reason) => {
            // Logged, not fatal: this service goes down, others keep running. Routed
            // through the sink (ADR-0027) so the default StdioSink prints it to stderr
            // exactly as the old `eprintln!` did, while an interactive sink captures it
            // off the alternate screen. The `[name]` prefix + newline match the
            // pre-seam `eprintln!` output; the console sink renders it printable.
            fault_line(
                sink,
                name,
                &format!("on_start failed, skipping its work: {reason}"),
            );
            // The service exited involuntarily: `init` faulted, so the trigger never
            // arms (it never emits `service_armed`). Surface it as a terminal crash
            // (ADR-0024) so the front-end shows a `crashed` alarm a restart recovers —
            // distinct from a transient run fault or a voluntary control stop.
            report.service_crashed(&reason);
            Some(reason)
        }
        // Proceed or a body-level Break both mean "init finished without faulting";
        // the trigger arms. (A lexical `break` in a lifecycle body is a load-time
        // error; a Break can only reach here via a `run_workflow` body and is not a
        // failure, mirroring how `in_parallel` treats a branch Break.)
        Signal::Proceed | Signal::Break => None,
    };

    if fault.is_none() {
        // The service armed: `init` succeeded and the trigger is about to drive
        // (ADR-0024). Emitted directly here — arming is a lifecycle event between
        // `init` and `drive`, not a run boundary — and *only* on this arm, so a
        // service whose `init` faults never emits `service_armed` (its card stays
        // dimmed/down rather than transitioning to armed/RUN).
        report.service_armed();
        // A drive that gives up on something unrecoverable fails its own service, taking
        // the identical terminal path an `init` fault takes below — the alternative is a
        // trigger that looks healthy while doing nothing, or one that returns into a
        // `Running` entry nothing will ever join. The one asymmetry is deliberate: this
        // service *did* arm (it failed after arming), so unlike an init fault it has
        // already emitted `service_armed`.
        if let DriveOutcome::Faulted(reason) = trigger.drive(runner, clock, stop) {
            fault_line(
                sink,
                name,
                &format!("trigger failed, stopping this service: {reason}"),
            );
            report.service_crashed(&reason);
            fault = Some(reason);
        }
    }

    // cleanup ALWAYS runs (clean return, faulted drive, AND faulted/partial init),
    // and its fault is best-effort — logged, changing nothing, because nothing
    // runs after it (§5).
    if let Signal::Fault(reason) = runner.run_body(&lifecycle_base, cleanup) {
        // Best-effort, routed through the sink (ADR-0027): the old `eprintln!` line
        // under the default StdioSink, captured off-terminal under an interactive sink.
        fault_line(
            sink,
            name,
            &format!("on_stop failed (best-effort, ignored): {reason}"),
        );
    }

    if let Some(reason) = fault {
        // This arm is over and nothing else would ever join this thread, so the supervisor
        // would keep a `Running` entry over a dead handle and refuse every later `Start`.
        // Announce the crash exit so the dispatch joins *this* thread (named by id, so a
        // notice arriving after an operator restart cannot park the fresh one) and parks
        // the entry `Stopped`, re-announcing `reason` on that edge — which is also what
        // un-strands a `[s]` the operator pressed while this `cleanup` was still running,
        // whose `Start` met the still-`Running` entry and was silently refused. Posted
        // **after** `cleanup`, deliberately: the token is never flipped on either fault
        // path, so an init- or drive-faulted `cleanup` still runs in full, and by the time
        // the joiner picks the thread up it is one statement from exiting. Best-effort like
        // every other send on this seam — a closed channel (the run wound down) is inert.
        control.send(ServiceControl::Crashed {
            name: name.to_string(),
            reason,
            thread: thread::current().id(),
        });
    }
}

/// Emit one supervisor fault diagnostic for `name` through `sink` (ADR-0027),
/// assembling the **exact** bytes the pre-seam `eprintln!("[{name}] {msg}")` wrote —
/// `[name] msg\n` on the [`Stderr`](LogStream::Stderr) stream. The default
/// [`StdioSink`](crate::log::StdioSink) writes that to the console as printable cells, so a
/// fault `reason` carrying a control byte or an escape renders differently from the pre-seam
/// `eprintln!` (its embedded newlines survive — the console sanitizer keeps line framing);
/// an interactive sink captures it into the service's scrollback.
fn fault_line(sink: &dyn LogSink, name: &str, msg: &str) {
    sink.write_line(LogStream::Stderr, format!("[{name}] {msg}\n").as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
    use std::sync::Mutex;

    use afkd_lang::ir;
    use afkd_lang::{DurationSpec, Value};

    use crate::context::{RunContext, RunToken};
    use crate::duejournal::DueTracker;
    use crate::queue::QueueSlot;
    use crate::sync::lock;
    use crate::testutil::{
        call_stmt, code_body, shell_line, shell_lines, shell_stmt, CountingRunner, FakeClock,
        FakeFsWatch, MockProcessGroups, ParkSwitch, RecordingDueJournal, RecordingRunner,
        RecordingSink, ScriptedSignals, Tick, WatchScript,
    };
    use crate::trigger::{IntervalTrigger, ManualTrigger};

    fn base() -> RunContext {
        RunContext::new("/work", "/scratch/run1", RunToken::new("run1"))
    }

    /// Spin until `runner` has observed at least `n` runs, up to a generous deadline —
    /// the [`CountingRunner`] sibling of [`wait_for`] for a run that lands on the
    /// supervisor thread (a manual `Run` routed into the drive loop).
    fn wait_for_runs(runner: &CountingRunner, n: usize) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while runner.runs() < n {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {n} run(s); saw {}",
                runner.runs()
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn service(name: &str, ticks: Vec<Tick>) -> SupervisedService {
        SupervisedService {
            name: name.to_string(),
            // Boot-arm as today by default; the autostart tests set this explicitly.
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            runner: Arc::new(CountingRunner::new()),
            clock: Arc::new(FakeClock::new(ticks)),
            // No-regression default: empty lifecycle bodies behave as before.
            init: Body::default(),
            cleanup: Body::default(),
            lifecycle_base: base(),
            // The supervisor ignores readiness data (a `doctor`-only concern).
            host_requirements: Vec::new(),
            sink: SupervisedService::stdio_sink(),
            trace: SupervisedService::noop_trace(),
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
        let notify = |m: &str| messages.lock().unwrap().push(m.to_string());

        let outcome = supervisor.run(signals, &groups, &notify);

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
    const RUN_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);

    /// Join `handle` within `deadline`, polling `is_finished` in short sleeps; on
    /// expiry `panic!` loudly instead of blocking forever. This is the watchdog:
    /// it turns a wedged `run()` — e.g. one whose Phase-1 `recv()` never returns
    /// because a swallowed forwarder spawn `Err` left the interrupt un-posted while
    /// `run` still holds the sender, the never-posted-wake picture the leak fix
    /// removes — into a fast, loud `cargo test` failure rather than an unbounded
    /// hang that can wedge CI (which runs the suite with no per-test timeout).
    fn join_within<T>(handle: thread::JoinHandle<T>, deadline: std::time::Duration) -> T {
        let expiry = std::time::Instant::now() + deadline;
        while !handle.is_finished() {
            assert!(
                std::time::Instant::now() < expiry,
                "supervisor.run() did not return within {deadline:?} — deadlock",
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        handle.join().unwrap()
    }

    /// A `manual`-triggered service over `runner`: it never runs on its own, so every run it
    /// records came from an operator [`Run`](ServiceControl::Run) routed through the real
    /// [`ManualTrigger`]'s gate. The `[t]`-path sibling of [`service`]/[`parking_service`].
    fn manual_service(name: &str, runner: &Arc<CountingRunner>) -> SupervisedService {
        SupervisedService {
            name: name.to_string(),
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
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: SupervisedService::stdio_sink(),
            trace: SupervisedService::noop_trace(),
            queue: None,
        }
    }

    /// Like [`service`] but its clock parks the [`Tick::Park`] worker on `switch`,
    /// so the owning test can release the worker (and its detached drain-joiner) at
    /// teardown with `switch.cancel()` — no permanently-blocked thread survives.
    fn parking_service(name: &str, switch: &Arc<ParkSwitch>) -> SupervisedService {
        SupervisedService {
            name: name.to_string(),
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            runner: Arc::new(CountingRunner::new()),
            clock: Arc::new(FakeClock::parkable([Tick::Park], Arc::clone(switch))),
            init: Body::default(),
            cleanup: Body::default(),
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: SupervisedService::stdio_sink(),
            trace: SupervisedService::noop_trace(),
            queue: None,
        }
    }

    #[test]
    fn second_interrupt_forces_kill_all_then_exit_intent() {
        // Each service parks (never draining), so the drain never completes and the
        // second interrupt deterministically wins the race. The parked workers block
        // on a test-owned `ParkSwitch`, so `park.cancel()` at teardown unwinds every
        // worker and its drain-joiner — no leaked threads. The run is spawned so the
        // watchdog bounds its join (a wedge fails loud/fast instead of hanging).
        let park = ParkSwitch::new();
        let services = vec![parking_service("a", &park), parking_service("b", &park)];
        let supervisor = Supervisor::new(services);
        let signals: Arc<dyn SignalSource + Send + Sync> = Arc::new(ScriptedSignals::new(2));
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(signals, groups_for_run.as_ref(), &|_: &str| {}));

        let outcome = join_within(run, RUN_DEADLINE);

        assert_eq!(outcome, Shutdown::Forced);
        assert!(groups.killed(), "forced shutdown must kill_all");
        park.cancel();
    }

    #[test]
    fn watchdog_turns_a_wedged_run_into_a_loud_failure() {
        // A genuinely wedged run: one interrupt begins the drain, the parked worker
        // holds it in-flight, and no second interrupt ever arrives to force it — so
        // `run()` blocks in `drain_or_force`'s `recv()` forever. This is precisely the
        // "fix reverted / future regression" wedge; the watchdog must turn it into a
        // fast panic, not an unbounded hang. A SHORT deadline keeps the test quick.
        let park = ParkSwitch::new();
        let services = vec![parking_service("a", &park)];
        let supervisor = Supervisor::new(services);
        let signals: Arc<dyn SignalSource + Send + Sync> = Arc::new(ScriptedSignals::new(1));
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(signals, groups_for_run.as_ref(), &|_: &str| {}));

        // The watchdog fires: joining the wedged run within a short deadline panics.
        // (The caught panic prints its "…deadlock" message to stderr — that is the
        // loud failure, not a test failure.)
        let short = std::time::Duration::from_millis(500);
        let watched =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| join_within(run, short)));
        assert!(watched.is_err(), "the watchdog must panic on a wedged run");

        // Release the parked worker so the now-unwatched, detached run thread completes
        // (it drains once cancelled) and no thread is left blocked.
        park.cancel();
    }

    #[test]
    fn forced_shutdown_drain_race_repeats_reliably() {
        // The escalation → `Forced` path, exercised 200×: two parked services + two
        // interrupts, each iteration spawning the run, bounding its join, asserting
        // `Forced` + `killed()`, and releasing its parked workers. Because
        // `park.cancel()` runs every iteration this does NOT reproduce the original
        // *accumulation* (that depended on the leak persisting across the suite) — it
        // is the leak-regression + escalation-path guard: a leak or a wedged escalation
        // would exhaust threads or trip the watchdog over 200×.
        for _ in 0..200 {
            let park = ParkSwitch::new();
            let services = vec![parking_service("a", &park), parking_service("b", &park)];
            let supervisor = Supervisor::new(services);
            let signals: Arc<dyn SignalSource + Send + Sync> = Arc::new(ScriptedSignals::new(2));
            let groups = Arc::new(MockProcessGroups::new());
            let groups_for_run = Arc::clone(&groups);
            let run = thread::spawn(move || {
                supervisor.run(signals, groups_for_run.as_ref(), &|_: &str| {})
            });

            let outcome = join_within(run, RUN_DEADLINE);
            assert_eq!(outcome, Shutdown::Forced);
            assert!(groups.killed(), "each escalation forces kill_all");
            park.cancel();
        }
    }

    // ---- ADR-0012 lifecycle bracket ----------------------------------------

    use crate::sandbox::{SandboxPolicy, SandboxStack};

    /// A non-empty one-level sandbox stack, to prove §7 (lifecycle bodies run
    /// confined). The policy body is opaque to the engine, so its contents do not
    /// matter — only that the stack is the service's and reaches the lifecycle run.
    fn confined_stack() -> SandboxStack {
        SandboxStack(vec![SandboxPolicy::new(afkd_lang::SettingsTree::default())])
    }

    /// Build a service whose `init`/`on_trigger`/`cleanup` are recorded in order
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
            name: name.to_string(),
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            runner: Arc::new(runner),
            clock: Arc::new(FakeClock::new(ticks)),
            init,
            cleanup,
            lifecycle_base,
            host_requirements: Vec::new(),
            sink: SupervisedService::stdio_sink(),
            trace: SupervisedService::noop_trace(),
            queue: None,
        }
    }

    /// Like [`recording_service`] but its clock parks any [`Tick::Park`] worker on
    /// `switch` — so a mixed `[UntilStop, Park]` script is expressible and all of a
    /// test's parked workers share one releasable switch (`switch.cancel()` at
    /// teardown unwinds them and their joiners).
    #[allow(clippy::too_many_arguments)] // mirrors `recording_service` plus the shared switch
    fn parking_recording_service(
        name: &str,
        runner: RecordingRunner,
        ticks: Vec<Tick>,
        init: Body,
        cleanup: Body,
        sandbox: SandboxStack,
        switch: &Arc<ParkSwitch>,
    ) -> SupervisedService {
        let lifecycle_base = base().with_sandbox(sandbox);
        SupervisedService {
            name: name.to_string(),
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            runner: Arc::new(runner),
            clock: Arc::new(FakeClock::parkable(ticks, Arc::clone(switch))),
            init,
            cleanup,
            lifecycle_base,
            host_requirements: Vec::new(),
            sink: SupervisedService::stdio_sink(),
            trace: SupervisedService::noop_trace(),
            queue: None,
        }
    }

    #[test]
    fn lifecycle_runs_init_then_runs_then_cleanup_in_order() {
        // The §2 lifecycle order: init runs before the trigger arms, the trigger
        // runs on_trigger, and cleanup runs after the drive returns. One Elapsed
        // tick yields exactly one run, then UntilStop ends the loop on graceful
        // stop. The recorded order must be init → run → cleanup.
        // Kept alongside its near-twin `autostart_true_arms_and_runs_init`: this one
        // pins the §2 *order* for a service inheriting `recording_service`'s default,
        // with no claim about `autostart` at all.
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

        let outcome = supervisor.run(signals, &groups, &notify);

        assert_eq!(outcome, Shutdown::Graceful);
        assert_eq!(
            *log.lock().unwrap(),
            vec!["init".to_string(), "run".to_string(), "cleanup".to_string()],
        );
    }

    // ---- ADR-0043 service `autostart` property ---------------------------------

    /// An explicit `autostart: true` behaves exactly as today — the service
    /// arms at boot, runs `init` before the trigger, runs, and cleans up. One Elapsed
    /// tick yields the recorded order init → run → cleanup.
    ///
    /// Kept despite reading as a near-copy of
    /// `lifecycle_runs_init_then_runs_then_cleanup_in_order`:
    /// `recording_service` already defaults `autostart: true`, so the explicit set here
    /// is a deliberate restatement — this is the positive control for
    /// `autostart_false_seeds_stopped_and_never_runs_init`, and it keeps proving the
    /// `autostart: true` path if that fixture default ever flips.
    #[test]
    fn autostart_true_arms_and_runs_init() {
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
        svc.autostart = true;
        let supervisor = Supervisor::new(vec![svc]);
        let signals: Arc<dyn SignalSource + Send + Sync> = Arc::new(ScriptedSignals::new(1));
        let groups = MockProcessGroups::new();
        let notify = |_: &str| {};

        let outcome = supervisor.run(signals, &groups, &notify);

        assert_eq!(outcome, Shutdown::Graceful);
        assert_eq!(
            *log.lock().unwrap(),
            vec!["init".to_string(), "run".to_string(), "cleanup".to_string()],
        );
    }

    /// An `autostart: false` service is seeded `Stopped` un-armed at boot —
    /// its thread is never spawned, so `init` does not run and no run ever happens,
    /// **even though an Elapsed tick is available** (a run would run if armed). The run
    /// still drains gracefully and does not kill (the headless no-hang guard).
    #[test]
    fn autostart_false_seeds_stopped_and_never_runs_init() {
        let runner = RecordingRunner::new();
        let log = runner.log();
        let mut svc = recording_service(
            "svc",
            runner,
            // An Elapsed tick is available: if the service were armed a run WOULD run,
            // so an empty log proves it was never armed (not just an empty schedule).
            vec![Tick::Elapsed, Tick::UntilStop],
            RecordingRunner::body("init"),
            RecordingRunner::body("cleanup"),
            SandboxStack::default(),
        );
        svc.autostart = false;
        let supervisor = Supervisor::new(vec![svc]);
        let signals: Arc<dyn SignalSource + Send + Sync> = Arc::new(ScriptedSignals::new(1));
        let groups = MockProcessGroups::new();
        let notify = |_: &str| {};

        let outcome = supervisor.run(signals, &groups, &notify);

        assert_eq!(outcome, Shutdown::Graceful);
        assert!(!groups.killed(), "a parked service must not hang the drain");
        assert!(
            log.lock().unwrap().is_empty(),
            "autostart false never arms: no init, no run, no cleanup — got {:?}",
            *log.lock().unwrap(),
        );
    }

    /// An `autostart: false` service announces its parked state at
    /// boot with `service_paused(true)` and is **never** `service_armed` — the event a
    /// front-end folds to settle the card `Stopped` (its `true` counterpart arms).
    #[test]
    fn autostart_false_emits_service_paused_at_boot() {
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let mut svc = service("svc", vec![Tick::Elapsed, Tick::UntilStop]);
        svc.autostart = false;
        let supervisor = Supervisor::new(vec![svc]).with_reporter(reporter);
        let signals: Arc<dyn SignalSource + Send + Sync> = Arc::new(ScriptedSignals::new(1));
        let groups = MockProcessGroups::new();
        let notify = |_: &str| {};

        supervisor.run(signals, &groups, &notify);

        let seen = events.lock().unwrap();
        assert!(
            seen.contains(&"paused:svc:true".to_string()),
            "boot must announce the parked state, got {seen:?}"
        );
        assert!(
            !seen.iter().any(|e| e == "armed:svc"),
            "a parked service is never armed at boot, got {seen:?}"
        );
    }

    /// A manual `Start` of a boot-stopped (`autostart: false`) service arms its
    /// trigger and runs `init` at that point — symmetric with a first boot. The service
    /// is seeded `Stopped` (announced `paused:svc:true`), then `Start` re-arms it and
    /// the recorded body log shows `init`.
    #[test]
    fn manual_start_of_a_boot_stopped_service_arms_and_runs_init() {
        let runner = RecordingRunner::new();
        let log = runner.log();
        let mut svc = recording_service(
            "svc",
            runner,
            // The drive parks until the global stop, so the service stays armed after
            // Start until the interrupt drains it into cleanup.
            vec![Tick::UntilStop],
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

        // Seeded Stopped at boot (announced), then started manually.
        wait_for(&events, "paused:svc:true");
        // Nothing ran while parked — init is deferred to the manual start.
        assert!(log.lock().unwrap().is_empty(), "init deferred until Start");
        sender.send(ServiceControl::Start {
            name: "svc".into(),
            recipe: None,
        });
        // Start arms the trigger, which runs init and emits armed on a successful init.
        wait_for(&events, "armed:svc");
        wait_for_count(&log, "init", 1);
        assert_eq!(
            *log.lock().unwrap(),
            vec!["init".to_string()],
            "manual Start runs init, symmetric with first boot",
        );

        signals.release();
        let outcome = run.join().unwrap();
        assert_eq!(outcome, Shutdown::Graceful);
    }

    #[test]
    fn init_fault_skips_drive_but_cleanup_still_runs() {
        // §5: an init fault gates the drive ENTIRELY (no run ever runs) yet
        // cleanup STILL runs. The recorded order is init → cleanup, with no
        // "run" between them, even though the clock would have elapsed a run.
        let runner = RecordingRunner::faulting_on("init");
        let log = runner.log();
        let svc = recording_service(
            "svc",
            runner,
            // An Elapsed tick is available, so a run WOULD run if the drive were
            // not gated — proving the gate, not just an empty schedule.
            vec![Tick::Elapsed, Tick::UntilStop],
            RecordingRunner::body("init"),
            RecordingRunner::body("cleanup"),
            SandboxStack::default(),
        );
        let supervisor = Supervisor::new(vec![svc]);
        let signals: Arc<dyn SignalSource + Send + Sync> = Arc::new(ScriptedSignals::new(1));
        let groups = MockProcessGroups::new();
        let notify = |_: &str| {};

        let outcome = supervisor.run(signals, &groups, &notify);

        assert_eq!(outcome, Shutdown::Graceful);
        assert_eq!(
            *log.lock().unwrap(),
            vec!["init".to_string(), "cleanup".to_string()],
            "init faulted → no run, but cleanup still ran",
        );
    }

    #[test]
    fn init_fault_downs_only_that_service_others_keep_running() {
        // Thread-per-service isolation (§5): a faulted init downs ONE service and
        // is NOT process-fatal — a second, healthy service still inits, runs, and
        // cleans up normally, and the supervisor drains gracefully.
        let bad = RecordingRunner::faulting_on("init");
        let good = RecordingRunner::new();
        let good_log = good.log();
        let bad_log = bad.log();

        let bad_svc = recording_service(
            "bad",
            bad,
            vec![Tick::UntilStop],
            RecordingRunner::body("init"),
            RecordingRunner::body("cleanup"),
            SandboxStack::default(),
        );
        let good_svc = recording_service(
            "good",
            good,
            vec![Tick::Elapsed, Tick::UntilStop],
            RecordingRunner::body("init"),
            RecordingRunner::body("cleanup"),
            SandboxStack::default(),
        );
        let supervisor = Supervisor::new(vec![bad_svc, good_svc]);
        let signals: Arc<dyn SignalSource + Send + Sync> = Arc::new(ScriptedSignals::new(1));
        let groups = MockProcessGroups::new();
        let notify = |_: &str| {};

        let outcome = supervisor.run(signals, &groups, &notify);

        assert_eq!(outcome, Shutdown::Graceful, "one bad init is not fatal");
        assert!(!groups.killed(), "no forced kill: this is graceful");
        // The bad service: init then straight to cleanup, no run.
        assert_eq!(
            *bad_log.lock().unwrap(),
            vec!["init".to_string(), "cleanup".to_string()],
        );
        // The good service is entirely unaffected: full init → run → cleanup.
        assert_eq!(
            *good_log.lock().unwrap(),
            vec!["init".to_string(), "run".to_string(), "cleanup".to_string()],
        );
    }

    #[test]
    fn cleanup_runs_on_a_clean_drive_return() {
        // The clean-shutdown path: init succeeds, the drive returns on stop with
        // no run, and cleanup still runs (init → cleanup, no run).
        let runner = RecordingRunner::new();
        let log = runner.log();
        let svc = recording_service(
            "svc",
            runner,
            // No Elapsed: the loop ends on the first UntilStop with zero runs.
            vec![Tick::UntilStop],
            RecordingRunner::body("init"),
            RecordingRunner::body("cleanup"),
            SandboxStack::default(),
        );
        let supervisor = Supervisor::new(vec![svc]);
        let signals: Arc<dyn SignalSource + Send + Sync> = Arc::new(ScriptedSignals::new(1));
        let groups = MockProcessGroups::new();
        let notify = |_: &str| {};

        supervisor.run(signals, &groups, &notify);

        assert_eq!(
            *log.lock().unwrap(),
            vec!["init".to_string(), "cleanup".to_string()],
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

        let outcome = supervisor.run(signals, &groups, &notify);

        assert_eq!(
            outcome,
            Shutdown::Graceful,
            "a cleanup fault changes nothing"
        );
        assert_eq!(
            *log.lock().unwrap(),
            vec!["init".to_string(), "cleanup".to_string()],
            "cleanup was reached and ran despite faulting",
        );
        // The operator's copy names the v2 slot (§1.4), byte for byte.
        assert_eq!(
            sink.texts(),
            vec!["[svc] on_stop failed (best-effort, ignored): scripted fault in cleanup\n"],
        );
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

        supervisor.run(signals, &groups, &notify);

        let seen = sandboxes.lock().unwrap();
        // init and cleanup both ran (two records), each under the service stack.
        assert_eq!(seen.len(), 2, "init and cleanup each recorded one run");
        assert!(
            seen.iter().all(|s| *s == stack),
            "init/cleanup carry the service sandbox stack (§7)",
        );
    }

    // ---- ADR-0012 Slice C: cleanup on graceful drain, stop-aware (§6) -------
    //
    // These tests exercise the drain contract with a *real* interpreter behind
    // the runner, so a `sleep` in `cleanup` actually rides `Clock::wait(dur,
    // &ctx.stop)` (ADR-0009 §7) — the seam the §6 stop-awareness claim rests on.
    // They are deterministic via FakeClock + StopToken (no wall-clock): a
    // graceful drain pre-flips the loop stop, so a cleanup `UntilStop` wait
    // returns Interrupted at once instead of parking the drain thread. If cleanup
    // got a fresh/unflipped token, the `UntilStop` would block forever and the
    // test would hang — so a passing run is itself the stop-awareness proof.

    use std::sync::Arc as StdArc;
    use std::time::Duration;

    use crate::clock::{Clock, WaitOutcome};
    use crate::testutil::{FakeUnixClock, MockCommands, MockFs, MockWorktrees};
    use crate::worker::MockWorker;
    use afkd_lang::{Agent, Workflow};

    /// A [`Clock`] that delegates to a [`FakeClock`] and records the resolved
    /// [`WaitOutcome`] of every `wait` — so a Slice-C test can prove a cleanup
    /// `sleep` woke via stop-interruption (`Interrupted`) rather than by burning
    /// a scripted `Elapsed` / the full duration. `Sync` for the interpreter seam.
    struct RecordingClock {
        inner: FakeClock,
        outcomes: StdArc<Mutex<Vec<WaitOutcome>>>,
    }

    impl RecordingClock {
        fn new(ticks: Vec<Tick>) -> Self {
            Self {
                inner: FakeClock::new(ticks),
                outcomes: StdArc::new(Mutex::new(Vec::new())),
            }
        }

        /// A clock whose [`Tick::Park`] blocks on `switch` rather than forever, so a
        /// **step body** (not just a trigger) can be held at a releasable barrier and
        /// let go at teardown. Mirrors [`FakeClock::parkable`].
        fn parkable(ticks: Vec<Tick>, switch: StdArc<crate::testutil::ParkSwitch>) -> Self {
            Self {
                inner: FakeClock::parkable(ticks, switch),
                outcomes: StdArc::new(Mutex::new(Vec::new())),
            }
        }

        fn outcomes(&self) -> StdArc<Mutex<Vec<WaitOutcome>>> {
            StdArc::clone(&self.outcomes)
        }
    }

    impl Clock for RecordingClock {
        fn now(&self) -> std::time::Instant {
            self.inner.now()
        }

        fn wait(&self, dur: Duration, stop: &StopToken) -> WaitOutcome {
            let outcome = self.inner.wait(dur, stop);
            self.outcomes
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(outcome);
            outcome
        }
    }

    /// A [`StepsRunner`] that runs each lifecycle body through a **real**
    /// [`Interpreter`](crate::eval::Interpreter), so a `sleep` in a `cleanup`
    /// body actually rides `Clock::wait(dur, &ctx.stop)` — the seam §6
    /// stop-awareness depends on. Unlike [`RecordingRunner`] (which fakes a body
    /// as one tagged record), this one *interprets* the body verbatim, which is
    /// what makes the drain stop-awareness observable end to end through the
    /// supervisor bracket. The shared [`RecordingClock`] records each `sleep`'s
    /// wait outcome; the in-memory [`MockFs`] records each `delete_file`.
    struct InterpRunner {
        commands: MockCommands,
        fs: StdArc<MockFs>,
        worker: MockWorker,
        worktrees: MockWorktrees,
        process: MockProcessGroups,
        clock: RecordingClock,
        unix: FakeUnixClock,
        workflows: Vec<Workflow>,
        agents: Vec<Agent>,
        sandboxes: Vec<(String, crate::sandbox::SandboxPolicy)>,
        skill_prep: crate::skills::SkillPrep,
    }

    impl InterpRunner {
        fn new(clock: RecordingClock) -> Self {
            Self::with_fs(clock, StdArc::new(MockFs::new()))
        }

        /// A runner over a **shared** filesystem. Each service gets its own
        /// `InterpRunner`, so only one shared `MockFs` makes `deleted()` a single
        /// ordered marker log across services — which is how a cross-service *ordering*
        /// claim becomes observable.
        fn with_fs(clock: RecordingClock, fs: StdArc<MockFs>) -> Self {
            Self {
                commands: MockCommands::new(),
                fs,
                worker: MockWorker::new(),
                worktrees: MockWorktrees::new(),
                process: MockProcessGroups::new(),
                clock,
                unix: FakeUnixClock::default(),
                workflows: Vec::new(),
                agents: Vec::new(),
                sandboxes: Vec::new(),
                skill_prep: crate::skills::SkillPrep::default(),
            }
        }

        /// A handle to the runner's filesystem, shared so a test can read the
        /// deletions a `cleanup`'s `delete_file` recorded after the supervisor
        /// has consumed the service.
        fn fs(&self) -> StdArc<MockFs> {
            StdArc::clone(&self.fs)
        }

        fn interp(&self) -> crate::eval::Interpreter<'_> {
            crate::eval::Interpreter::new(
                &self.worker,
                &self.commands,
                &*self.fs,
                &self.worktrees,
                &self.workflows,
                &self.agents,
                &self.process,
                &self.clock,
                &self.unix,
                &self.sandboxes,
                &self.skill_prep,
            )
        }
    }

    impl StepsRunner for InterpRunner {
        fn run_once(&self, base: &RunContext) -> Signal {
            // No on_trigger runs in these drain tests; an empty body proceeds.
            self.interp().run(&Body::default(), base).outcome
        }

        fn run_body(&self, base: &RunContext, body: &Body) -> Signal {
            // Interpret the lifecycle body for real against the supervisor-stamped
            // context, which carries this loop's stop (already flipped on drain).
            self.interp().run(body, base).outcome
        }
    }

    /// Build a service driven by an [`InterpRunner`], whose `cleanup` runs through
    /// a real interpreter. `ticks` script the **trigger's** drive-loop clock; the
    /// runner's own [`RecordingClock`] drives any `sleep` inside `init`/`cleanup`.
    fn interp_service(
        name: &str,
        runner: InterpRunner,
        ticks: Vec<Tick>,
        init: Body,
        cleanup: Body,
    ) -> SupervisedService {
        SupervisedService {
            name: name.to_string(),
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            runner: Arc::new(runner),
            clock: Arc::new(FakeClock::new(ticks)),
            init,
            cleanup,
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: SupervisedService::stdio_sink(),
            trace: SupervisedService::noop_trace(),
            queue: None,
        }
    }

    #[test]
    fn cleanup_sleep_on_graceful_drain_wakes_immediately_via_stop() {
        // §6 consequence (1): a `cleanup` with a long `sleep` runs on graceful
        // drain UNDER the run StopToken, already flipped — so the sleep's wait
        // returns Interrupted at once and the drain is never stalled. The cleanup
        // clock is scripted `UntilStop`, which blocks until the stop flips; on a
        // graceful drain the supervisor has already flipped this loop's token by
        // the time cleanup runs, so the wait returns immediately. A fresh/unflipped
        // token would block forever and hang the test — a pass proves the wiring.
        let clock = RecordingClock::new(vec![Tick::UntilStop]);
        let outcomes = clock.outcomes();
        let runner = InterpRunner::new(clock);
        let svc = interp_service(
            "svc",
            runner,
            // The trigger's loop ends on the graceful stop with no run.
            vec![Tick::UntilStop],
            Body::default(),
            // A long nominal duration: only the stop, not the clock, ends it.
            code_body(vec![sleep(Duration::from_secs(3600))]),
        );
        let supervisor = Supervisor::new(vec![svc]);
        let signals: Arc<dyn SignalSource + Send + Sync> = Arc::new(ScriptedSignals::new(1));
        let groups = MockProcessGroups::new();
        let notify = |_: &str| {};

        let outcome = supervisor.run(signals, &groups, &notify);

        assert_eq!(outcome, Shutdown::Graceful);
        assert!(!groups.killed(), "graceful drain must not kill_all");
        assert_eq!(
            *outcomes.lock().unwrap(),
            vec![WaitOutcome::Interrupted],
            "the cleanup sleep woke via stop, not by elapsing the full duration",
        );
    }

    #[test]
    fn cleanup_runs_non_waiting_steps_on_drain_then_exits_graceful() {
        // §6 / §5: cleanup's non-waiting work (a delete_file) still happens on a
        // graceful drain — the courtesy runs — and a following `sleep` returns
        // early under the flipped stop, so the drain is not stalled. The service
        // exits Graceful and is not killed. The delete is observed in the runner's
        // in-memory MockFs; the sleep's wake is observed via the recorded outcome.
        let clock = RecordingClock::new(vec![Tick::UntilStop]);
        let outcomes = clock.outcomes();
        let runner = InterpRunner::new(clock);
        let fs = runner.fs();
        let svc = interp_service(
            "svc",
            runner,
            vec![Tick::UntilStop],
            Body::default(),
            code_body(vec![
                // The courtesy delete is best-effort across a half-initialized
                // state, so it carries `force=true` — a missing `stale.lock`
                // no-ops rather than failing the cleanup code (ADR-0033 §6).
                marker("stale.lock"),
                sleep(Duration::from_secs(3600)),
            ]),
        );
        let supervisor = Supervisor::new(vec![svc]);
        let signals: Arc<dyn SignalSource + Send + Sync> = Arc::new(ScriptedSignals::new(1));
        let groups = MockProcessGroups::new();
        let notify = |_: &str| {};

        let outcome = supervisor.run(signals, &groups, &notify);

        assert_eq!(outcome, Shutdown::Graceful, "the courtesy runs, then exits");
        assert!(!groups.killed());
        assert_eq!(
            fs.deleted(),
            vec![std::path::PathBuf::from("/work/stale.lock")],
            "the non-waiting cleanup step (delete_file) ran on drain",
        );
        assert_eq!(
            *outcomes.lock().unwrap(),
            vec![WaitOutcome::Interrupted],
            "the sleep after delete_file woke via stop on drain",
        );
    }

    // ---- ADR-0024 observer seam --------------------------------------------

    use crate::testutil::RecordingReporter;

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

        supervisor.run(signals, &groups, &notify);

        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "armed:svc".to_string(),
                "run_started:svc".to_string(),
                "run_ok:svc".to_string(),
                "paused:svc:true".to_string(),
            ],
        );
    }

    #[test]
    fn reporter_sees_run_failed_on_a_faulting_run() {
        // A runner that faults its run yields service_armed → run_started →
        // run_failed (the decorator maps the fault Signal to run_failed).
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let runner = RecordingRunner::faulting_on("run");
        let svc = SupervisedService {
            name: "svc".to_string(),
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            runner: Arc::new(runner),
            clock: Arc::new(FakeClock::new(vec![Tick::Elapsed, Tick::UntilStop])),
            init: Body::default(),
            cleanup: Body::default(),
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: SupervisedService::stdio_sink(),
            trace: SupervisedService::noop_trace(),
            queue: None,
        };
        let supervisor = Supervisor::new(vec![svc]).with_reporter(reporter);
        let signals: Arc<dyn SignalSource + Send + Sync> = Arc::new(ScriptedSignals::new(1));
        let groups = MockProcessGroups::new();
        let notify = |_: &str| {};

        supervisor.run(signals, &groups, &notify);

        let seen = events.lock().unwrap();
        assert_eq!(seen[0], "armed:svc");
        assert_eq!(seen[1], "run_started:svc");
        assert!(
            seen[2].starts_with("run_failed:svc:"),
            "the fault Signal maps to run_failed, got {:?}",
            seen[2]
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

        supervisor.run(signals, &groups, &notify);

        // The operator's copy names the v2 slot (§1.4), byte for byte.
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
    /// `run_ok`/`run_failed` — a private recorder for this one assertion (per the
    /// single-exact-match-vector rule, not the shared `RecordingReporter`).
    #[derive(Default)]
    struct RunSpanRecorder {
        ok: Mutex<Option<Duration>>,
        failed: Mutex<Option<Duration>>,
    }

    impl Reporter for RunSpanRecorder {
        fn service_armed(&self, _service: &str) {}
        fn service_paused(&self, _service: &str, _paused: bool) {}
        fn service_stopping(&self, _service: &str) {}
        fn run_started(&self, _service: &str) {}
        fn step_entered(&self, _service: &str, _breadcrumb: &str) {}
        fn run_ok(&self, _service: &str, elapsed: Duration) {
            *self.ok.lock().unwrap() = Some(elapsed);
        }
        fn run_failed(&self, _service: &str, _reason: &str, elapsed: Duration) {
            *self.failed.lock().unwrap() = Some(elapsed);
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
            std::thread::sleep(Duration::from_millis(2));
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
            ControlHandle::new(control),
            "svc".to_string(),
            TraceHandle::noop(),
            false,
        )
    }

    #[test]
    fn run_once_facts_stamps_the_authoritative_run_span_on_a_clean_run() {
        // The one run bracket measures the span, hands it to `run_ok`, AND stamps it
        // onto the facts it returns — the returned duration *is* the reported one. The
        // inner runner's cost/turns/tokens aggregate rides through untouched.
        let recorder = Arc::new(RunSpanRecorder::default());
        let inner = Arc::new(CraftedFactsRunner(RunFacts {
            outcome: Signal::Proceed,
            duration: Duration::ZERO,
            cost: 1.25,
            turns: Some(4),
            tokens: Some(90),
            run_id: Some("260722-141802-card-IZBI0GeQ-1".into()),
        }));
        let runner = reporting_runner_over(inner, Arc::clone(&recorder));
        let facts = runner.run_once_facts(&base());

        assert_eq!(facts.outcome, Signal::Proceed);
        assert!(facts.duration > Duration::ZERO, "the run span is measured");
        let reported = recorder.ok.lock().unwrap().expect("run_ok carried a span");
        assert_eq!(
            facts.duration, reported,
            "returned span == the one reported"
        );
        assert!(recorder.failed.lock().unwrap().is_none(), "no run_failed");
        // The inner aggregate is preserved — only `duration` was stamped.
        assert!((facts.cost - 1.25).abs() < 1e-9, "cost {}", facts.cost);
        assert_eq!(facts.turns, Some(4));
        assert_eq!(facts.tokens, Some(90));
        // The run name the ServiceRunner stamped one layer down survives the bracket:
        // the two stamps are on disjoint fields (ADR-0064 as amended).
        assert_eq!(
            facts.run_id.as_deref(),
            Some("260722-141802-card-IZBI0GeQ-1")
        );
    }

    #[test]
    fn run_once_facts_stamps_the_span_and_reports_run_failed_on_a_fault() {
        // A faulting run routes the same measured span to `run_failed` and returns it
        // stamped, with the `Fault` outcome intact.
        let recorder = Arc::new(RunSpanRecorder::default());
        let inner = Arc::new(CraftedFactsRunner(RunFacts {
            outcome: Signal::Fault("boom".into()),
            duration: Duration::ZERO,
            cost: 0.0,
            turns: None,
            tokens: None,
            run_id: Some("260722-141802-card-IZBI0GeQ-2".into()),
        }));
        let runner = reporting_runner_over(inner, Arc::clone(&recorder));
        let facts = runner.run_once_facts(&base());

        assert!(
            matches!(facts.outcome, Signal::Fault(_)),
            "{:?}",
            facts.outcome
        );
        assert!(facts.duration > Duration::ZERO, "the run span is measured");
        let reported = recorder
            .failed
            .lock()
            .unwrap()
            .expect("run_failed carried a span");
        assert_eq!(
            facts.duration, reported,
            "returned span == the one reported"
        );
        assert!(
            recorder.ok.lock().unwrap().is_none(),
            "no run_ok on a fault"
        );
        // A faulting run still names itself, so an `on_fail` comment can point at the
        // run.log that holds the fault.
        assert_eq!(
            facts.run_id.as_deref(),
            Some("260722-141802-card-IZBI0GeQ-2")
        );
    }

    // ---- service `stop_on_error` seam --------------------------------------

    use crate::testutil::ScriptRunner;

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
        std::sync::mpsc::Receiver<ControlRequest>,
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
            ControlHandle::new(control),
            "svc".to_string(),
            TraceHandle::noop(),
            stop_on_error,
        );
        (runner, rx, sink, reporter)
    }

    /// Every command the rig's receiver holds, drained without blocking and rendered
    /// through `ServiceControl`'s own `Debug` (`Stop("svc")`) — the enum is not `PartialEq`
    /// (it carries an opaque recipe), and the hand-written `Debug` is exactly the
    /// variant-plus-service rendering these assertions are about.
    fn drain(rx: &std::sync::mpsc::Receiver<ControlRequest>) -> Vec<String> {
        rx.try_iter()
            .map(|req| format!("{:?}", req.command))
            .collect()
    }

    /// One faulted run under `stop_on_error true` enqueues **exactly one** `Stop`
    /// naming this service — the drive loops are untouched, so this one bracket is where
    /// every trigger kind's run acquires the policy.
    #[test]
    fn a_faulted_run_under_stop_on_error_enqueues_exactly_one_stop() {
        let inner = Arc::new(ScriptRunner::new([Signal::Fault(FAULT_REASON.to_string())]));
        let (runner, rx, _sink, reporter) = fault_stop_rig(inner, true);

        assert!(matches!(runner.run_once(&base()), Signal::Fault(_)));

        assert_eq!(drain(&rx), vec![r#"Stop("svc")"#.to_string()]);
        assert!(reporter.saw("run_failed:svc"), "{:?}", reporter.snapshot());
    }

    /// A run that proceeds or breaks enqueues nothing, however the flag is set —
    /// `Signal::Break` is a body's own early exit, not a fault.
    #[test]
    fn a_clean_or_breaking_run_under_stop_on_error_enqueues_nothing() {
        for signal in [Signal::Proceed, Signal::Break] {
            let inner = Arc::new(ScriptRunner::new([signal.clone()]));
            let (runner, rx, sink, reporter) = fault_stop_rig(inner, true);

            assert_eq!(runner.run_once(&base()), signal);

            assert_eq!(drain(&rx), Vec::<String>::new(), "no stop for {signal:?}");
            assert_eq!(sink.texts(), Vec::<String>::new(), "silent for {signal:?}");
            assert!(
                reporter.saw("run_ok:svc"),
                "{signal:?}: {:?}",
                reporter.snapshot()
            );
        }
    }

    /// The `false` twin of the two above — a faulted run without the flag is
    /// byte-for-byte today's run: the reporter still gets its `run_failed`, but the
    /// control channel and the service's sink both stay empty.
    #[test]
    fn a_faulted_run_without_stop_on_error_enqueues_nothing() {
        let inner = Arc::new(ScriptRunner::new([Signal::Fault(FAULT_REASON.to_string())]));
        let (runner, rx, sink, reporter) = fault_stop_rig(inner, false);

        assert!(matches!(runner.run_once(&base()), Signal::Fault(_)));

        assert_eq!(drain(&rx), Vec::<String>::new());
        assert_eq!(sink.texts(), Vec::<String>::new());
        assert!(reporter.saw("run_failed:svc"), "{:?}", reporter.snapshot());
    }

    /// The stop explains itself — exactly one line, on the service's own
    /// [`Stderr`](LogStream::Stderr) stream, tagged with the service and carrying the
    /// fault reason verbatim (embedded newline and all), so an operator can tell a
    /// fault-stopped card from one they stopped. Under the TUI that lands in the
    /// service's scrollback rather than on the alternate screen.
    #[test]
    fn the_fault_stop_writes_one_diagnostic_line_naming_the_reason() {
        let inner = Arc::new(ScriptRunner::new([Signal::Fault(FAULT_REASON.to_string())]));
        let (runner, _rx, sink, _reporter) = fault_stop_rig(inner, true);

        runner.run_once(&base());

        assert_eq!(
            sink.stream_texts(),
            vec![(
                LogStream::Stderr,
                format!("[svc] stopped after a faulted run: {FAULT_REASON}\n")
            )]
        );
    }

    /// `run` only, by construction. `run_body` — the one entry `init` and `cleanup`
    /// take — has no fault arm at all, so a lifecycle body that faults under
    /// `stop_on_error true` enqueues nothing and emits no run event. `init`'s own
    /// hardwired crash gate (ADR-0012 §5) is untouched and still the only policy there.
    #[test]
    fn an_init_or_cleanup_fault_under_stop_on_error_enqueues_nothing() {
        let inner = Arc::new(RecordingRunner::faulting_on("init"));
        let (runner, rx, sink, reporter) = fault_stop_rig(inner, true);

        for tag in ["init", "cleanup"] {
            let body = RecordingRunner::body(tag);
            let outcome = runner.run_body(&base(), &body);
            assert_eq!(
                matches!(outcome, Signal::Fault(_)),
                tag == "init",
                "{tag} faulted as scripted"
            );
        }

        assert_eq!(drain(&rx), Vec::<String>::new());
        assert_eq!(sink.texts(), Vec::<String>::new());
        assert_eq!(reporter.snapshot(), Vec::<String>::new());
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
            name: name.to_string(),
            autostart: true,
            stop_on_error,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            runner: Arc::new(runner),
            clock: Arc::new(FakeClock::new(ticks)),
            init: RecordingRunner::body("init"),
            cleanup: RecordingRunner::body("cleanup"),
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: Arc::clone(sink) as Arc<dyn LogSink>,
            trace: SupervisedService::noop_trace(),
            queue: None,
        }
    }

    /// An interval service whose `run` always
    /// faults runs **once** under `stop_on_error true`, runs `cleanup` exactly once,
    /// and parks `Stopped` — while its `false` twin, under one supervisor and the same
    /// always-faulting runner, chews through its whole scripted tick script. The twin is
    /// the load-bearing half: without it a bug that stopped *every* service after a fault
    /// would still pass.
    #[test]
    fn a_stop_on_error_service_whose_run_always_faults_parks_stopped_after_one_run() {
        let hot_runner = RecordingRunner::faulting_on("run");
        let hot_log = hot_runner.log();
        let hot_sink = RecordingSink::shared();
        let hot = fault_policy_service(
            "hot",
            hot_runner,
            // One run, then a park the enqueued `Stop` ends.
            vec![Tick::Elapsed, Tick::UntilStop],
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
        let supervisor = Supervisor::new(vec![hot, cold]).with_reporter(reporter);

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

        // The fault-stop lands without anyone asking for it: `hot` parks while the run
        // is still going, and `cold` keeps running right through it.
        wait_for(&events, "paused:hot:true");
        wait_for_count(&cold_log, "run", 3);

        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);

        assert_eq!(
            *hot_log.lock().unwrap(),
            vec!["init".to_string(), "run".to_string(), "cleanup".to_string()],
            "one run, and cleanup exactly once on the way out",
        );
        assert_eq!(
            *cold_log.lock().unwrap(),
            vec![
                "init".to_string(),
                "run".to_string(),
                "run".to_string(),
                "run".to_string(),
                "cleanup".to_string()
            ],
            "the `false` twin keeps running",
        );
        // And the stop explains itself in `hot`'s own scrollback — the twin's is silent.
        assert_eq!(
            hot_sink.stream_texts(),
            vec![(
                LogStream::Stderr,
                "[hot] stopped after a faulted run: scripted fault in run\n".to_string()
            )]
        );
        assert_eq!(cold_sink.texts(), Vec::<String>::new());
    }

    /// The flag survives a re-arm. The policy rides the retained
    /// [`ReportingRunner`] that `build_retained` wraps once, so a `Start` on a
    /// fault-stopped service re-runs `init`, runs, faults, and stops again — a second
    /// identical `init → run → cleanup` cycle, and a second diagnostic line.
    #[test]
    fn a_fault_stopped_service_re_arms_and_stops_again() {
        let runner = RecordingRunner::faulting_on("run");
        let log = runner.log();
        let sink = RecordingSink::shared();
        let svc = fault_policy_service(
            "svc",
            runner,
            // One run + one park per arm; the re-arm shares this clock's script.
            vec![
                Tick::Elapsed,
                Tick::UntilStop,
                Tick::Elapsed,
                Tick::UntilStop,
            ],
            true,
            &sink,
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

        wait_for(&events, "paused:svc:true");
        sender.send(ServiceControl::Start {
            name: "svc".into(),
            recipe: None,
        });
        wait_for_count(&events, "paused:svc:true", 2);

        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);

        assert_eq!(
            *log.lock().unwrap(),
            vec![
                "init".to_string(),
                "run".to_string(),
                "cleanup".to_string(),
                "init".to_string(),
                "run".to_string(),
                "cleanup".to_string()
            ],
        );
        assert_eq!(
            sink.texts(),
            vec!["[svc] stopped after a faulted run: scripted fault in run\n".to_string(); 2],
            "the re-armed service stopped on its own fault too",
        );
    }

    #[test]
    fn no_services_drains_immediately_on_interrupt() {
        let supervisor = Supervisor::new(Vec::new());
        let signals: Arc<dyn SignalSource + Send + Sync> = Arc::new(ScriptedSignals::new(1));
        let groups = MockProcessGroups::new();
        let notify = |_: &str| {};

        let outcome = supervisor.run(signals, &groups, &notify);

        assert_eq!(outcome, Shutdown::Graceful);
        assert!(!groups.killed());
    }

    #[test]
    fn quit_reports_paused_per_service_as_each_drains() {
        // ADR-0026 quit frame (AC#1 + AC#2): the graceful drain emits a terminal
        // `service_paused(true)` PER service as its thread joins — not one aggregate
        // event — so the TUI can settle each card on its own. Two services drain on the
        // first interrupt; the recorder must carry both `paused:a:true` AND `paused:b:true`.
        // Because `run` returns `Graceful` only once the `remaining` set empties, a
        // Graceful outcome with both reports present proves the per-service emission AND
        // that graceful is not reached before every drained service has joined (AC#2 — no
        // premature exit). Strict idle-before-busy ordering is a structural property of
        // the parallel joiners, not asserted here (it would be thread-timing flaky).
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let services = vec![
            service("a", vec![Tick::UntilStop]),
            service("b", vec![Tick::UntilStop]),
        ];
        let supervisor = Supervisor::new(services).with_reporter(reporter);
        let signals: Arc<dyn SignalSource + Send + Sync> = Arc::new(ScriptedSignals::new(1));
        let groups = MockProcessGroups::new();
        let notify = |_: &str| {};

        let outcome = supervisor.run(signals, &groups, &notify);

        assert_eq!(outcome, Shutdown::Graceful);
        assert!(!groups.killed(), "graceful drain must not kill_all");
        let seen = events.lock().unwrap();
        assert!(
            seen.iter().any(|e| e == "paused:a:true"),
            "service a settles per-service on drain, got {seen:?}",
        );
        assert!(
            seen.iter().any(|e| e == "paused:b:true"),
            "service b settles per-service on drain, got {seen:?}",
        );
    }

    // ---- ADR-0026 control seam: per-service start/stop ----------------------
    //
    // These drive the supervisor on a background thread (run blocks), issue control
    // commands on the channel, and gate global shutdown behind a releasable signal
    // so the control transitions happen deterministically *before* any drain.

    use crate::control::control_channel;

    /// A [`SignalSource`] that blocks every `next_interrupt` until `release` is
    /// called, then yields one interrupt per release — a controllable shutdown so a
    /// test can run control commands first, then end the run on demand.
    struct GatedSignals {
        pending: std::sync::Mutex<std::collections::VecDeque<Interrupt>>,
        woken: std::sync::Condvar,
        /// How many times `next_interrupt` has been entered: the forwarder entering it
        /// again means it has posted everything it read before.
        reads: AtomicUsize,
    }

    impl GatedSignals {
        fn new() -> Self {
            Self {
                pending: std::sync::Mutex::new(std::collections::VecDeque::new()),
                woken: std::sync::Condvar::new(),
                reads: AtomicUsize::new(0),
            }
        }

        /// Block until `next_interrupt` has been entered at least `n` times.
        #[track_caller]
        fn await_reads(&self, n: usize) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while self.reads.load(SeqCst) < n {
                assert!(std::time::Instant::now() < deadline, "{n} reads never came");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }

        /// Release one OS interrupt (the test's "send the shutdown signal now").
        fn release(&self) {
            self.raise(Interrupt::Signal);
        }

        /// Release one graceful quit request (a `daemon.quit()`, a self-update).
        fn request(&self) {
            self.raise(Interrupt::Request);
        }

        fn raise(&self, kind: Interrupt) {
            let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            p.push_back(kind);
            self.woken.notify_one();
        }
    }

    impl SignalSource for GatedSignals {
        fn next_interrupt(&self) -> Interrupt {
            self.reads.fetch_add(1, SeqCst);
            let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(kind) = p.pop_front() {
                    return kind;
                }
                p = self.woken.wait(p).unwrap_or_else(|e| e.into_inner());
            }
        }
    }

    /// Spin until `events` contains `needle`, up to a generous deadline (the control
    /// transition runs on the supervisor thread; the test polls its event log).
    fn wait_for(events: &std::sync::Arc<Mutex<Vec<String>>>, needle: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if events.lock().unwrap().iter().any(|e| e == needle) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {needle:?}; saw {:?}",
                *events.lock().unwrap()
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Spin until `events` contains at least `n` occurrences of `needle`, up to a
    /// generous deadline — the count-based sibling of [`wait_for`] (factors the
    /// open-coded `filter(...).count() == n` poll loops the control tests share).
    fn wait_for_count(events: &std::sync::Arc<Mutex<Vec<String>>>, needle: &str, n: usize) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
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
            std::thread::sleep(std::time::Duration::from_millis(5));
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
            name: "svc".to_string(),
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            runner: Arc::new(runner),
            clock: Arc::new(FakeClock::new(vec![Tick::Elapsed, Tick::UntilStop])),
            init: Body::default(),
            cleanup: StepLogRunner::body(&["cleanup"]),
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: SupervisedService::stdio_sink(),
            trace: SupervisedService::noop_trace(),
            queue: None,
        }
    }

    #[test]
    fn a_drain_winds_the_run_and_cleanup_down_without_cancelling_them() {
        // A graceful drain is "take no new work", not "abandon the work in hand": the
        // run in flight wakes from its interruptible wait but is **not cancelled**, so
        // the evaluator runs it to its end; and `cleanup` (a v2 `on_stop`) runs under
        // the same wound-down token, so every statement of it runs too (Decision 6).
        let runner = StopLevelRunner::new();
        let log = runner.log();
        let supervisor = Supervisor::new(vec![stop_level_service(runner)]);
        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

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
    fn a_control_stop_winds_the_run_and_cleanup_down_without_cancelling_them() {
        // A service stop drains exactly as a quit does (lang-v2 §19.7): the run in flight
        // wakes from its interruptible wait but is **not cancelled**, so the evaluator runs
        // it to its end and it decides its own outcome; `cleanup` (a v2 `on_stop`) runs
        // under the same wound-down token, so every statement of it runs too. The one seam
        // `afkd stop`, the dashboard's `x` and `daemon.stop(other)` share.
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

        wait_for(&log, "run: live");
        sender.send(ServiceControl::Stop("svc".into()));
        wait_for(&events, "paused:svc:true");
        assert_eq!(
            *log.lock().unwrap(),
            ["run: live", "run: wound down", "cleanup: wound down"],
        );
        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
    }

    #[test]
    fn a_control_restart_winds_the_run_down_then_re_arms() {
        // `afkd restart` drains exactly as a stop does: the run in flight is wound down,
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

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
    fn stop_drains_then_runs_cleanup_and_reports_paused() {
        // Stop(name) flips that service's stop → the drive returns → cleanup runs on
        // the service thread → the badge-driving `service_paused(true)` is reported.
        // The recorded body order ends in "cleanup"; the reporter shows "paused:..true".
        let runner = RecordingRunner::new();
        let log = runner.log();
        let svc = recording_service(
            "svc",
            runner,
            vec![Tick::UntilStop], // the drive parks until this service's stop flips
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

        // Wait until the service has armed, then stop it and wait for the pause.
        wait_for(&events, "armed:svc");
        sender.send(ServiceControl::Stop("svc".into()));
        wait_for(&events, "paused:svc:true");

        // The recorded lifecycle ran init then cleanup (no run), proving stop drained
        // into cleanup on that service's thread.
        assert_eq!(
            *log.lock().unwrap(),
            vec!["init".to_string(), "cleanup".to_string()],
        );

        // End the run globally.
        signals.release();
        let outcome = run.join().unwrap();
        assert_eq!(outcome, Shutdown::Graceful);
        assert!(!groups.killed());
        // Double-emit guard: the ordinary Running stop settles via `finish_stop` EXACTLY
        // once — the two new `NoOp`-arm settles must not leak onto the `Running` path.
        let seen = events.lock().unwrap().clone();
        assert_eq!(
            seen.iter().filter(|e| *e == "paused:svc:true").count(),
            1,
            "a Running Stop must settle exactly once; saw {seen:?}",
        );
    }

    #[test]
    fn stop_on_already_stopped_service_still_settles() {
        // Regression lock (card: badges stranded at `Stopping`). A Stop that lands on an
        // already-`Stopped` service still resolves its ack `NoOp`, but it must STILL emit
        // `service_paused(true)` — the TUI folds that event, not the ack, into a `Stopped`
        // settle, so without it an optimistic `Stopping` badge never clears. The first Stop
        // drains the `Running` service (settle #1); once it is provably `Stopped`, a second
        // Stop lands on the `prev => Stopped` arm and must produce settle #2.
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let (sender, inbox) = control_channel();
        let supervisor = Supervisor::new(vec![service("svc", vec![Tick::UntilStop])])
            .with_reporter(reporter)
            .with_control(Some(inbox));

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

        // Drain the Running service all the way to a settled `Stopped` (settle #1).
        wait_for(&events, "armed:svc");
        sender.send(ServiceControl::Stop("svc".into()));
        wait_for_count(&events, "paused:svc:true", 1);

        // A second Stop now lands on the already-`Stopped` service (the joiner has posted
        // `Event::Stopped` and set the state, since the settle emits only after that). It
        // must settle AGAIN — pre-fix the run loop parks and the badge wedges forever.
        sender.send(ServiceControl::Stop("svc".into()));
        wait_for_count(&events, "paused:svc:true", 2);

        signals.release();
        let outcome = run.join().unwrap();
        assert_eq!(outcome, Shutdown::Graceful);
        assert!(!groups.killed());
    }

    #[test]
    fn stop_on_unknown_service_settles() {
        // A Stop naming a service the supervisor never held resolves its ack `NoOp`, but it
        // must still emit `service_paused(true)` for that name — a front-end applies the
        // optimistic `Stopping` badge to whatever name it sent a Stop for, and only the
        // settle event clears it. Without the emit the ghost's badge would strand.
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let (sender, inbox) = control_channel();
        let supervisor = Supervisor::new(vec![service("svc", vec![Tick::UntilStop])])
            .with_reporter(reporter)
            .with_control(Some(inbox));

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

        wait_for(&events, "armed:svc");
        // A Stop for a name the supervisor never held: the unknown-service arm settles it.
        sender.send(ServiceControl::Stop("ghost".into()));
        wait_for(&events, "paused:ghost:true");

        signals.release();
        let outcome = run.join().unwrap();
        assert_eq!(outcome, Shutdown::Graceful);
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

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
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                "init".to_string(),
                "cleanup".to_string(),
                "init".to_string()
            ],
        );

        signals.release();
        let outcome = run.join().unwrap();
        assert_eq!(outcome, Shutdown::Graceful);
    }

    #[test]
    fn control_is_idempotent_double_stop_and_start_on_running_are_noops() {
        // Stop on an already-stopped service and Start on a running service are both
        // no-ops (guarding against a double-spawn / double-cleanup). A second Stop
        // records no extra cleanup; a Start on the still-running first service does
        // not re-run init.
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

        wait_for(&events, "armed:svc");
        // Start on a RUNNING service: no-op (no second init).
        sender.send(ServiceControl::Start {
            name: "svc".into(),
            recipe: None,
        });
        sender.send(ServiceControl::Stop("svc".into()));
        wait_for(&events, "paused:svc:true");
        // A second Stop on the already-stopped service: an ack no-op — no second cleanup
        // (it re-emits a settle, but that is idempotent and unasserted here; see
        // `stop_on_already_stopped_service_still_settles`).
        sender.send(ServiceControl::Stop("svc".into()));

        signals.release();
        let outcome = run.join().unwrap();
        assert_eq!(outcome, Shutdown::Graceful);
        // Exactly one init and one cleanup — the redundant Start/Stop changed nothing.
        assert_eq!(
            *log.lock().unwrap(),
            vec!["init".to_string(), "cleanup".to_string()],
        );
    }

    #[test]
    fn unknown_name_controls_are_inert() {
        // (A `Stop` on a ghost is NOT inert — it emits a settle so the front-end badge
        // can't strand; that contract is locked by `stop_on_unknown_service_settles`.)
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

        wait_for(&events, "armed:svc");
        // Controls naming an unknown service: each dispatches to nothing.
        sender.send(ServiceControl::Run {
            name: "ghost".into(),
        });
        sender.send(ServiceControl::Start {
            name: "ghost".into(),
            recipe: None,
        });
        sender.send(ServiceControl::Stop("svc".into()));
        wait_for(&events, "paused:svc:true");

        signals.release();
        let outcome = run.join().unwrap();
        assert_eq!(outcome, Shutdown::Graceful);
        // svc armed once, paused once, never re-armed/un-paused, never ran: the ghost
        // controls left it untouched.
        let seen = events.lock().unwrap();
        assert_eq!(seen.iter().filter(|e| *e == "armed:svc").count(), 1);
        assert_eq!(seen.iter().filter(|e| *e == "paused:svc:true").count(), 1);
        assert!(!seen.iter().any(|e| e == "paused:svc:false"));
        assert!(!seen.iter().any(|e| e.starts_with("run_started")));
        // init → cleanup only: no run, no re-arm.
        assert_eq!(
            *log.lock().unwrap(),
            vec!["init".to_string(), "cleanup".to_string()],
        );
    }

    #[test]
    fn a_start_mid_drain_of_a_service_the_quit_stopped_is_refused() {
        // ADR-0026 (2026-10-07): a quit starts no work in a service it has stopped. With no
        // run times both services share the one band, so the quit stops them together; a
        // `keeper` that parks forever holds the drain in-flight while the idle `drainer`
        // settles. A `Start{drainer}` sent mid-drain is refused — answered, so the caller
        // sees why — and never re-arms it; then a second interrupt still escalates to
        // `kill_all`.
        let drainer_runner = RecordingRunner::new();
        let drainer_log = drainer_runner.log();
        let drainer = recording_service(
            "drainer",
            drainer_runner,
            vec![Tick::UntilStop],
            RecordingRunner::body("init"),
            RecordingRunner::body("cleanup"),
            SandboxStack::default(),
        );
        // keeper parks (never draining) on a test-owned switch, released at teardown.
        let park = ParkSwitch::new();
        let keeper = parking_recording_service(
            "keeper",
            RecordingRunner::new(),
            vec![Tick::Park],
            RecordingRunner::body("init"),
            RecordingRunner::body("cleanup"),
            SandboxStack::default(),
            &park,
        );
        let reporter = Arc::new(StoppingRecorder::new());
        let events = reporter.events();
        let (sender, inbox) = control_channel();
        let supervisor = Supervisor::new(vec![drainer, keeper])
            .with_reporter(reporter)
            .with_control(Some(inbox));

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

        wait_for(&events, "armed:drainer");
        wait_for(&events, "armed:keeper");

        // First interrupt → drain. drainer settles to `Stopped`; keeper parks, holding the
        // drain in-flight.
        signals.release();
        wait_for(&events, "paused:drainer:true");

        // A `Start{drainer}` mid-drain: refused. Sent **with an ack**, which is what turns
        // "we waited a bit and nothing happened" into a positive observation, and orders
        // the second interrupt strictly after.
        let waiter_stop = StopToken::new();
        let (ack, waiter) = AckWaiter::pair(&waiter_stop);
        sender.send_request(ControlRequest {
            command: ServiceControl::Start {
                name: "drainer".into(),
                recipe: None,
            },
            ack: Some(ack),
            scope: ControlScope::One,
        });
        assert_eq!(
            waiter.wait(&FakeClock::new([]), &waiter_stop, None),
            LifecycleOutcome::Refused,
            "the drain must refuse a start of a service it stopped",
        );

        // Second interrupt → forced shutdown (still reachable during the drain).
        signals.release();
        let outcome = join_within(run, RUN_DEADLINE);
        assert_eq!(outcome, Shutdown::Forced);
        assert!(groups.killed(), "a second interrupt still forces kill_all");
        // The mid-drain Start was refused: drainer armed and ran init exactly once.
        assert_eq!(
            events
                .lock()
                .unwrap()
                .iter()
                .filter(|e| *e == "armed:drainer")
                .count(),
            1,
            "a mid-drain Start must not re-arm the draining service",
        );
        assert_eq!(
            drainer_log
                .lock()
                .unwrap()
                .iter()
                .filter(|e| *e == "init")
                .count(),
            1,
            "a mid-drain Start must not re-run init",
        );
        // Teardown: release the parked keeper (and its joiner) so no thread leaks.
        park.cancel();
    }

    #[test]
    fn global_shutdown_joins_a_control_started_service() {
        // A service stopped then started via control is back in the running table, so
        // the global interrupt's broadcast stops AND joins it like any other — the run
        // still drains gracefully (it does not hang or leak the re-armed thread).
        let runner = RecordingRunner::new();
        let svc = recording_service(
            "svc",
            runner,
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

        wait_for(&events, "armed:svc");
        sender.send(ServiceControl::Stop("svc".into()));
        wait_for(&events, "paused:svc:true");
        sender.send(ServiceControl::Start {
            name: "svc".into(),
            recipe: None,
        });
        wait_for(&events, "paused:svc:false");
        // Wait until the re-arm has armed again before the global shutdown.
        wait_for_count(&events, "armed:svc", 2);

        // Global graceful shutdown must stop + join the re-armed service.
        signals.release();
        let outcome = run.join().unwrap();
        assert_eq!(outcome, Shutdown::Graceful);
        assert!(!groups.killed());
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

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
            vec!["init-replacement".to_string()],
        );
        assert_eq!(
            *original_log.lock().unwrap(),
            vec!["init-original".to_string(), "cleanup".to_string()],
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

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
            vec!["init-replacement".to_string()],
        );
        // The original arms/inits once (the first boot) and cleans up on the restart drain —
        // never a second init.
        assert_eq!(
            *original_log.lock().unwrap(),
            vec!["init-original".to_string(), "cleanup".to_string()],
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
        // between. Pre-fix the restage swapped `spec`, so the run requested the replacement's
        // brand-new gate — which nobody waits on — and was silently dropped.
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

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
    fn restage_on_an_unknown_name_is_a_noop() {
        // A `Restage` naming no service is a defensive no-op: the staged recipe is dropped
        // without its init ever running, and no service appears.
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
        let ghost_runner = RecordingRunner::new();
        let ghost_log = ghost_runner.log();
        let ghost = recording_service(
            "ghost",
            ghost_runner,
            vec![Tick::UntilStop],
            RecordingRunner::body("init-ghost"),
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

        wait_for(&events, "armed:svc");
        sender.send(ServiceControl::Restage {
            name: "ghost".into(),
            recipe: Box::new(ghost),
        });
        // FIFO barrier: `probe` settling proves the unknown `Restage` was dispatched
        // (and dropped), so the empty log below is the no-op, not a race.
        barrier(&sender, &events);
        assert!(
            ghost_log.lock().unwrap().is_empty(),
            "Restage on an unknown name is a no-op: the staged recipe never runs"
        );

        signals.release();
        let outcome = run.join().unwrap();
        assert_eq!(outcome, Shutdown::Graceful);
        assert_eq!(
            *original_log.lock().unwrap(),
            vec!["init".to_string(), "cleanup".to_string()],
        );
    }

    #[test]
    fn insert_on_an_existing_name_is_a_noop() {
        // `Insert` naming an EXISTING service is a defensive no-op: it does not replace
        // or double-arm. The running service is untouched; the duplicate recipe is
        // dropped without its init ever running.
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

        wait_for(&events, "armed:svc");
        sender.send(ServiceControl::Insert(Box::new(dup)));
        // FIFO barrier: `probe` settling proves the duplicate `Insert` was dispatched
        // (and dropped), so the empty log below is the no-op, not a race.
        barrier(&sender, &events);
        assert!(
            dup_log.lock().unwrap().is_empty(),
            "Insert on an existing name is a no-op: the duplicate recipe never runs"
        );

        signals.release();
        let outcome = run.join().unwrap();
        assert_eq!(outcome, Shutdown::Graceful);
        // The original ran its single init → cleanup, unaffected by the dup Insert.
        assert_eq!(
            *original_log.lock().unwrap(),
            vec!["init".to_string(), "cleanup".to_string()],
        );
    }

    // ---- ADR-0026 P0-A: force-quit is reachable while a control-Stop join is pending --

    /// A [`StepsRunner`] whose **run** (`run_once`) blocks **ignoring the stop token**
    /// until a gate is released — the in-flight run that `child.wait()` models in the
    /// real system. Its `init`/`cleanup` (`run_body`) proceed immediately. This is the
    /// fixture that pins P0-A: a control `Stop` flips the token, but this run does not
    /// honor it, so the `Stop`'s join is *pending* — and the test proves the select loop
    /// still escalates a global interrupt to `kill_all` while that join hangs.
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
    const FLAG_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);

    /// Block until the boolean flag behind a `(Mutex<bool>, Condvar)` pair is set, within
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
    fn wait_flag_within(
        pair: &(Mutex<bool>, std::sync::Condvar),
        what: &str,
        deadline: std::time::Duration,
    ) {
        let (lock, cv) = pair;
        let expiry = std::time::Instant::now() + deadline;
        let mut set = lock.lock().unwrap_or_else(|p| p.into_inner());
        while !*set {
            assert!(
                std::time::Instant::now() < expiry,
                "the {what:?} handshake was never signalled within {deadline:?}",
            );
            set = cv
                .wait_timeout(set, std::time::Duration::from_millis(50))
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }

    /// Block until the fixture opens this gate. Deliberately **unbounded**, unlike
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
        let mut set = lock.lock().unwrap_or_else(|p| p.into_inner());
        while !*set {
            set = cv.wait(set).unwrap_or_else(|p| p.into_inner());
        }
    }

    /// Set the boolean flag behind a `(Mutex<bool>, Condvar)` pair and wake a waiter.
    fn set_flag(pair: &(Mutex<bool>, std::sync::Condvar)) {
        let (lock, cv) = pair;
        *lock.lock().unwrap_or_else(|p| p.into_inner()) = true;
        cv.notify_all();
    }

    impl StepsRunner for GatedRunner {
        fn run_once(&self, base: &RunContext) -> Signal {
            // Publish this loop's stop token (the one the trigger stamped on, which a
            // control `Stop` flips) *before* announcing the run, so the moment the test
            // observes `entered` it can already read the token to await the flip. Then
            // block on the gate — IGNORING the stop token entirely (a run that does not
            // drain cooperatively).
            *self.loop_stop.lock().unwrap_or_else(|p| p.into_inner()) = Some(base.stop.clone());
            set_flag(&self.entered);
            wait_gate(&self.gate);
            Signal::Proceed
        }

        fn run_body(&self, _base: &RunContext, _body: &Body) -> Signal {
            // init/cleanup proceed immediately — only the *run* hangs.
            Signal::Proceed
        }
    }

    /// Block until `stop` is flipped, with a generous bounded backstop so a wedged
    /// run (the OLD inline-join bug) surfaces as a failed assertion rather than an
    /// infinite hang. The **correctness** of the test never rides this deadline: the
    /// flip is the deterministic Stop-was-processed signal, and a flip that never
    /// comes is itself the failure. Returns `true` once flipped.
    fn await_stop_flip(stop: &StopToken) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !stop.is_stopped() {
            // A short, capped wait on the token itself (not a bare sleep): it returns
            // the instant the token flips, so there is no timing slack in the common
            // path — only the deadline guards against a never-flip.
            let _ = stop.wait_timeout(std::time::Duration::from_millis(50));
            if std::time::Instant::now() >= deadline {
                return false;
            }
        }
        true
    }

    #[test]
    fn a_never_signalled_handshake_fails_loudly_instead_of_parking() {
        // The [`join_within`] watchdog's sibling, for the handshake pairs: a rendezvous
        // the fixture never reaches must become a fast, named panic rather than the
        // unbounded park that wedged the nightly soak (libtest's 60s notice, no
        // assertion, then the outer `timeout` at 120s). A SHORT deadline keeps this quick.
        //
        // The three shapes every call site relies on: already set, set mid-wait (the
        // `notify_all` wake, which the deadline's poll loop must not swallow), never set.
        let ready = (Mutex::new(false), std::sync::Condvar::new());
        set_flag(&ready);
        wait_flag(&ready, "entered");

        let late = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let signaller = Arc::clone(&late);
        let hand = thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(20));
            set_flag(&signaller);
        });
        let waited = std::time::Instant::now();
        wait_flag(&late, "entered_a");
        assert!(
            waited.elapsed() < FLAG_DEADLINE,
            "a handshake signalled mid-wait returns on the wake, not on the deadline",
        );
        hand.join().unwrap();

        // Never signalled: the deadline fires. (The caught panic prints its message to
        // stderr — that is the loud failure, not a test failure.)
        let never = (Mutex::new(false), std::sync::Condvar::new());
        let short = std::time::Duration::from_millis(200);
        let parked = std::time::Instant::now();
        let watched = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            wait_flag_within(&never, "draining", short)
        }));
        let payload = watched.expect_err("a never-signalled handshake must panic, not park");
        assert!(
            parked.elapsed() < FLAG_DEADLINE,
            "the panic lands at the deadline it was given, not at some later one",
        );
        // A formatted `assert!` message is a `String`; a bare literal is a `&'static str`.
        // Read both, so a label that silently stopped being interpolated reports the
        // message it actually got rather than an empty one.
        let msg = payload
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| payload.downcast_ref::<&'static str>().copied())
            .unwrap_or("<non-string panic payload>");
        assert!(
            msg.contains("\"draining\"") && msg.contains("200ms"),
            "the panic names the handshake it waited on and its deadline, got {msg:?}",
        );
    }

    #[test]
    fn force_quit_reachable_while_a_control_stop_join_is_pending() {
        // P0-A: a control `Stop` on a service whose in-flight run IGNORES the stop must
        // NOT block the select loop. The old inline `handle.join()` would have wedged
        // the loop for the whole run — no Event::Interrupt processed, kill_all
        // unreachable. With the off-loaded joiner the loop stays in rx.recv(), so two
        // global interrupts still escalate to Forced/kill_all WHILE the Stop's join
        // hangs.
        //
        // STOP-FIRST ORDERING IS DETERMINISTIC (the load-bearing fix): the interrupts
        // and the `Stop` arrive on independent forwarder threads multiplexed onto one
        // mpsc, so without synchronization the interrupts could win the race and the
        // loop could escalate to Forced WITHOUT ever entering the (old, buggy) inline
        // join — passing even against the broken code. We close that hole by gating the
        // interrupts behind an *observable* signal that the `Stop` has truly been
        // processed: `dispatch_control` flips this service's `StopToken` synchronously
        // (before off-loading the joiner), and the in-flight run has published that
        // exact token. We `await_stop_flip` it, and only THEN release the interrupts —
        // which the `GatedSignals` cannot deliver before `release()` is called. So the
        // `Stop` is guaranteed processed (joiner in flight on the hung run) before any
        // interrupt is even produced. Against the OLD inline-join code the flip still
        // happens (it precedes the inline join), but the loop then wedges in
        // `handle.join()` on the never-returning run, so neither released interrupt is
        // ever processed and the run never escalates — the test deadlocks (caught by the
        // bounded backstop as a failure). Reaching Forced IS the proof of the off-load.
        let runner = GatedRunner::new();
        let entered = runner.entered_signal();
        let loop_stop = runner.loop_stop();
        let _gate = runner.gate(); // kept closed: the run (and thus the Stop join) hangs
        let svc = SupervisedService {
            name: "svc".to_string(),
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
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: SupervisedService::stdio_sink(),
            trace: SupervisedService::noop_trace(),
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

        // Wait until a run is actually in flight (and stuck on the gate). By the time
        // `entered` is set the run has already published this loop's stop token.
        wait_flag(&entered, "entered");
        let stop = loop_stop
            .lock()
            .unwrap_or_else(|p| p.into_inner())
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
    fn single_quit_waits_for_a_service_already_stopping() {
        // A single graceful `q` must WAIT for a service that
        // is already `Stopping` (its control-`Stop` join in flight) before completing —
        // the vacuous-completion barrier must not run while a stop is still draining.
        // With no service `Running` at quit time, today's code leaves `remaining` empty
        // and returns `Graceful` at once (the negative recv_timeout below fails against
        // it); under the fix the `Stopping` service is adopted into `remaining` and the
        // drain blocks on its in-flight join.
        let runner = GatedRunner::new();
        let entered = runner.entered_signal();
        let gate = runner.gate();
        let loop_stop = runner.loop_stop();
        let svc = SupervisedService {
            name: "svc".to_string(),
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            // One Elapsed → one run (which hangs on the gate). On gate-open the drive
            // sees the flipped stop on its next tick (UntilStop) and returns.
            clock: Arc::new(FakeClock::new(vec![Tick::Elapsed, Tick::UntilStop])),
            runner: Arc::new(runner),
            init: Body::default(),
            cleanup: Body::default(),
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: SupervisedService::stdio_sink(),
            trace: SupervisedService::noop_trace(),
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

        // The run thread hands its outcome back on an mpsc so the test can probe "not
        // returned yet" via `recv_timeout` WITHOUT joining (a join would block).
        let (done_tx, done_rx) = mpsc::channel();
        let run = thread::spawn(move || {
            let outcome = supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {});
            let _ = done_tx.send(outcome);
        });

        // A run is in flight and stuck on the gate; read this loop's stop token.
        wait_flag(&entered, "entered");
        let stop = loop_stop
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            .expect("the in-flight run publishes its loop stop before signalling entered");

        // Stop the service: its token flips and its join off-loads to a detached joiner
        // pending on the hung run. `await_stop_flip` proves it is provably `Stopping`,
        // with NO service `Running`.
        sender.send(ServiceControl::Stop("svc".into()));
        assert!(
            await_stop_flip(&stop),
            "the control-Stop must be dispatched (token flipped) before the single q",
        );

        // Exactly ONE interrupt: the single graceful `q`. The drain begins with the only
        // service already `Stopping`.
        signals.release();

        // NEGATIVE: while the gate is closed the in-flight stop cannot finish,
        // so the drain must NOT complete. The bounded timeout is only a backstop — the
        // fixed code is genuinely blocked and never completes; today's buggy code returns
        // `Graceful` near-instantly and this assertion catches it.
        assert!(
            done_rx
                .recv_timeout(std::time::Duration::from_millis(300))
                .is_err(),
            "single q must NOT return Graceful while a Stopping service's join is pending",
        );

        // Open the gate: the run returns, the drive sees the flipped stop and returns,
        // cleanup runs, the thread joins, the detached joiner posts `Event::Stopped(svc)`,
        // the drain removes it, settles its card once, `remaining` empties → `Graceful`.
        set_flag(&gate);

        // POSITIVE: the drain completes gracefully once the pending join finishes
        // (generous backstop against a wedge).
        let outcome = done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the drain must complete once the pending stop-join finishes");
        assert_eq!(outcome, Shutdown::Graceful);
        run.join().unwrap();

        // The adopted `Stopping` service settles exactly once (no double-settle via
        // `finish_stop`, which does not run during the drain).
        let seen = events.lock().unwrap();
        assert_eq!(
            seen.iter().filter(|e| *e == "paused:svc:true").count(),
            1,
            "the drained Stopping service settles exactly once, got {seen:?}",
        );
        assert!(!groups.killed(), "single graceful q must not kill");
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
            name: "A".to_string(),
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            clock: Arc::new(FakeClock::new(vec![Tick::Elapsed, Tick::UntilStop])),
            runner: Arc::new(runner_a),
            init: Body::default(),
            cleanup: Body::default(),
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: SupervisedService::stdio_sink(),
            trace: SupervisedService::noop_trace(),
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
            let outcome = supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {});
            let _ = done_tx.send(outcome);
        });

        // A's run is in flight and stuck on the gate; Stop A so it is provably
        // `Stopping` (join pending) while B is still `Running`.
        wait_flag(&entered_a, "entered_a");
        let stop_a = loop_stop_a
            .lock()
            .unwrap_or_else(|p| p.into_inner())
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
        // NOT completed — it still waits for the `Stopping` A. Today's code returns
        // `Graceful` after B and fails this assertion.
        assert!(
            done_rx
                .recv_timeout(std::time::Duration::from_millis(300))
                .is_err(),
            "the drain must keep waiting for the Stopping service A after B has drained",
        );

        // Release A's gate: its run returns, the drive returns, cleanup runs, the thread
        // joins, the detached joiner posts `Event::Stopped(A)`, `remaining` empties.
        set_flag(&gate_a);
        let outcome = done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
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
            self.events.lock().unwrap().push("draining".to_string());
        }
        fn run_started(&self, _service: &str) {}
        fn step_entered(&self, _service: &str, _breadcrumb: &str) {}
        fn run_ok(&self, _service: &str, _elapsed: std::time::Duration) {}
        fn run_failed(&self, _service: &str, _reason: &str, _elapsed: std::time::Duration) {}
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
            name: "A".to_string(),
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            clock: Arc::new(FakeClock::new(vec![Tick::Elapsed, Tick::UntilStop])),
            runner: Arc::new(runner_a),
            init: Body::default(),
            cleanup: Body::default(),
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: SupervisedService::stdio_sink(),
            trace: SupervisedService::noop_trace(),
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
            let outcome = supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {});
            let _ = done_tx.send(outcome);
        });

        // A's run is in flight and stuck on the gate; Stop A so it is provably `Stopping`
        // (join pending) BEFORE the drain runs — its `Stopping` arm must not emit.
        wait_flag(&entered_a, "entered_a");
        let stop_a = loop_stop_a
            .lock()
            .unwrap_or_else(|p| p.into_inner())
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
            .recv_timeout(std::time::Duration::from_secs(5))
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
        // The generic drain edge announces itself exactly once (fed to `afkd top` as
        // `Meta::Quitting`) — at the interrupt→drain boundary, regardless of which signal
        // raised it.
        assert_eq!(
            seen.iter().filter(|e| **e == "draining").count(),
            1,
            "the drain edge must emit `draining` exactly once, got {seen:?}",
        );
        assert!(!groups.killed(), "a graceful drain must not kill");
    }

    // ---- ADR-0026 (2026-10-07): a quit stops services in bands by run time, slowest first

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
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }

        /// Let the busy probe's run end.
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
            name: name.to_string(),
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

        fn wait(&self, _dur: std::time::Duration, stop: &StopToken) -> crate::clock::WaitOutcome {
            stop.wait_timeout(std::time::Duration::from_millis(5))
        }
    }

    /// The run times the quit fixture orders by: each service's last run, in memory.
    struct FixedTimes(HashMap<String, std::time::Duration>);

    impl FixedTimes {
        fn new(times: &[(&str, std::time::Duration)]) -> Arc<Self> {
            Arc::new(Self(
                times
                    .iter()
                    .map(|(name, time)| (name.to_string(), *time))
                    .collect(),
            ))
        }
    }

    impl RunTimes for FixedTimes {
        fn recorded(&self, _service: &str, _n: usize) -> Vec<std::time::Duration> {
            Vec::new()
        }

        fn last(&self, service: &str) -> Option<std::time::Duration> {
            self.0.get(service).copied()
        }
    }

    const HOURS_3: std::time::Duration = std::time::Duration::from_secs(3 * 3600);
    const MINUTES_45: std::time::Duration = std::time::Duration::from_secs(45 * 60);
    const MINUTE_1: std::time::Duration = std::time::Duration::from_secs(60);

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
            self.push("draining".to_string());
        }
        fn service_next_run(&self, service: &str, remaining: Option<std::time::Duration>) {
            let some = if remaining.is_some() { "some" } else { "none" };
            self.push(format!("next_run:{service}:{some}"));
        }
        fn run_started(&self, service: &str) {
            self.push(format!("run_started:{service}"));
        }
        fn step_entered(&self, _service: &str, _breadcrumb: &str) {}
        fn run_ok(&self, _service: &str, _elapsed: std::time::Duration) {}
        fn run_failed(&self, _service: &str, _reason: &str, _elapsed: std::time::Duration) {}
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
        /// Spawn `services` under a gated interrupt with `reporter`, `active_runs`, the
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
                        lock(&notes_for_run).push(line.to_string());
                    }
                };
                supervisor.run(sig_for_run, groups_for_run.as_ref(), &notify)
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

        /// Send `command` with an ack and wait for its answer.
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
        // The slowest first. `slow` (3h, a run in flight) is the slowest
        // band and stops first; `medium` (45m) and `fast` (1m) stay up, idle with their
        // real state, until every service before them has settled `stopped`.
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
            std::thread::sleep(std::time::Duration::from_millis(5));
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
    fn a_detached_keeper_stops_after_every_bucket_and_the_drain_is_graceful() {
        // `brain` keeps a bot alive outside afkd and has no run time — which alone would
        // put it in the slowest band. It stops last, after every band, whatever its time.
        let log = Arc::new(Mutex::new(Vec::new()));
        let active_runs = ActiveRuns::new();
        let (brain, _) = quit_probe_service("brain", &log, Drive::Idle);
        let (slow, slow_probe) =
            quit_probe_service("slow", &log, Drive::Busy(Arc::clone(&active_runs)));
        let (fast, _) = quit_probe_service("fast", &log, Drive::Idle);
        let times = FixedTimes::new(&[("slow", HOURS_3), ("fast", MINUTE_1)]);
        let (rig, run) = QuitRig::spawn(
            vec![brain, slow, fast],
            &QuitRecorder::new(),
            &active_runs,
            times,
            MockProcessGroups::new().with_detached("brain"),
        );
        wait_flag(&slow_probe.entered, "slow entered");
        wait_for(&rig.events, "armed:brain");
        wait_for(&rig.events, "armed:fast");

        rig.signals.release();
        wait_for(&rig.events, "stopping:slow");
        assert!(!rig.seen("stopping:brain"), "the keeper stays up");
        assert_eq!(log_count(&log, "brain: cleanup"), 0);

        slow_probe.open();
        assert_eq!(join_within(run, RUN_DEADLINE), Shutdown::Graceful);
        assert!(!rig.groups.killed());
        assert!(rig.index("paused:fast:true") < rig.index("stopping:brain"));
        assert!(log_index(&log, "fast: cleanup") < log_index(&log, "brain: cleanup"));
        assert_eq!(
            rig.notes(),
            [
                "quit: stopping over 2h - slow",
                "quit: stopping under 5m - fast",
                "quit: stopping last (keeps a detached process) - brain",
            ],
        );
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
            std::thread::sleep(std::time::Duration::from_millis(5));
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
            std::thread::sleep(std::time::Duration::from_millis(5));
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
        let (long, long_probe) = quit_probe_service("long", &log, Drive::Idle);
        let (mid, mid_probe) =
            quit_probe_service("mid", &log, Drive::Busy(Arc::clone(&active_runs)));
        let times = FixedTimes::new(&[("long", HOURS_3), ("mid", MINUTES_45)]);
        let (rig, run) = QuitRig::spawn(
            vec![long, mid],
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
            std::thread::sleep(std::time::Duration::from_millis(5));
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
        // A second graceful request — another `daemon.quit()`, a second self-update, the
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
            name: "svc".to_string(),
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            clock: Arc::new(FakeClock::new(vec![Tick::Elapsed, Tick::UntilStop])),
            runner: Arc::new(runner),
            init: Body::default(),
            cleanup: Body::default(),
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: SupervisedService::stdio_sink(),
            trace: SupervisedService::noop_trace(),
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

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
    fn control_stop_while_stopping_does_not_re_announce() {
        // A second control-`Stop` that arrives while the service is already `Stopping`
        // (its off-loaded join pending on a gated run) hits the `Stopping` arm and emits
        // NOTHING — no double-announce. Two Stops back-to-back while gated: the first flips
        // `Running → Stopping` and announces, the second is silent. Deterministic — by
        // run-end both controls are processed (mirrors `second_stop_while_draining_is_a_noop`),
        // and whichever arm the second lands on (`Stopping` or already-`Stopped`) emits no
        // `service_stopping`, so the count stays 1 regardless of ordering.
        let runner = GatedRunner::new();
        let entered = runner.entered_signal();
        let gate = runner.gate();
        let svc = SupervisedService {
            name: "svc".to_string(),
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            clock: Arc::new(FakeClock::new(vec![Tick::Elapsed, Tick::UntilStop])),
            runner: Arc::new(runner),
            init: Body::default(),
            cleanup: Body::default(),
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: SupervisedService::stdio_sink(),
            trace: SupervisedService::noop_trace(),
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

        // A run is in flight and stuck on the gate.
        wait_flag(&entered, "entered");
        // First Stop flips the token (`Running → Stopping`) and announces; second Stop
        // arrives while still draining and must be silent.
        sender.send(ServiceControl::Stop("svc".into()));
        sender.send(ServiceControl::Stop("svc".into()));

        // Release the gate so the run returns, the thread joins, and paused:true settles.
        set_flag(&gate);
        wait_for(&events, "paused:svc:true");

        signals.release();
        let outcome = run.join().unwrap();
        assert_eq!(outcome, Shutdown::Graceful);
        assert!(!groups.killed());
        // Exactly one announcement — the second Stop while `Stopping` re-announced nothing.
        let seen = events.lock().unwrap().clone();
        assert_eq!(
            seen.iter().filter(|e| *e == "stopping:svc").count(),
            1,
            "a second Stop while draining must not re-announce; saw {seen:?}",
        );
    }

    #[test]
    fn control_stop_on_restarting_does_not_re_announce_stopping() {
        // The `Restart` `Running` arm announces its drain at
        // the token flip, so a control-`Stop` that then finds the service `Restarting`
        // downgrades it to `Stopping` **silently** — the card already reads `Stopping` and a
        // second emit would be the re-announce the already-`Stopping` arm beside it refuses.
        // We `Restart` a service with a gated run (→ `Restarting`, join pending, announced),
        // await that announcement so the Stop is guaranteed to find `Restarting`, then `Stop`
        // (→ downgrade, silent), and finally release so it parks `Stopped` (no re-arm).
        let runner = GatedRunner::new();
        let entered = runner.entered_signal();
        let gate = runner.gate();
        let loop_stop = runner.loop_stop();
        let svc = SupervisedService {
            name: "svc".to_string(),
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            clock: Arc::new(FakeClock::new(vec![Tick::Elapsed, Tick::UntilStop])),
            runner: Arc::new(runner),
            init: Body::default(),
            cleanup: Body::default(),
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: SupervisedService::stdio_sink(),
            trace: SupervisedService::noop_trace(),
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

        // A run is in flight and stuck on the gate; Restart flips the token and off-loads
        // the join → state is `Restarting`, and its `Running` arm announces the drain.
        wait_flag(&entered, "entered");
        let stop = loop_stop
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            .expect("the in-flight run publishes its loop stop before signalling entered");
        sender.send(ServiceControl::Restart { name: "svc".into() });
        assert!(
            await_stop_flip(&stop),
            "the Restart must be dispatched (token flipped) before the Stop is sent",
        );
        // The drain is announced by the `Restart` arm itself, once — and waiting on it is
        // also what guarantees the Stop below finds a `Restarting` entry.
        wait_for(&events, "stopping:svc");
        let seen = events.lock().unwrap().clone();
        assert_eq!(
            seen.iter().filter(|e| *e == "stopping:svc").count(),
            1,
            "the Restart Running arm announces its drain exactly once; saw {seen:?}",
        );

        // Stop now finds `Restarting` → downgrades to `Stopping`, silently. A silent arm
        // publishes no edge to wait on, so `dispatched` is the barrier that replaces the one
        // the old body got for free from waiting on the Stop's own announcement: it proves
        // the downgrade has run through `dispatch_control` before anything below, so the
        // count is a real assertion rather than a race the joiner could win.
        sender.send(ServiceControl::Stop("svc".into()));
        dispatched(&sender);
        let seen = events.lock().unwrap().clone();
        assert_eq!(
            seen.iter().filter(|e| *e == "stopping:svc").count(),
            1,
            "the Stop that downgrades a Restarting service must not re-announce; saw {seen:?}",
        );

        // Release the gate: the run returns, the thread joins, and the surviving `Stopping`
        // parks `Stopped` (the downgrade cancelled the re-arm) → paused:true. Still one
        // announcement: nothing on the settle path re-announces it either.
        set_flag(&gate);
        wait_for(&events, "paused:svc:true");
        let seen = events.lock().unwrap().clone();
        assert_eq!(
            seen.iter().filter(|e| *e == "stopping:svc").count(),
            1,
            "the park must not re-announce the drain either; saw {seen:?}",
        );

        signals.release();
        let outcome = run.join().unwrap();
        assert_eq!(outcome, Shutdown::Graceful);
        assert!(!groups.killed());
    }

    #[test]
    fn stop_emits_paused_only_after_the_join_completes() {
        // P0-A flow detail: `service_paused(true)` is reported only AFTER the off-loaded
        // join completes (via Event::Stopped), never synchronously at Stop dispatch. We
        // gate the run closed, send Stop (the join is pending → NO paused yet), assert
        // paused is absent, then release the gate so the run returns, the thread joins,
        // and paused:true finally appears.
        let runner = GatedRunner::new();
        let entered = runner.entered_signal();
        let gate = runner.gate();
        let svc = SupervisedService {
            name: "svc".to_string(),
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            clock: Arc::new(FakeClock::new(vec![Tick::Elapsed, Tick::UntilStop])),
            runner: Arc::new(runner),
            init: Body::default(),
            cleanup: Body::default(),
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: SupervisedService::stdio_sink(),
            trace: SupervisedService::noop_trace(),
            queue: None,
        };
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

        // A run is in flight and stuck on the gate.
        wait_flag(&entered, "entered");
        sender.send(ServiceControl::Stop("svc".into()));

        // The join is pending (the run still holds on the gate): paused:true must NOT
        // have been emitted yet. The FIFO barrier proves the `Stop` above was dispatched,
        // so the absence below is the deferral, not a race.
        barrier(&sender, &events);
        assert!(
            !events
                .lock()
                .unwrap()
                .iter()
                .any(|e| e == "paused:svc:true"),
            "paused must NOT be reported before the join completes; saw {:?}",
            *events.lock().unwrap()
        );

        // Release the gate: the run returns, the drive sees the flipped stop on its
        // next tick (UntilStop) and returns, cleanup runs, the thread joins, and the
        // off-loaded joiner posts Event::Stopped → paused:true is emitted THEN.
        set_flag(&gate);
        wait_for(&events, "paused:svc:true");

        // End the run.
        signals.release();
        let outcome = run.join().unwrap();
        assert_eq!(outcome, Shutdown::Graceful);
        assert!(!groups.killed());
    }

    // ---- ADR-0026 restart-without-reload "byte-for-byte" + Stopping no-op -----

    #[test]
    fn restart_without_reload_replays_the_identical_init_and_event_stream() {
        // OQ3: "restart WITHOUT reload = byte-for-byte" made falsifiable. The `r`-key
        // restart is Stop → Start{recipe:None} (a `ServiceControl::Restart` variant now
        // exists for lifecycle steps, ADR-0052 §5, but the front-end path deliberately
        // does not use it yet; `r` re-arms from the RETAINED spec, ADR-0026/0028).
        // Observable equality is DEFINED here as:
        //   (1) an identical `init` → run side-effect sequence on the runner, and
        //   (2) an identical emitted run ServiceEvent stream,
        // across the pre-stop arm and the post-restart arm of the SAME retained spec.
        // The shared FakeClock script gives each arm one Elapsed run then a park, so
        // each arm runs exactly `init, run` (then `cleanup` on its stop).
        let runner = RecordingRunner::new();
        let log = runner.log();
        let svc = recording_service(
            "svc",
            runner,
            // Two arms, each: Elapsed (one run) then UntilStop (park until this
            // arm's stop). The script is shared across re-arms via the retained spec.
            vec![
                Tick::Elapsed,
                Tick::UntilStop,
                Tick::Elapsed,
                Tick::UntilStop,
            ],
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

        // Arm 1: wait for its single run to complete, then Stop (drain → cleanup).
        wait_for_count(&events, "run_ok:svc", 1);
        sender.send(ServiceControl::Stop("svc".into()));
        wait_for(&events, "paused:svc:true");

        // Restart WITHOUT reload: re-arm from the retained spec (recipe: None).
        sender.send(ServiceControl::Start {
            name: "svc".into(),
            recipe: None,
        });
        wait_for(&events, "paused:svc:false");
        // Arm 2: wait for ITS single run to complete (second run_ok overall).
        wait_for_count(&events, "run_ok:svc", 2);

        // Global shutdown drains arm 2 (its cleanup runs on the way down).
        signals.release();
        let outcome = run.join().unwrap();
        assert_eq!(outcome, Shutdown::Graceful);

        // (1) Identical init→run→cleanup side-effect sequence in BOTH arms.
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                "init".to_string(),
                "run".to_string(),
                "cleanup".to_string(),
                "init".to_string(),
                "run".to_string(),
                "cleanup".to_string(),
            ],
            "the restarted arm replays the same init→run→cleanup as the first arm",
        );

        // (2) Identical emitted run event stream: the run cycle each arm emitted is
        // exactly [run_started, run_ok], so the first half equals the second half.
        let runs: Vec<String> = events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.starts_with("run_started:svc") || e.starts_with("run_ok:svc"))
            .cloned()
            .collect();
        assert_eq!(
            runs,
            vec![
                "run_started:svc".to_string(),
                "run_ok:svc".to_string(),
                "run_started:svc".to_string(),
                "run_ok:svc".to_string(),
            ],
        );
        let (first_arm, second_arm) = runs.split_at(runs.len() / 2);
        assert_eq!(
            first_arm, second_arm,
            "restart-without-reload emits a byte-for-byte identical run event stream",
        );
    }

    #[test]
    fn second_stop_while_draining_is_a_noop() {
        // A no-op control the already-Stopped idempotence test does NOT reach: a
        // second `Stop` that arrives while the service is still DRAINING (state
        // `Stopping`, its off-loaded join pending on a gated run). `dispatch_control`
        // only transitions a `Running` entry; a `Stopping` one is restored untouched,
        // so no second joiner spawns and `service_paused(true)` is emitted exactly
        // once. We gate the run to pin the service in `Stopping` deterministically.
        let runner = GatedRunner::new();
        let entered = runner.entered_signal();
        let gate = runner.gate();
        let svc = SupervisedService {
            name: "svc".to_string(),
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            clock: Arc::new(FakeClock::new(vec![Tick::Elapsed, Tick::UntilStop])),
            runner: Arc::new(runner),
            init: Body::default(),
            cleanup: Body::default(),
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: SupervisedService::stdio_sink(),
            trace: SupervisedService::noop_trace(),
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

        // A run is in flight and stuck on the gate.
        wait_flag(&entered, "entered");
        // First Stop: flips the token, off-loads the join (which blocks on the gated
        // run) → state is `Stopping`. Second Stop arrives while still draining.
        sender.send(ServiceControl::Stop("svc".into()));
        sender.send(ServiceControl::Stop("svc".into()));
        // Both Stops are only *sent*; barrier until they are **dispatched**. The gate is
        // still closed, so no settle can have happened yet — which pins the second Stop
        // onto a `Stopping` entry, the precise claim this test's name makes. Without the
        // barrier the settle can overtake the forwarder, the second Stop lands on
        // `Stopped`, and that arm deliberately re-emits `service_paused(true)` for the
        // front-end badge fold — a second `paused:svc:true`, and a red for the wrong
        // reason.
        dispatched(&sender);

        // Release the gate so the run returns, the drive sees the flipped stop and
        // returns, cleanup runs, the thread joins, and paused:true is emitted.
        set_flag(&gate);
        wait_for(&events, "paused:svc:true");

        signals.release();
        let outcome = join_within(run, RUN_DEADLINE);
        assert_eq!(outcome, Shutdown::Graceful);
        assert!(!groups.killed());
        // Exactly one pause — the second Stop while Stopping changed nothing (no
        // second joiner, no double cleanup transition). Snapshot first: an `assert_eq!`
        // holds its scrutinee's guard into the failure arm, so locking again for the
        // message would self-deadlock instead of failing.
        let seen = events.lock().unwrap().clone();
        assert_eq!(
            seen.iter().filter(|e| *e == "paused:svc:true").count(),
            1,
            "a second Stop while draining must not re-pause; saw {seen:?}",
        );
    }

    // ---- ADR-0026 quit frame: an already-stopped service contributes nothing ---------

    #[test]
    fn already_stopped_service_contributes_nothing_to_the_drain() {
        // AC#5b (and, by the shared `Stopped`/`Stopping` code arms, AC#5a/AC#5c): a
        // service already fully `Stopped` at quit carries no handle and is NOT inserted
        // into the drain's `remaining`, so it neither blocks completion nor settles twice.
        // We deterministically `Stop(a)` and wait until it is fully `Stopped`
        // (`paused:a:true`), then release the interrupt so a still-`Running` service `b`
        // drains. The run is `Graceful`, `b` settles (`paused:b:true`), and there is
        // exactly ONE `paused:a:true` — the drain added no second settle for `a`.
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let (sender, inbox) = control_channel();
        let supervisor = Supervisor::new(vec![
            service("a", vec![Tick::UntilStop]),
            service("b", vec![Tick::UntilStop]),
        ])
        .with_reporter(reporter)
        .with_control(Some(inbox));

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

        // Stop `a` and wait until its off-loaded join has fully settled it to `Stopped`.
        sender.send(ServiceControl::Stop("a".into()));
        wait_for(&events, "paused:a:true");

        // Now end the run: `b` is still `Running`, so the drain takes only its handle;
        // `a` (already `Stopped`) contributes nothing to `remaining`.
        signals.release();
        let outcome = run.join().unwrap();

        assert_eq!(outcome, Shutdown::Graceful);
        assert!(!groups.killed(), "graceful drain must not kill_all");
        let seen = events.lock().unwrap();
        assert!(
            seen.iter().any(|e| e == "paused:b:true"),
            "the still-running b settles on the drain, got {seen:?}",
        );
        assert_eq!(
            seen.iter().filter(|e| *e == "paused:a:true").count(),
            1,
            "the already-stopped a settles exactly once (no drain double-settle); saw {seen:?}",
        );
    }

    // ---- Concurrency audit: no two arms of a service ever overlap ----------------

    /// A test-only [`StepsRunner`] that does two jobs for the concurrency audit
    /// (docs/archive/concurrency-audit-service-lifecycle.md sec. b/c):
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
            *self.loop_stop.lock().unwrap_or_else(|p| p.into_inner()) = Some(base.stop.clone());
            self.bump();
            set_flag(&self.entered);
            wait_gate(&self.gate);
            self.active.fetch_sub(1, SeqCst);
            Signal::Proceed
        }

        fn run_body(&self, _base: &RunContext, _body: &Body) -> Signal {
            self.bump();
            std::thread::yield_now();
            self.active.fetch_sub(1, SeqCst);
            Signal::Proceed
        }
    }

    #[test]
    fn no_two_arms_overlap_under_control_spam() {
        // The concurrency-audit lock (sec. b/c of
        // docs/archive/concurrency-audit-service-lifecycle.md):
        // a single service never has two runner bodies (init / run / cleanup, across arms)
        // live at once — not under a re-arm that races an unfinished arm, and not under
        // repeated Stop/Start spam (the Stopped -> Start -> Running -> Stop ABA path).
        let runner = OverlapGuardRunner::new();
        let overlapped = runner.overlapped_flag();
        let active = runner.active_counter();
        let entered = runner.entered_signal();
        let gate = runner.gate();
        let loop_stop = runner.loop_stop();
        let svc = SupervisedService {
            name: "svc".to_string(),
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
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: SupervisedService::stdio_sink(),
            trace: SupervisedService::noop_trace(),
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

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
            .unwrap_or_else(|p| p.into_inner())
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
    fn count_of(events: &std::sync::Arc<Mutex<Vec<String>>>, needle: &str) -> usize {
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
    fn lifecycle_of(events: &std::sync::Arc<Mutex<Vec<String>>>, service: &str) -> Vec<String> {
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

    /// Build a service whose *run* blocks on `runner`'s gate, so a control can be
    /// dispatched with the service pinned mid-run (its join necessarily still pending).
    fn gated_service(name: &str, runner: GatedRunner) -> SupervisedService {
        SupervisedService {
            name: name.to_string(),
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            clock: Arc::new(FakeClock::new(vec![Tick::Elapsed, Tick::UntilStop])),
            runner: Arc::new(runner),
            init: Body::default(),
            cleanup: Body::default(),
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: SupervisedService::stdio_sink(),
            trace: SupervisedService::noop_trace(),
            queue: None,
        }
    }

    /// An idle, never-running service that exists only to be [`barrier`]'d against.
    fn probe_service() -> SupervisedService {
        service("probe", vec![Tick::UntilStop])
    }

    /// Stop the idle `probe` service and block until it settles — a **FIFO barrier**, not
    /// a sleep. One supervisor loop dispatches the single control stream in order, so
    /// observing `probe`'s settle proves every control queued *before* this one has
    /// already been dispatched. That lets a gated-run test open its gate only once the
    /// controls under test have landed, which is what makes "a `Stop` reached the service
    /// while it was still `Restarting`" a deterministic fact rather than a timing hope.
    fn barrier(sender: &ControlSender, events: &std::sync::Arc<Mutex<Vec<String>>>) {
        sender.send(ServiceControl::Stop("probe".into()));
        wait_for(events, "paused:probe:true");
    }

    #[test]
    fn restart_rearms_a_running_service_on_the_stopped_edge() {
        // The variant's core contract: a `Restart` drains the service exactly as `Stop`
        // does — through `cleanup`, on its own thread — and only THEN re-arms it. The tag
        // log pins the ordering (`init, run, cleanup, init, run, …`): the second `init`
        // can only follow the first `cleanup`, i.e. the re-arm rode the `Stopped` edge.
        let runner = RecordingRunner::new();
        let log = runner.log();
        let svc = recording_service(
            "svc",
            runner,
            // Two arms, each: Elapsed (one run) then UntilStop (park until this arm's
            // stop). The script is shared across the re-arm via the retained spec.
            vec![
                Tick::Elapsed,
                Tick::UntilStop,
                Tick::Elapsed,
                Tick::UntilStop,
            ],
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

        // Arm 1 ran; restart it and wait for ARM 2's run (only a re-arm produces one).
        wait_for_count(&events, "run_ok:svc", 1);
        sender.send(ServiceControl::Restart { name: "svc".into() });
        wait_for_count(&events, "run_ok:svc", 2);

        // The global drain takes arm 2 down (its cleanup runs on the way).
        signals.release();
        let outcome = run.join().unwrap();
        assert_eq!(outcome, Shutdown::Graceful);
        assert!(!groups.killed());

        assert_eq!(
            *log.lock().unwrap(),
            vec![
                "init".to_string(),
                "run".to_string(),
                "cleanup".to_string(),
                "init".to_string(),
                "run".to_string(),
                "cleanup".to_string(),
            ],
            "the restart re-arms only AFTER the first arm's cleanup — on the Stopped edge",
        );
        // A restart never parks: `paused:false → armed`, with the single `paused:true`
        // belonging to the final drain. A front-end therefore sees no stop flicker.
        assert_eq!(
            lifecycle_of(&events, "svc"),
            vec![
                "armed:svc".to_string(),
                "paused:svc:false".to_string(),
                "armed:svc".to_string(),
                "paused:svc:true".to_string(),
            ],
        );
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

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
                "paused:svc:true".to_string(),  // boot: autostart false
                "paused:svc:false".to_string(), // the restart un-pauses …
                "armed:svc".to_string(),        // … and arms, identically to a `Start`
                "paused:svc:true".to_string(),  // the final drain
            ],
        );
    }

    #[test]
    fn restart_on_a_stopping_service_is_a_noop() {
        // Mirrors the `Start` guard: never race a thread whose `cleanup` has not finished.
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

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
    fn restart_on_an_unknown_service_is_a_noop() {
        // Uniform with `Stop`/`Start`/`Run`: an unknown name dispatches to nothing. The
        // following `Stop` is the FIFO witness that the unknown `Restart` was processed.
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let (sender, inbox) = control_channel();
        let supervisor = Supervisor::new(vec![service("svc", vec![Tick::UntilStop])])
            .with_reporter(reporter)
            .with_control(Some(inbox));

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

        wait_for(&events, "armed:svc");
        sender.send(ServiceControl::Restart {
            name: "nope".into(),
        });
        sender.send(ServiceControl::Stop("svc".into()));
        wait_for(&events, "paused:svc:true");

        signals.release();
        let outcome = run.join().unwrap();
        assert_eq!(outcome, Shutdown::Graceful);
        assert!(!groups.killed());
        assert!(
            !events.lock().unwrap().iter().any(|e| e.contains("nope")),
            "an unknown Restart touches nothing; saw {:?}",
            *events.lock().unwrap()
        );
        assert_eq!(count_of(&events, "armed:svc"), 1);
    }

    /// An idle `manual`-triggered service whose drive returns **at once** (the first tick is
    /// `Interrupted` with no run pending, which `wait_or_run_now` reads as a drain), so a
    /// state-level test can arm a real thread and have it finish on its own — no token to
    /// flip, nothing left blocked.
    fn self_terminating_service(name: &str) -> SupervisedService {
        SupervisedService {
            name: name.to_string(),
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(ManualTrigger::new(base())),
            runner: Arc::new(RecordingRunner::new()),
            clock: Arc::new(FakeClock::new(vec![Tick::Interrupted])),
            init: Body::default(),
            cleanup: Body::default(),
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: SupervisedService::stdio_sink(),
            trace: SupervisedService::noop_trace(),
            queue: None,
        }
    }

    // --- `catch_up`: the stop edge forgets a parked service's due record ----

    /// The two services every stop-edge test drives, and the gap their records hold — a
    /// `daily` service half a day from its next instant, plus a sibling that must be left
    /// alone by every clear.
    const DUE_OWNER: &str = "lunchbox.reports";
    const DUE_SIBLING: &str = "lunchbox.sweep";
    const DUE_GAP: std::time::Duration = std::time::Duration::from_secs(12 * 3600);

    /// A journal holding a record for both services, as a previous run left it.
    fn seeded_due() -> Arc<RecordingDueJournal> {
        let journal = Arc::new(RecordingDueJournal::seeded(DUE_OWNER, DUE_GAP));
        journal.seed(DUE_SIBLING, DUE_GAP);
        journal
    }

    /// Dispatch one ack-less command against `services` **with a due journal attached** —
    /// the `catch_up` counterpart of [`dispatch`], which attaches none.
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
            tx,
            reporter,
            sender,
            &MockProcessGroups::new(),
            &ActiveRuns::new(),
            Some(due),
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
            let spec = build_retained(self_terminating_service(name), reporter, sender);
            let (handle, stop) = spec.arm();
            services.insert(
                (*name).to_string(),
                Service {
                    forget_due_on_settle: false,
                    spec,
                    staged: None,
                    state: ServiceState::Running { stop, handle },
                },
            );
        }
        services
    }

    #[test]
    fn a_stop_forgets_the_due_record_and_leaves_the_sibling_alone() {
        // A service stopped by hand is *parked*: its next `Start` anchors a fresh period,
        // no make-up run. Whoever sent the stop — the operator's `[x]`, an `afkd_stop`
        // step, a `stop_on_error` park, a pool retire — they all land on this one arm.
        let reporter: Arc<dyn Reporter> = Arc::new(RecordingReporter::new());
        let (sender, _inbox) = control_channel();
        let (tx, _rx) = mpsc::channel();
        let due = seeded_due();
        let mut services = armed_table(&[DUE_OWNER, DUE_SIBLING], &reporter, &sender);

        dispatch_due(
            ServiceControl::Stop(DUE_OWNER.into()),
            &mut services,
            &tx,
            &reporter,
            &sender,
            &due,
        );

        assert_eq!(due.recorded(DUE_OWNER), None, "the stopped service forgets");
        assert_eq!(
            due.recorded(DUE_SIBLING),
            Some(DUE_GAP),
            "a stop must not disturb another service's schedule",
        );
    }

    #[test]
    fn a_stop_of_an_already_stopped_or_unknown_service_still_clears() {
        // The clear sits above the unknown-service guard, so every sub-state is covered:
        // the operator's mental model is "stopping a service resets its cadence", and the
        // idempotent-stop path must not be the one that leaves a record behind.
        let reporter: Arc<dyn Reporter> = Arc::new(RecordingReporter::new());
        let (sender, _inbox) = control_channel();
        let (tx, _rx) = mpsc::channel();
        let due = seeded_due();
        let spec = build_retained(self_terminating_service(DUE_OWNER), &reporter, &sender);
        let mut services = HashMap::from([(
            DUE_OWNER.to_string(),
            Service {
                forget_due_on_settle: false,
                spec,
                staged: None,
                state: ServiceState::Stopped,
            },
        )]);

        dispatch_due(
            ServiceControl::Stop(DUE_OWNER.into()),
            &mut services,
            &tx,
            &reporter,
            &sender,
            &due,
        );
        assert_eq!(
            due.recorded(DUE_OWNER),
            None,
            "an idempotent stop clears too"
        );

        // An unknown name is reached only through the same clear, and must not fault.
        dispatch_due(
            ServiceControl::Stop("lunchbox.gone".into()),
            &mut services,
            &tx,
            &reporter,
            &sender,
            &due,
        );
        assert_eq!(
            due.recorded(DUE_SIBLING),
            Some(DUE_GAP),
            "the sibling stands"
        );
    }

    #[test]
    fn a_restart_keeps_the_due_record() {
        // `Restart` is a separate arm and is deliberately left alone: the service re-arms
        // at once, so nothing was missed and the countdown must survive. This is the
        // contrast that makes the `Stop` clear meaningful rather than a blanket wipe.
        // (A restart landing *while a run is in flight* re-arms on the pre-run record —
        // the post-run `set_due_in` has not landed yet — so that instant reads as passed
        // and is made up once. Same at-least-once window a crash mid-run has, and the
        // same answer: one extra ordinary run, never a lost one.)
        let reporter: Arc<dyn Reporter> = Arc::new(RecordingReporter::new());
        let (sender, _inbox) = control_channel();
        let (tx, _rx) = mpsc::channel();
        let due = seeded_due();
        let mut services = armed_table(&[DUE_OWNER], &reporter, &sender);

        dispatch_due(
            ServiceControl::Restart {
                name: DUE_OWNER.into(),
            },
            &mut services,
            &tx,
            &reporter,
            &sender,
            &due,
        );

        assert_eq!(
            due.recorded(DUE_OWNER),
            Some(DUE_GAP),
            "a restart is not a park — the schedule carries across it",
        );
    }

    #[test]
    fn a_remove_forgets_the_retired_copys_record() {
        // ADR-0047's `auto` pool recycles copy names, so without this a re-created
        // `pool.1` would inherit the retired copy's due instant and run on arrival. The
        // clear rides the branch that actually removes: a `Remove` that finds a live
        // service is a no-op and must leave its record alone.
        let reporter: Arc<dyn Reporter> = Arc::new(RecordingReporter::new());
        let (sender, _inbox) = control_channel();
        let (tx, _rx) = mpsc::channel();
        let due = seeded_due();
        let spec = build_retained(self_terminating_service(DUE_OWNER), &reporter, &sender);
        let mut live = armed_table(&[DUE_SIBLING], &reporter, &sender);
        let mut services = HashMap::from([(
            DUE_OWNER.to_string(),
            Service {
                forget_due_on_settle: false,
                spec,
                staged: None,
                state: ServiceState::Stopped,
            },
        )]);

        // The no-op leg first: a `Remove` of a still-`Running` service removes nothing.
        dispatch_due(
            ServiceControl::Remove(DUE_SIBLING.into()),
            &mut live,
            &tx,
            &reporter,
            &sender,
            &due,
        );
        assert_eq!(
            due.recorded(DUE_SIBLING),
            Some(DUE_GAP),
            "a Remove that removes nothing must not wipe a live service's record",
        );

        dispatch_due(
            ServiceControl::Remove(DUE_OWNER.into()),
            &mut services,
            &tx,
            &reporter,
            &sender,
            &due,
        );
        assert!(!services.contains_key(DUE_OWNER), "the entry is gone");
        assert_eq!(due.recorded(DUE_OWNER), None, "and so is its due instant");
    }

    #[test]
    fn the_init_crash_park_forgets_the_due_record() {
        // afkd parked the service itself, so a `Start` days later anchors fresh rather
        // than running on arrival — the same rule a hand stop gets. A *stale* notice (one
        // naming a thread that is no longer the live handle) parks nothing, so it must
        // leave the live record alone.
        let recorder = Arc::new(RecordingReporter::new());
        let events = recorder.events();
        let reporter: Arc<dyn Reporter> = recorder;
        let (sender, _inbox) = control_channel();
        let (tx, _rx) = mpsc::channel();
        let due = seeded_due();
        let mut services = armed_table(&[DUE_OWNER], &reporter, &sender);
        let ServiceState::Running { handle, .. } = &services[DUE_OWNER].state else {
            panic!("the fixture arms the service Running");
        };
        let armed = handle.thread().id();
        wait_for(&events, &format!("armed:{DUE_OWNER}"));

        dispatch_due(
            ServiceControl::Crashed {
                name: DUE_OWNER.into(),
                reason: INIT_FAULT.into(),
                thread: thread::current().id(),
            },
            &mut services,
            &tx,
            &reporter,
            &sender,
            &due,
        );
        assert_eq!(
            due.recorded(DUE_OWNER),
            Some(DUE_GAP),
            "a stale crash notice parks nothing, so it forgets nothing",
        );

        dispatch_due(
            ServiceControl::Crashed {
                name: DUE_OWNER.into(),
                reason: INIT_FAULT.into(),
                thread: armed,
            },
            &mut services,
            &tx,
            &reporter,
            &sender,
            &due,
        );
        assert_eq!(due.recorded(DUE_OWNER), None, "the park forgets the record");
    }

    #[test]
    fn an_autostart_no_service_is_seeded_with_no_due_record() {
        // ADR-0043 seeds it parked, un-armed — afkd's own decision, not a missed run — so
        // its first manual `Start` must anchor a fresh period even if a previous run (with
        // `autostart yes`) left a record behind. An armed sibling keeps its own.
        let reporter: Arc<dyn Reporter> = Arc::new(RecordingReporter::new());
        let (sender, _inbox) = control_channel();
        let due = seeded_due();
        let mut parked = service(DUE_OWNER, vec![Tick::Interrupted]);
        parked.autostart = false;

        let services = arm_all(
            vec![parked, service(DUE_SIBLING, vec![Tick::Interrupted])],
            &reporter,
            &sender,
            Some(due.as_ref()),
        );

        assert!(matches!(services[DUE_OWNER].state, ServiceState::Stopped));
        assert_eq!(due.recorded(DUE_OWNER), None, "the parked seed forgets");
        assert_eq!(
            due.recorded(DUE_SIBLING),
            Some(DUE_GAP),
            "an armed service keeps the record its schedule rides on",
        );
    }

    #[test]
    fn a_graceful_daemon_wide_drain_leaves_every_due_record_in_place() {
        // The rule that makes `catch_up` mean anything: only *afkd not running* earns a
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
            supervisor.run(signals, &groups, &|_| {}),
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

    // --- `catch_up`: a stop landing *mid-run* forgets it too --------------------------

    /// The period the mid-run owner's trigger re-anchors to after its run — distinct
    /// from the seeded [`DUE_GAP`], so *pre-run*, *post-run* and *absent* are three
    /// telling-apart values and no assertion below can pass vacuously.
    const DUE_PERIOD: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

    /// The `catch_up` twin of [`gated_service`]: the same gate-blocked run, but on a real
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
    /// minutes-long agent runs `catch_up` is written for.
    struct MidRun {
        services: HashMap<String, Service>,
        /// Opened by [`MidRun::release`] to let the blocked run return.
        gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
        /// The in-flight drive loop's own token, published by the run before it blocked.
        loop_stop: Arc<Mutex<Option<StopToken>>>,
    }

    impl MidRun {
        /// The `catch_up` shape: the owner's trigger is bound to `journal`.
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

        /// The `catch_up no` shape: the same gated run on an **unbound** trigger, which is
        /// exactly what the factory builds when a service did not opt in.
        fn unbound(reporter: &Arc<dyn Reporter>, sender: &ControlSender) -> Self {
            Self::arm(|runner| gated_service(DUE_OWNER, runner), reporter, sender)
        }

        /// Arm the owner `build`s from a gated runner beside the sibling, and block until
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
            let spec = build_retained(build(runner), reporter, sender);
            let (handle, stop) = spec.arm();
            services.insert(
                DUE_OWNER.to_string(),
                Service {
                    forget_due_on_settle: false,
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

        /// Let the blocked run return, so the drive loop takes its post-run re-anchor and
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

        /// Block for the owner's joiner to report its thread joined — the terminal edge
        /// `finish_stop` rides.
        fn joined(&self, rx: &mpsc::Receiver<Event>) {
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
        // The bug: the dispatch-time clear lands while the service's drive loop is still
        // inside `run_once`, and when that run returns the loop re-anchors the very record
        // it just had cleared — so the next `[s]`, however much later, runs a make-up the
        // operator's hand stop was supposed to forfeit. Since these are agent runs that take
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
        run.joined(&rx);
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

    /// Run [`drain_or_force`] over a hand-built table, with no reporter, no run times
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
            tx,
            services,
            &reporter,
            &control,
            groups,
            &ActiveRuns::new(),
            &NoRunTimes,
            &|_| {},
            due,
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
        run.joined(&rx);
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
        // The mirror that pins the fix to the **supervisor**. A graceful drain flips exactly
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

    #[test]
    fn a_catch_up_free_stop_neither_reads_nor_writes_the_journal() {
        // The opt-in stays an opt-in: a service with no `DueTracker` bound (what `catch_up
        // no` builds) takes the identical path through the new settle clear, and the whole
        // journal seam stays inert — with a journal installed for someone else, and with no
        // journal at all.
        let recorder = Arc::new(RecordingReporter::new());
        let events = recorder.events();
        let reporter: Arc<dyn Reporter> = recorder;
        let (sender, _inbox) = control_channel();
        let (tx, rx) = mpsc::channel();

        // Leg 1 — a journal is installed, but only the sibling has a record in it.
        let due = Arc::new(RecordingDueJournal::new());
        due.seed(DUE_SIBLING, DUE_GAP);
        let mut run = MidRun::unbound(&reporter, &sender);
        assert_eq!(
            due.recorded(DUE_OWNER),
            None,
            "nothing to forget to begin with"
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
        run.joined(&rx);
        assert!(finish_stop(
            DUE_OWNER,
            &mut run.services,
            Some(due.as_ref())
        ));

        assert!(
            !due.calls()
                .iter()
                .any(|c| c.starts_with("due_in:") || c.starts_with("set:")),
            "an un-opted-in service reads and writes nothing; saw {:?}",
            due.calls(),
        );
        assert_eq!(due.recorded(DUE_OWNER), None, "the two clears are no-ops");
        assert_eq!(
            due.recorded(DUE_SIBLING),
            Some(DUE_GAP),
            "and they leave the one real record alone",
        );
        assert!(matches!(
            run.services[DUE_OWNER].state,
            ServiceState::Stopped
        ));
        let opted_out = lifecycle_of(&events, DUE_OWNER);
        assert_eq!(
            opted_out,
            vec![
                format!("armed:{DUE_OWNER}"),
                format!("paused:{DUE_OWNER}:true"),
            ],
            "the settle emits its single park and nothing extra",
        );

        // Leg 2 — no journal at all: the `mem::take` branch runs and reaches a `clear_due`
        // that has nothing to call, so the terminal state and the event stream are identical.
        let recorder = Arc::new(RecordingReporter::new());
        let bare_events = recorder.events();
        let bare_reporter: Arc<dyn Reporter> = recorder;
        let mut bare = MidRun::unbound(&bare_reporter, &sender);
        dispatch(
            ServiceControl::Stop(DUE_OWNER.into()),
            &mut bare.services,
            &tx,
            &bare_reporter,
            &sender,
        );
        bare.release();
        bare.joined(&rx);
        assert!(finish_stop(DUE_OWNER, &mut bare.services, None));

        assert!(matches!(
            bare.services[DUE_OWNER].state,
            ServiceState::Stopped
        ));
        assert_eq!(
            lifecycle_of(&bare_events, DUE_OWNER),
            opted_out,
            "journal or no journal, a catch_up-free stop looks exactly the same",
        );
    }

    // --- the admission edges a control client reads (ADR-0079 §2a) ----------------

    /// Dispatch one command **with an ack** against `services`, returning the reporter calls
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
            tx,
            reporter,
            sender,
            &MockProcessGroups::new(),
            &ActiveRuns::new(),
            None,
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
            Some(std::time::Duration::ZERO),
        ) {
            LifecycleOutcome::TimedOut => None,
            other => Some(other),
        };
        (said, settled)
    }

    #[test]
    fn the_admission_edges_a_control_client_reads() {
        // The drift guard for `afkd stop <svc>` and its siblings (ADR-0079 §2a). A one-shot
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
        // outcome: `armed` only follows once `init` succeeds, on the new thread.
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
        assert_eq!(settled, Some(LifecycleOutcome::Completed));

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
        // announced is exactly what this change removed. **Drains**, the joining-stop cell's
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
    }

    /// Dispatch one ack-less command straight against `services` — the state-level seam the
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
            tx,
            reporter,
            sender,
            &MockProcessGroups::new(),
            &ActiveRuns::new(),
            None,
        );
    }

    #[test]
    fn an_init_fault_parks_the_service_so_a_start_re_arms_it() {
        // Now the crashed arm announces itself, the supervisor joins it and parks the entry
        // `Stopped`, and a `Start` genuinely re-arms: the operator fixes the dependency the
        // `init` needed and starts the service again. The name is in its packaged `pkg.name`
        // form.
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

        // The first arm crashed on its `init` — the alarm the operator sees, emitted the
        // instant the fault lands, while the crashed thread is still in its `cleanup`.
        let crash = "crashed:lunchbox.develop:scripted fault in init";
        wait_for(&events, crash);

        // The **park** re-announces that same crash once the thread is joined — and it is
        // emitted *after* the entry has been set `Stopped`, so a `Start` sent in response to
        // it is deterministically admitted. That ordering is the whole point: it is what a
        // client's optimistic `Starting` badge folds on, and it is why no retry loop is
        // needed here. **Pre-fix this wait never returns** — nothing joins the crashed
        // thread, so the entry never leaves `Running`. That is the regression value.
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
            vec![
                "init".to_string(),
                "cleanup".to_string(),
                "init".to_string()
            ],
        );
        // The re-arm's own edge — and NOT `paused(true)`: the park never reports the crashed
        // service as merely paused, so the card keeps its `Crashed` alarm (and `afkd status`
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
                "init".to_string(),
                "cleanup".to_string(),
                "init".to_string(),
                "cleanup".to_string()
            ],
        );
    }

    // ---- a trigger that fails its own service: the crash park's second entry point ----

    /// The condition a fatal claim verdict reports, verbatim in shape — an
    /// operator-facing sentence naming the forge's *definite* answer, with the label's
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
                reason: reason.to_string(),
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
            name: name.to_string(),
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(FaultingTrigger::new(DRIVE_FAULT, faults)),
            runner: Arc::new(runner),
            clock: Arc::new(FakeClock::new(Vec::new())),
            init: StepLogRunner::body(&["init"]),
            cleanup: StepLogRunner::body(&["cleanup", "cleanup-2"]),
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink,
            trace: SupervisedService::noop_trace(),
            queue: None,
        }
    }

    #[test]
    fn a_drive_fault_emits_service_crashed_and_the_reason_reaches_the_sink() {
        // The init fault's twin (`init_fault_emits_service_crashed_and_never_armed`), from
        // the other entry point: the reason reaches the operator twice over — the service's
        // own scrollback and the `crashed` alarm the front-end renders — and `cleanup` runs
        // in full afterwards. The one asymmetry is deliberate and asserted: this service
        // genuinely *armed* before it failed, so unlike an init fault it emits `armed`.
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let sink = RecordingSink::shared();
        let runner = StepLogRunner::new();
        let log = runner.log();
        let svc = drive_faulting_service("svc", runner, 1, Arc::clone(&sink) as Arc<dyn LogSink>);
        let supervisor = Supervisor::new(vec![svc]).with_reporter(reporter);
        let signals: Arc<dyn SignalSource + Send + Sync> = Arc::new(ScriptedSignals::new(1));
        let groups = MockProcessGroups::new();

        let outcome = supervisor.run(signals, &groups, &|_: &str| {});

        assert_eq!(outcome, Shutdown::Graceful, "a failed trigger is not fatal");
        let seen = events.lock().unwrap();
        assert!(
            seen.iter().any(|e| e == "armed:svc"),
            "the service armed before it failed, got {seen:?}"
        );
        assert!(
            seen.iter()
                .any(|e| *e == format!("crashed:svc:{DRIVE_FAULT}")),
            "the drive fault is surfaced as a crash carrying its reason, got {seen:?}"
        );
        // The operator's copy, byte for byte — the `[name] …\n` shape every supervisor
        // fault diagnostic writes, with the vendor's sentence carried through untouched.
        assert_eq!(
            sink.texts(),
            vec![format!(
                "[svc] trigger failed, stopping this service: {DRIVE_FAULT}\n"
            )],
        );
        // `cleanup` still ran, to its last step, after the fault.
        assert_eq!(
            StepLogRunner::plain(&log),
            vec![
                "init".to_string(),
                "cleanup".to_string(),
                "cleanup-2".to_string()
            ],
        );
    }

    #[test]
    fn a_watch_that_cannot_arm_crashes_its_service_once() {
        // The `fswatch` trap, through the whole chain and the **real** `WatchTrigger`:
        // a watcher that cannot arm used to drain, leaving the service armed and idle
        // forever behind one line nobody reads. Now the source's `Failed` becomes a
        // `Faulted` drive, so the reason reaches the operator on both surfaces — the
        // service's own scrollback and the `crashed` alarm — each exactly **once**, and
        // never runs. The reason is a real absent-root message, path and all.
        const ABSENT: &str =
            "cannot watch `/srv/données/docs`: No such file or directory (os error 2)";
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let sink = RecordingSink::shared();
        let runner = Arc::new(CountingRunner::new());
        let source = Box::new(FakeFsWatch::new(
            WatchScript::new().failed(ABSENT),
            StopToken::new(),
        ));
        let trigger = crate::watch::WatchTrigger::new(
            source,
            crate::watch::WatchFilter::new(
                vec![],
                vec!["**/*.md".to_string()],
                vec![],
                vec!["/srv/données/docs"],
            ),
            Duration::from_millis(5),
            Arc::new(FakeClock::new(Vec::new())),
            base(),
        );
        let svc = SupervisedService {
            name: "docs".to_string(),
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(trigger),
            runner: Arc::clone(&runner) as Arc<dyn StepsRunner + Send + Sync>,
            clock: Arc::new(FakeClock::new(Vec::new())),
            init: Body::default(),
            cleanup: Body::default(),
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: Arc::clone(&sink) as Arc<dyn LogSink>,
            trace: SupervisedService::noop_trace(),
            queue: None,
        };
        let supervisor = Supervisor::new(vec![svc]).with_reporter(reporter);
        let signals: Arc<dyn SignalSource + Send + Sync> = Arc::new(ScriptedSignals::new(1));
        let groups = MockProcessGroups::new();

        assert_eq!(
            supervisor.run(signals, &groups, &|_: &str| {}),
            Shutdown::Graceful
        );

        // The `[service]` prefix the raw arm-time diagnostic never had, once.
        assert_eq!(
            sink.texts(),
            vec![format!(
                "[docs] trigger failed, stopping this service: {ABSENT}\n"
            )],
        );
        assert_eq!(
            count_of(&events, &format!("crashed:docs:{ABSENT}")),
            1,
            "the crashed alarm fires once, carrying the configured path: {:?}",
            *events.lock().unwrap()
        );
        assert_eq!(runner.runs(), 0, "a watch that never armed cannot run");
    }

    #[test]
    fn a_drive_fault_parks_the_service_so_a_start_re_arms_it() {
        // Now the faulted arm announces itself, the supervisor joins it and parks the
        // entry `Stopped`, and a `Start` genuinely re-arms: the operator fixes the forge
        // permission and starts the service again.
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

        // The alarm the operator sees, emitted the instant the drive gives up — while the
        // crashed thread is still in its `cleanup`.
        let crash = format!("crashed:svc:{DRIVE_FAULT}");
        wait_for(&events, &crash);
        // The **park** re-announces that same crash once the thread is joined, and only
        // after the entry is `Stopped` — so the `Start` sent in response is deterministically
        // admitted. Pre-fix this wait never returns, because a trigger could not fault at
        // all; with a fault that skipped the notice it would hang here forever.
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
                "init".to_string(),
                "cleanup".to_string(),
                "cleanup-2".to_string(),
                "init".to_string()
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
                "init".to_string(),
                "cleanup".to_string(),
                "cleanup-2".to_string(),
                "init".to_string(),
                "cleanup (stopped)".to_string(),
                "cleanup-2 (stopped)".to_string()
            ],
        );
        // One fault, one line: the healthy second arm says nothing.
        assert_eq!(
            sink.texts(),
            vec![format!(
                "[svc] trigger failed, stopping this service: {DRIVE_FAULT}\n"
            )],
        );
    }

    #[test]
    fn a_drive_fault_downs_only_that_service_others_keep_running() {
        // Thread-per-service isolation, from the drive side: a trigger that fails itself
        // downs ONE service and is not process-fatal — a second, healthy service still
        // inits, runs, and cleans up normally, and the supervisor drains gracefully.
        let bad_runner = StepLogRunner::new();
        let bad_log = bad_runner.log();
        let bad = drive_faulting_service("bad", bad_runner, 1, SupervisedService::stdio_sink());

        let good = RecordingRunner::new();
        let good_log = good.log();
        let good_svc = recording_service(
            "good",
            good,
            vec![Tick::Elapsed, Tick::UntilStop],
            RecordingRunner::body("init"),
            RecordingRunner::body("cleanup"),
            SandboxStack::default(),
        );

        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let supervisor = Supervisor::new(vec![bad, good_svc]).with_reporter(reporter);
        let signals: Arc<dyn SignalSource + Send + Sync> = Arc::new(ScriptedSignals::new(1));
        let groups = MockProcessGroups::new();

        let outcome = supervisor.run(signals, &groups, &|_: &str| {});

        assert_eq!(
            outcome,
            Shutdown::Graceful,
            "one failed trigger is not fatal"
        );
        // The premise: the bad service really did crash, and only it — without this the
        // assertions below would pass on a build where a trigger cannot fault at all.
        let seen = events.lock().unwrap().clone();
        assert!(
            seen.iter()
                .any(|e| *e == format!("crashed:bad:{DRIVE_FAULT}")),
            "the failing trigger crashed its own service, got {seen:?}"
        );
        assert!(
            !seen.iter().any(|e| e.starts_with("crashed:good")),
            "and took no other service with it, got {seen:?}"
        );
        assert!(!groups.killed(), "no forced kill: this is graceful");
        assert_eq!(
            StepLogRunner::plain(&bad_log),
            vec![
                "init".to_string(),
                "cleanup".to_string(),
                "cleanup-2".to_string()
            ],
            "the failed service ran its cleanup in full and stopped there",
        );
        assert_eq!(
            *good_log.lock().unwrap(),
            vec!["init".to_string(), "run".to_string(), "cleanup".to_string()],
            "the healthy service is entirely unaffected",
        );
    }

    const INIT_FAULT: &str = "init step 2 (docker start lunchbox-mongodb) failed: exit status 1";

    #[test]
    fn a_crash_notice_joins_the_matching_thread_and_parks_it_stopped() {
        // The notice hands the crashed arm's handle to a joiner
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
        );
        let (handle, stop) = spec.arm();
        let armed = handle.thread().id();
        let mut services = HashMap::new();
        services.insert(
            "lunchbox.develop".to_string(),
            Service {
                forget_due_on_settle: false,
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
        // the card keeps its `Crashed` alarm (and `afkd status` its `crashed` word).
        let Ok(Event::Stopped(name)) = rx.recv() else {
            panic!("the crash park must off-load a joiner that reports the join");
        };
        assert_eq!(name, "lunchbox.develop");
        assert!(finish_stop(&name, &mut services, None));
        assert!(matches!(services[&name].state, ServiceState::Stopped));
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "armed:lunchbox.develop".to_string(),
                format!("crashed:lunchbox.develop:{INIT_FAULT}"),
            ],
            "the park re-announces the crash and nothing else",
        );
    }

    #[test]
    fn a_start_racing_the_crash_window_is_answered_by_the_park() {
        // The crash is announced the instant `init` faults, but the notice only lands after
        // the crashed arm's `cleanup` — a `docker stop`-shaped cleanup runs for seconds. An
        // operator who sees the `Crashed` alarm and presses `[s]` in that window sends a
        // `Start` that meets a still-`Running` entry: refused, silently. The front-end has
        // already applied its optimistic `Starting` badge, and on `Starting` every one of
        // `[s]`/`[x]`/`[r]` is gated off — so with a silent park that card is unrecoverable
        // short of reattaching. The park's re-announcement is the edge that folds it back
        // to the startable `Crashed`.
        let recorder = Arc::new(RecordingReporter::new());
        let events = recorder.events();
        let reporter: Arc<dyn Reporter> = recorder;
        let (sender, _inbox) = control_channel();
        let (tx, rx) = mpsc::channel();

        let spec = build_retained(
            self_terminating_service("lunchbox.develop"),
            &reporter,
            &sender,
        );
        let (handle, stop) = spec.arm();
        let armed = handle.thread().id();
        let mut services = HashMap::new();
        services.insert(
            "lunchbox.develop".to_string(),
            Service {
                forget_due_on_settle: false,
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
            vec!["armed:lunchbox.develop".to_string()],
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
                "armed:lunchbox.develop".to_string(),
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

        let spec = build_retained(self_terminating_service("svc"), &reporter, &sender);
        let mut services = HashMap::new();
        services.insert(
            "svc".to_string(),
            Service {
                forget_due_on_settle: false,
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
        // The abandoned thread's late join is a **reclaim**, not a
        // swallow. `finish_stop` keeps the `Stopped` its `mem::replace` wrote, emits the
        // terminal `service_paused(true)` every poison carrier clears on, and returns
        // `false` (the drain never counted an abandoned service). The `Start` that was
        // refused while the entry was `Abandoned` then re-arms it — no daemon restart.
        let recorder = Arc::new(RecordingReporter::new());
        let events = recorder.events();
        let reporter: Arc<dyn Reporter> = recorder;
        let (sender, _inbox) = control_channel();
        let (tx, _rx) = mpsc::channel();

        let spec = build_retained(self_terminating_service("svc"), &reporter, &sender);
        let mut services = HashMap::new();
        services.insert(
            "svc".to_string(),
            Service {
                forget_due_on_settle: false,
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
            vec!["paused:svc:true".to_string()],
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
                "paused:svc:true".to_string(),
                "paused:svc:false".to_string(),
                "armed:svc".to_string(),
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
            "slow".to_string(),
            Service {
                forget_due_on_settle: false,
                spec: build_retained(self_terminating_service("slow"), &reporter, &sender),
                staged: None,
                state: ServiceState::Stopping {
                    acks: Vec::new(),
                    stop: StopToken::new(),
                },
            },
        );
        services.insert(
            "ghost".to_string(),
            Service {
                forget_due_on_settle: false,
                spec: build_retained(self_terminating_service("ghost"), &reporter, &sender),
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
            seen.contains(&"paused:ghost:true".to_string())
                && seen.contains(&"paused:slow:true".to_string()),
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
        // The manual-abandon Proof (Decision 1/2), through a **real** joiner: a service
        // wedged in `Stopping` (its stop join blocked on a run that never drains) is
        // force-settled into a poisoned `Abandoned` state *now* — its parked `wait true`
        // ack resolves `Undelivered` (the stop can no longer be honestly answered), a
        // `service_abandoned` fires, and a `Start` issued while the thread is genuinely
        // still wedged is a no-op (re-arm refused).
        //
        // Release the wedge **without** shutting down. The leaked thread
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

        // A run is in flight and stuck on the gate; it has published this loop's stop token.
        wait_flag(&entered, "entered");
        let stop = loop_stop
            .lock()
            .unwrap_or_else(|p| p.into_inner())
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
            vec!["tok-svc".to_string()],
            "Force must SIGKILL the wedged service's in-flight run group; saw {:?}",
            groups.killed_groups(),
        );
        assert!(
            count_of(&events, "paused:svc:true") >= 1,
            "the late join reclaims the abandoned service: it parks Stopped and un-poisons",
        );
    }

    #[test]
    fn force_on_a_running_service_is_a_noop() {
        // `Force` is only for a service wedged mid-stop: a live/idle service takes a plain
        // `Stop`, so a `Force` on a `Running` one touches nothing (it stays armed and is
        // then stopped normally). The `barrier` proves the `Force` was dispatched.
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let (sender, inbox) = control_channel();
        let supervisor =
            Supervisor::new(vec![service("svc", vec![Tick::UntilStop]), probe_service()])
                .with_reporter(reporter)
                .with_control(Some(inbox));

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

        wait_for(&events, "armed:svc");
        sender.send(ServiceControl::Force("svc".into()));
        barrier(&sender, &events);
        assert!(
            !events
                .lock()
                .unwrap()
                .iter()
                .any(|e| e.contains("abandoned")),
            "a Force on a Running service abandons nothing; saw {:?}",
            *events.lock().unwrap()
        );
        // Still live: a plain Stop then drains it normally.
        sender.send(ServiceControl::Stop("svc".into()));
        wait_for(&events, "paused:svc:true");

        signals.release();
        let outcome = run.join().unwrap();
        assert_eq!(outcome, Shutdown::Graceful);
        assert!(!groups.killed());
        assert!(
            groups.killed_groups().is_empty(),
            "a Force that abandons nothing cuts no child group; saw {:?}",
            groups.killed_groups(),
        );
    }

    #[test]
    fn force_on_an_unknown_service_is_a_noop() {
        // Uniform with the other verbs: an unknown name dispatches to nothing. The
        // following `Stop` on the probe is the FIFO witness the `Force` was processed.
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let (sender, inbox) = control_channel();
        let supervisor =
            Supervisor::new(vec![service("svc", vec![Tick::UntilStop]), probe_service()])
                .with_reporter(reporter)
                .with_control(Some(inbox));

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

        wait_for(&events, "armed:svc");
        sender.send(ServiceControl::Force("nope".into()));
        barrier(&sender, &events);
        assert!(
            !events
                .lock()
                .unwrap()
                .iter()
                .any(|e| e.contains("abandoned")),
            "an unknown Force touches nothing; saw {:?}",
            *events.lock().unwrap()
        );

        signals.release();
        let outcome = run.join().unwrap();
        assert_eq!(outcome, Shutdown::Graceful);
        assert!(!groups.killed());
        assert!(
            groups.killed_groups().is_empty(),
            "an unknown Force cuts no child group; saw {:?}",
            groups.killed_groups(),
        );
    }

    #[test]
    fn a_stop_during_a_restart_cancels_the_rearm() {
        // Last writer wins, and `Stop` is the safe outcome: a `Stop` landing on a
        // `Restarting` service leaves the `Stopping` placeholder standing, so the restart's
        // own joiner — which still posts Event::Stopped — parks the service instead of
        // re-arming it.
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

        wait_flag(&entered, "entered");
        sender.send(ServiceControl::Restart { name: "svc".into() });
        sender.send(ServiceControl::Stop("svc".into()));
        // Both landed while the gate holds the join open: the `Stop` genuinely met a
        // `Restarting` service.
        barrier(&sender, &events);

        set_flag(&gate);
        wait_for(&events, "paused:svc:true");

        signals.release();
        let outcome = run.join().unwrap();
        assert_eq!(outcome, Shutdown::Graceful);
        assert!(!groups.killed());
        assert_eq!(
            count_of(&events, "armed:svc"),
            1,
            "the cancelled restart must not re-arm; saw {:?}",
            *events.lock().unwrap()
        );
        assert_eq!(count_of(&events, "paused:svc:false"), 0);
        assert_eq!(count_of(&events, "paused:svc:true"), 1);
    }

    #[test]
    fn a_drain_during_a_restart_parks_instead_of_rearming() {
        // The subtle correctness point: a Ctrl-C racing an in-flight restart must NOT
        // spawn a brand-new service thread mid-shutdown (the drain has already stopped
        // counting). `drain_or_force`'s prelude downgrades `Restarting → Stopping`, so the
        // settle parks. Sequenced with zero sleeps: the published loop-stop flips inside
        // the `Restart` dispatch, and `notify` fires after Phase 1 has exited — and since
        // EVERY state transition happens on the supervisor thread, once Phase 1 is out the
        // drain prelude is guaranteed to observe `Restarting`.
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
            supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {
                set_flag(&notified)
            })
        });

        // A run is in flight; restart it, and wait for the dispatch to flip this loop's
        // stop — the deterministic "the service is now `Restarting`" witness.
        wait_flag(&entered, "entered");
        let loop_stop = published.lock().unwrap().clone().unwrap();
        sender.send(ServiceControl::Restart { name: "svc".into() });
        assert!(
            await_stop_flip(&loop_stop),
            "the Restart dispatch flips the stop"
        );

        // Interrupt: Phase 1 exits, the prelude downgrades `Restarting → Stopping`.
        signals.release();
        wait_flag(&draining, "draining");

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
                .push((tag.to_string(), base.service.clone(), attached(base)));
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
            name: name.to_string(),
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            runner,
            // One run, then park until this service's stop.
            clock: Arc::new(FakeClock::new(vec![Tick::Elapsed, Tick::UntilStop])),
            init: RecordingRunner::body("init"),
            cleanup: RecordingRunner::body("cleanup"),
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: SupervisedService::stdio_sink(),
            trace: SupervisedService::noop_trace(),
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
            .send_awaiting(
                ServiceControl::Run {
                    name: "__attachment_probe__".into(),
                },
                &base.stop,
            )
            .is_some()
    }

    /// Assert every recorded body saw an attached control handle and knew its own name.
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
        // ADR-0052 §5/§6, run HEADLESS (no `with_control`): the supervisor's own channel
        // reaches every body it brackets a service with. `run` is the load-bearing row —
        // `on_trigger` runs on a context the *trigger* owns, so seeding the retained spec's
        // `lifecycle_base` (which feeds only `init`/`cleanup`) would leave the ADR's primary
        // use case, a `self` step inside `on_trigger`, holding a detached handle.
        let runner = Arc::new(CapturingRunner::new());
        let seen = runner.seen();
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let supervisor =
            Supervisor::new(vec![capturing_service("svc", runner)]).with_reporter(reporter);

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

        wait_for_count(&events, "run_ok:svc", 1);
        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
        assert!(!groups.killed());

        let seen = seen.lock().unwrap().clone();
        assert_eq!(
            seen.iter()
                .map(|(tag, ..)| tag.as_str())
                .collect::<Vec<_>>(),
            ["init", "run", "cleanup"],
            "the lifecycle bracket ran init → on_trigger → cleanup",
        );
        assert_seeded(&seen, "svc");
    }

    #[test]
    fn a_service_can_stop_itself_through_the_seeded_handle_headless() {
        // The write-side seam closed end-to-end with NO front-end: a body sends
        // `Stop(self)` on `ctx.control`, the supervisor's internal forwarder delivers it to
        // the same `dispatch_control` a dashboard would reach, and the service parks. This
        // is what ADR-0052 §5 means by "a lifecycle step works identically under `run` and
        // `run -i`". A test double writes the handle, as `daemon.stop(self)` does when a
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
            name: "svc".to_string(),
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            runner: Arc::new(SelfStoppingRunner),
            // Park in the drive until the self-sent Stop flips this loop's token.
            clock: Arc::new(FakeClock::new(vec![Tick::UntilStop])),
            init: RecordingRunner::body("init"),
            cleanup: Body::default(),
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: SupervisedService::stdio_sink(),
            trace: SupervisedService::noop_trace(),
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

        // The service stopped ITSELF: nothing else ever sent a control on this run.
        wait_for(&events, "paused:svc:true");

        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
        assert!(!groups.killed());
    }

    #[test]
    fn a_reload_inserted_service_is_seeded_too() {
        // `build_retained`, not `arm_all`, is the seam: a service that never existed at
        // boot — arriving as an ADR-0028 reload `Insert` recipe — gets the same handle and
        // identity as a boot-armed one.
        let runner = Arc::new(CapturingRunner::new());
        let seen = runner.seen();
        let recipe = capturing_service("added", runner);
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let (sender, inbox) = control_channel();
        let supervisor = Supervisor::new(Vec::new())
            .with_reporter(reporter)
            .with_control(Some(inbox));

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

        // Reload "added": park the recipe, then arm it.
        sender.send(ServiceControl::Insert(Box::new(recipe)));
        sender.send(ServiceControl::Start {
            name: "added".into(),
            recipe: None,
        });
        wait_for_count(&events, "run_ok:added", 1);

        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
        assert!(!groups.killed());

        let seen = seen.lock().unwrap().clone();
        assert_eq!(
            seen.iter()
                .map(|(tag, ..)| tag.as_str())
                .collect::<Vec<_>>(),
            ["init", "run", "cleanup"],
        );
        assert_seeded(&seen, "added");
    }

    // ---- ADR-0052 §5a: the completion (ack) seam ----------------------------
    //
    // These drive the **real** select loop: a `ControlRequest` carrying an `AckSender`
    // rides the front-end channel, and the test thread blocks on the paired `AckWaiter`
    // exactly as a `wait true` step's service thread would. The resolution table is thus
    // read off the supervisor, not off a re-implementation of it.

    use crate::control::{AckWaiter, ControlRequest, LifecycleOutcome};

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

    /// Enqueue an awaited `command` and hand back its waiter **without** blocking — for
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

    /// Block on a pending waiter, bounded so a lost ack fails rather than hangs.
    fn settle(waiter: AckWaiter, stop: &StopToken) -> LifecycleOutcome {
        waiter.wait(&BoundedClock, stop, Some(ACK_DEADLINE))
    }

    /// Send `command` with a completion handle attached and block on the answer — what
    /// `ControlHandle::send_awaiting` + `AckWaiter::wait` do inside a `wait true` step.
    fn awaited(
        sender: &ControlSender,
        command: ServiceControl,
        stop: &StopToken,
    ) -> LifecycleOutcome {
        settle(pending(sender, command, stop), stop)
    }

    /// Block until every control sent before this call has been **dispatched**: enqueue one
    /// more control the dispatch resolves on sight — a `Run` at a name no service carries,
    /// whose `_ => NoOp` leg touches no state and emits nothing — and wait for its ack. The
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

    /// Spawn a supervisor over `services` with a control channel and the private
    /// [`StoppingRecorder`], returning the sender, its event log, the interrupt gate, and
    /// the run handle.
    #[allow(clippy::type_complexity)]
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
            thread::spawn(move || supervisor.run(sig_for_run, &MockProcessGroups::new(), &|_| {}));
        (sender, events, signals, run)
    }

    #[test]
    fn a_guard_no_op_resolves_immediately() {
        // Obligation 1: every dispatch guard *acks*. A `Stop` on an unknown name and a
        // `Stop` on an already-stopped service both resolve `NoOp` — they do not hang the
        // step, and they are not `Undelivered` (which is what dropping the ack into the
        // `mem::replace` placeholder would quietly produce).
        let stop = StopToken::new();
        let (sender, events, signals, run) = spawn_run(vec![service("svc", vec![Tick::UntilStop])]);
        wait_for(&events, "armed:svc");

        assert_eq!(
            awaited(&sender, ServiceControl::Stop("ghost".into()), &stop),
            LifecycleOutcome::NoOp,
            "an unknown name resolves at once — `instances N` makes this reachable",
        );
        // Park it, then ask again: the second `Stop` finds `Stopped`.
        assert_eq!(
            awaited(&sender, ServiceControl::Stop("svc".into()), &stop),
            LifecycleOutcome::Completed,
        );
        assert_eq!(
            awaited(&sender, ServiceControl::Stop("svc".into()), &stop),
            LifecycleOutcome::NoOp,
        );
        assert_eq!(
            awaited(&sender, ServiceControl::Run { name: "svc".into() }, &stop),
            LifecycleOutcome::NoOp,
            "a stopped service has no live drive to run",
        );

        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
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
        // re-arming from the recipe the removed entry used to hold.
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
    fn stop_on_a_running_target_resolves_after_cleanup_and_the_join() {
        // Obligation 2: `Completed` means the thread joined — its `cleanup` ran — and the
        // service is parked. Read off the logs *after* the wait returns: had the ack
        // resolved before `finish_stop`'s work, neither would be there yet.
        let stop = StopToken::new();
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
        let (sender, events, signals, run) = spawn_run(vec![svc]);
        wait_for(&events, "armed:svc");

        assert_eq!(
            awaited(&sender, ServiceControl::Stop("svc".into()), &stop),
            LifecycleOutcome::Completed,
        );
        assert_eq!(
            *log.lock().unwrap(),
            vec!["init".to_string(), "cleanup".to_string()],
            "the cleanup had already run when the waiter was released",
        );
        assert!(
            events
                .lock()
                .unwrap()
                .contains(&"paused:svc:true".to_string()),
            "the park had already been reported when the waiter was released",
        );

        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
    }

    #[test]
    fn restart_on_a_running_target_resolves_after_the_rearm_and_never_pauses() {
        // Obligation 3: a `Restart`'s `Completed` rides the re-arm, and the transition
        // stream carries no `paused:true` — a front-end sees no stop flicker. `Completed`
        // is *armed*, not "`init` finished" (§5a), so arm 2's `armed:svc` may still be in
        // flight here; the claim is about `paused`.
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
            seen.contains(&"paused:svc:false".to_string()),
            "the re-arm had already un-paused when the waiter was released: {seen:?}",
        );
        assert!(
            !seen.contains(&"paused:svc:true".to_string()),
            "a restart never parks: {seen:?}",
        );

        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                "init".to_string(),
                "cleanup".to_string(),
                "init".to_string(),
                "cleanup".to_string(),
            ],
            "both arms ran their full bracket",
        );
    }

    #[test]
    fn a_stop_landing_on_restarting_supersedes_the_restart_waiter() {
        // Obligation 4: the `Stop` cancels the pending re-arm, so the restart's waiter
        // hears `Superseded` — while the stop's own waiter still rides the edge to
        // `Completed`. The run is gated open, so the restart is provably still
        // `Restarting` (its join pending) when the stop lands; `barrier` pins the FIFO.
        let stop = StopToken::new();
        let runner = GatedRunner::new();
        let entered = runner.entered_signal();
        let gate = runner.gate();
        let (sender, events, signals, run) =
            spawn_run(vec![gated_service("svc", runner), probe_service()]);
        wait_flag(&entered, "entered");

        let restart = pending(
            &sender,
            ServiceControl::Restart { name: "svc".into() },
            &stop,
        );
        let stopping = pending(&sender, ServiceControl::Stop("svc".into()), &stop);
        barrier(&sender, &events);

        // Let the run finish so the join — and the terminal edge — can complete.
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

        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
    }

    #[test]
    fn a_second_stop_while_stopping_joins_the_first_waiter() {
        // The `Vec<AckSender>` is not dead: two services can each await one stop. The
        // second `Stop` finds `Stopping` — its question ("is `svc` stopped?") still
        // unanswered — so it parks alongside the first, and both resolve `Completed` on
        // the one `Stopped` edge rather than the second hearing `NoOp`.
        let stop = StopToken::new();
        let runner = GatedRunner::new();
        let entered = runner.entered_signal();
        let gate = runner.gate();
        let (sender, events, signals, run) =
            spawn_run(vec![gated_service("svc", runner), probe_service()]);
        wait_flag(&entered, "entered");

        let first = pending(&sender, ServiceControl::Stop("svc".into()), &stop);
        let second = pending(&sender, ServiceControl::Stop("svc".into()), &stop);
        barrier(&sender, &events);
        set_flag(&gate);

        assert_eq!(settle(first, &stop), LifecycleOutcome::Completed);
        assert_eq!(
            settle(second, &stop),
            LifecycleOutcome::Completed,
            "the co-waiter joined the in-flight stop rather than acking `NoOp`",
        );

        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
    }

    #[test]
    fn controls_after_every_bucket_has_stopped_are_dropped() {
        // Obligation 5 under ADR-0026 (2026-10-07): once every stage of the quit has begun
        // and settled, the drain lingers only on stops adopted at the quit, and a control
        // then is **dropped**, whose `AckSender::drop` releases the waiter as `Undelivered`
        // rather than hanging it. This is why a `cleanup` body issuing
        // `afkd_stop x { wait true }` at the end of a quit proceeds instead of wedging it.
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
    fn the_drain_downgrade_supersedes_a_pending_restarts_waiter() {
        // `drain_or_force`'s `Restarting → Stopping` downgrade cancels the pending re-arm
        // (a shutdown must never spawn a fresh service thread), so that restart's waiter
        // hears `Superseded` — not `Completed`, which would claim a re-arm that never was.
        let stop = StopToken::new();
        let runner = GatedRunner::new();
        let entered = runner.entered_signal();
        let gate = runner.gate();
        let (sender, events, signals, run) =
            spawn_run(vec![gated_service("svc", runner), probe_service()]);
        wait_flag(&entered, "entered");

        let restart = pending(
            &sender,
            ServiceControl::Restart { name: "svc".into() },
            &stop,
        );
        barrier(&sender, &events);

        // The drain meets `svc` in `Restarting` and downgrades it.
        signals.release();
        assert_eq!(settle(restart, &stop), LifecycleOutcome::Superseded);

        set_flag(&gate);
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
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
                    value: ir::Expr::Value(Value::Str(name.to_string())),
                },
                ir::Arg {
                    name: Some("force".into()),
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
                value: ir::Expr::Value(Value::Duration(ms)),
            }],
        )
    }

    /// `daemon.<verb>(<target>)` naming the service `target`, with `wait` left to the
    /// default when `None`.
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
            value: ir::Expr::Def(ir::DefRef {
                kind: afkd_lang::ast::DefKind::Service,
                identity: target.to_string(),
            }),
        }];
        if let Some(wait) = wait {
            args.push(ir::Arg {
                name: Some("wait".into()),
                value: ir::Expr::Value(Value::Bool(wait)),
            });
        }
        call_stmt("daemon", verb, args)
    }

    /// The marker names recorded so far, in order.
    fn markers(fs: &StdArc<MockFs>) -> Vec<String> {
        fs.deleted()
            .iter()
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect()
    }

    /// Spin until `needle` has been recorded, up to a generous deadline — the marker-log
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
        // The card's ordering criterion, and §4's motivating sequence: `afkd_stop db;
        // afkd_start db2` in one body. The stop's `wait true` (the `Named` default) is
        // what makes `db`'s cleanup happen-before `db2`'s init — the chain being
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
            InterpRunner::with_fs(RecordingClock::new(Vec::new()), StdArc::clone(&fs)),
            vec![Tick::UntilStop],
            code_body(vec![
                lifecycle(afkd_lang::LifecycleAction::Stop, "db", None),
                lifecycle(afkd_lang::LifecycleAction::Start, "db2", None),
            ]),
            Body::default(),
        );
        let db = interp_service(
            "db",
            InterpRunner::with_fs(
                RecordingClock::parkable(vec![Tick::Park], StdArc::clone(&switch)),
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
            InterpRunner::with_fs(RecordingClock::new(Vec::new()), StdArc::clone(&fs)),
            vec![Tick::UntilStop],
            code_body(vec![marker("db2-init")]),
            Body::default(),
        );
        // Parked at boot, so only the driver's `afkd_start` can run its `init`.
        db2.autostart = false;

        let (sender, _events, signals, run) = spawn_run(vec![driver, db, db2]);
        wait_for_marker(&fs, "db-cleanup-entered");
        assert!(
            !markers(&fs).contains(&"db2-init".to_string()),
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
            InterpRunner::with_fs(RecordingClock::new(Vec::new()), StdArc::clone(&fs)),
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
                RecordingClock::parkable(vec![Tick::Park], StdArc::clone(&switch)),
                StdArc::clone(&fs),
            ),
            vec![Tick::UntilStop],
            Body::default(),
            code_body(vec![
                // Blocks on the switch, not on the stop: the terminal edge is held open.
                sleep(Duration::from_secs(3600)),
                marker("db-cleanup"),
            ]),
        );

        let (sender, _events, signals, run) = spawn_run(vec![driver, db]);
        wait_for_marker(&fs, "driver-after");
        assert!(
            !markers(&fs).contains(&"db-cleanup".to_string()),
            "the step returned while the target's terminal edge was still parked: {:?}",
            markers(&fs),
        );

        // Release the parked cleanup so the drain can settle and no thread leaks.
        drop(sender);
        signals.release();
        switch.cancel();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
        assert!(markers(&fs).contains(&"db-cleanup".to_string()));
    }

    #[test]
    fn a_default_wait_on_another_service_never_deadlocks_the_service_thread() {
        // The card's "no service-thread deadlock on the default" criterion: a bare,
        // block-less `afkd_stop <other>` waits (the `Named` default), resolves, and the
        // driver reaches its next step — the whole run then drains gracefully. The twin
        // case, a step naming its **own** service, defaults to no wait and returns at once.
        let fs = StdArc::new(MockFs::new());
        let driver = interp_service(
            "driver",
            InterpRunner::with_fs(RecordingClock::new(Vec::new()), StdArc::clone(&fs)),
            vec![Tick::UntilStop],
            code_body(vec![
                lifecycle(afkd_lang::LifecycleAction::Stop, "db", None),
                // `driver` naming itself: the default resolves to `wait false`, so this
                // enqueues its own stop and returns rather than waiting on its own join.
                lifecycle(afkd_lang::LifecycleAction::Stop, "driver", None),
                marker("driver-after"),
            ]),
            Body::default(),
        );
        let db = interp_service(
            "db",
            InterpRunner::with_fs(RecordingClock::new(Vec::new()), StdArc::clone(&fs)),
            vec![Tick::UntilStop],
            Body::default(),
            code_body(vec![marker("db-cleanup")]),
        );

        let (sender, _events, signals, run) = spawn_run(vec![driver, db]);
        wait_for_marker(&fs, "driver-after");
        assert!(
            marker_at(&fs, "db-cleanup") < marker_at(&fs, "driver-after"),
            "the waited stop resolved before the driver moved on: {:?}",
            markers(&fs),
        );

        drop(sender);
        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
    }

    #[test]
    fn a_global_stop_releases_a_parked_waiter_and_the_step_proceeds() {
        // Obligation 6, half 2, at the level it matters: the ack's wake is a child of the
        // waiting step's own `ctx.stop`, so the drain's token flip cascades in, the wait
        // resolves `Interrupted`, and the step **proceeds** — shutdown is not a run
        // failure. `db`'s cleanup is parked, so nothing but the cascade can release the
        // driver's wait.
        let switch = crate::testutil::ParkSwitch::new();
        let fs = StdArc::new(MockFs::new());
        let driver = interp_service(
            "driver",
            InterpRunner::with_fs(RecordingClock::new(Vec::new()), StdArc::clone(&fs)),
            vec![Tick::UntilStop],
            code_body(vec![
                lifecycle(afkd_lang::LifecycleAction::Stop, "db", None),
                marker("driver-after"),
            ]),
            Body::default(),
        );
        let db = interp_service(
            "db",
            InterpRunner::with_fs(
                RecordingClock::parkable(vec![Tick::Park], StdArc::clone(&switch)),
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
        assert!(!markers(&fs).contains(&"driver-after".to_string()));

        // The global drain flips the driver's stop, which cascades into the ack's wake.
        drop(sender);
        signals.release();
        wait_for_marker(&fs, "driver-after");

        switch.cancel();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
    }

    #[test]
    fn a_waiting_stop_blocks_until_the_gated_run_finishes() {
        // Acceptance #2 + #3: a cooperative `Stop` on a service whose run is in flight
        // settles to `Stopped` ONLY when that run finishes — however long it takes — and its
        // `wait true` waiter resolves the real stop (`Completed`), never `Undelivered`.
        // Without the old escalation this settles exactly once, on the run's edge.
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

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
        wait_for(&events, "paused:svc:true");
        {
            let seen = events.lock().unwrap();
            assert_eq!(
                seen.iter().filter(|e| *e == "paused:svc:true").count(),
                1,
                "the stop settles exactly once, got {seen:?}",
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

    #[test]
    fn a_graceful_drain_waits_for_the_gated_run() {
        // Acceptance #4: a graceful drain (`afkd_quit`) waits for an in-flight run however
        // long it takes — it must not complete early by abandoning the join. A single
        // interrupt enters the drain; while the gated run is held open the run has not
        // returned; releasing the gate lets the join land and the drain finishes `Graceful`,
        // never a forced kill. The exact inverse of the deleted wedged-drain escalation.
        let runner = GatedRunner::new();
        let entered = runner.entered_signal();
        let gate = runner.gate();
        // Headless drain (no control channel), exactly as the binary builds a `run`.
        let supervisor = Supervisor::new(vec![gated_service("svc", runner)]);

        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);

        // Hand the outcome back on an mpsc so the test can bound it with `recv_timeout`.
        let (done_tx, done_rx) = mpsc::channel();
        let run = thread::spawn(move || {
            let outcome = supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {});
            let _ = done_tx.send(outcome);
        });

        wait_flag(&entered, "entered");
        // A single interrupt: the graceful drain. The gated run ignores the broadcast stop.
        signals.release();

        // The drain does NOT complete while the run is in flight — it is waiting for the
        // join to land, not abandoning it.
        assert_eq!(
            done_rx.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout),
            "a graceful drain waits for the in-flight run — it must not finish early",
        );

        // Release the run: its join lands, the drain settles the card and finishes
        // `Graceful` — never a forced kill.
        set_flag(&gate);
        let outcome = done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the drain completes once the run finishes");
        assert_eq!(outcome, Shutdown::Graceful);
        assert!(
            !groups.killed(),
            "the drain waited for the run — no forced kill"
        );

        run.join().unwrap();
    }

    #[test]
    fn a_cooperative_stop_settles_exactly_once() {
        // A healthy cooperative `Stop` settles via the ordinary `finish_stop` path exactly
        // once — no escalation `service_error`, no timeout fault line, one `paused:svc:true`.
        // With the join deadline removed there is no spurious-timeout path left that could
        // ever perturb a normal stop.
        let sink = RecordingSink::shared();
        let svc = SupervisedService {
            name: "svc".to_string(),
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            // A cooperative drive: the flipped stop ends it on the next tick (no wedge).
            clock: Arc::new(FakeClock::new(vec![Tick::UntilStop])),
            runner: Arc::new(RecordingRunner::new()),
            init: Body::default(),
            cleanup: Body::default(),
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: Arc::clone(&sink) as Arc<dyn LogSink>,
            trace: SupervisedService::noop_trace(),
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

        wait_for(&events, "armed:svc");
        sender.send(ServiceControl::Stop("svc".into()));
        wait_for(&events, "paused:svc:true");

        signals.release();
        let outcome = join_within(run, RUN_DEADLINE);
        assert_eq!(outcome, Shutdown::Graceful);
        assert!(!groups.killed());

        // The ordinary Running stop settled exactly once via `finish_stop`; no escalation
        // event and no timeout fault line leaked onto the healthy path.
        let seen = events.lock().unwrap();
        assert_eq!(
            seen.iter().filter(|e| *e == "paused:svc:true").count(),
            1,
            "a cooperative stop settles exactly once, got {seen:?}",
        );
        assert!(
            !seen.iter().any(|e| e.starts_with("service_error:svc:")),
            "a cooperative stop must not surface a timeout error, got {seen:?}",
        );
        assert!(
            sink.texts().is_empty(),
            "a cooperative stop writes no timeout fault line, got {:?}",
            sink.texts(),
        );
    }

    // ---- ADR-0047 #8: a base name addresses the whole instance family ------------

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

    /// Send `command` addressed at a **family** and block on the folded answer — what a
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
        // Decision #8 over the **real** select loop: naming the base acts on the base and
        // on every live copy of it, and the members' acks fold into the one answer the
        // waiting step hears. The fourth copy is minted the way an `instances auto` pool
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
    fn a_family_of_copy_zero_alone_is_still_reached() {
        // An `instances auto` pool with nothing minted yet: only `bosse.0` is live, so the
        // family of `bosse` has one member that is **not** the operand's own name. The
        // single dispatch would look `bosse` up, find nothing and answer `NoOp`; the family
        // dispatch reaches copy 0 and parks it.
        let stop = StopToken::new();
        let (copy0, _log) = family_member("bosse.0");
        let (sender, events, signals, run) = spawn_run(vec![copy0]);
        wait_for(&events, "armed:bosse.0");

        assert_eq!(
            family_awaited(&sender, ServiceControl::Stop("bosse".into()), &stop),
            LifecycleOutcome::Completed,
        );
        wait_for(&events, "paused:bosse.0:true");

        signals.release();
        assert_eq!(run.join().unwrap(), Shutdown::Graceful);
    }

    #[test]
    fn a_family_of_one_and_an_unknown_base_both_take_the_single_dispatch() {
        // The fall-through the fan-out rests on: an ordinary service is a family of one and
        // its verb behaves byte for byte as it does today, and a name no service carries
        // still resolves `NoOp` at once rather than hanging the step.
        let stop = StopToken::new();
        let (sender, events, signals, run) = spawn_run(vec![service("svc", vec![Tick::UntilStop])]);
        wait_for(&events, "armed:svc");

        assert_eq!(
            family_awaited(&sender, ServiceControl::Stop("ghost".into()), &stop),
            LifecycleOutcome::NoOp,
        );
        assert_eq!(
            family_awaited(&sender, ServiceControl::Stop("svc".into()), &stop),
            LifecycleOutcome::Completed,
        );
        wait_for(&events, "paused:svc:true");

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
                &tx,
                &reporter,
                &sender,
                &MockProcessGroups::new(),
                &ActiveRuns::new(),
                None,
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
                service: service.to_string(),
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
            thread::sleep(std::time::Duration::from_millis(20));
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

        /// Block until `needle` is in the log, panicking past a generous deadline. A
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
                thread::sleep(std::time::Duration::from_millis(5));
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
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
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
            name: name.to_string(),
            autostart: true,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base())),
            runner,
            clock: Arc::new(FakeClock::new(ticks)),
            init,
            cleanup,
            lifecycle_base: base(),
            host_requirements: Vec::new(),
            sink: SupervisedService::stdio_sink(),
            trace: SupervisedService::noop_trace(),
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
        // The lane covers the **runs**, so that is what the disjointness is asserted
        // over. The lifecycle bodies stay in the fixture deliberately — they are what
        // a real queued service has, and the wrap has to keep working with them there
        // — but they are free to overlap now.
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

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
            thread::sleep(std::time::Duration::from_millis(5));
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
    fn two_unqueued_services_are_free_to_overlap() {
        // The non-vacuity companion to the test above: the *same* two services with no
        // lane really do overlap, so "did not overlap" above is the queue's doing and
        // not the drive loop's. Both runs are pinned inside a gate the test opens only
        // once both are live, which makes the overlap deterministic rather than likely.
        let shared = LaneLog::default();
        let gate = Arc::new(Gate::default());
        let services = vec![
            lane_service(
                "a",
                LaneRunner::new("a", &shared).gated(&gate),
                vec![Tick::Elapsed, Tick::UntilStop],
                Body::default(),
                Body::default(),
                None,
            ),
            lane_service(
                "b",
                LaneRunner::new("b", &shared).gated(&gate),
                vec![Tick::Elapsed, Tick::UntilStop],
                Body::default(),
                Body::default(),
                None,
            ),
        ];
        let supervisor = Supervisor::new(services);
        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let peak = Arc::clone(&shared.peak);
        let run =
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

        // Both runs are inside their bodies at the same moment — impossible on a lane.
        let deadline = std::time::Instant::now() + RUN_DEADLINE;
        while peak.load(SeqCst) < 2 {
            assert!(
                std::time::Instant::now() < deadline,
                "two unqueued runs never overlapped, so the lane test proves nothing"
            );
            thread::sleep(std::time::Duration::from_millis(5));
        }
        gate.open();
        signals.release();
        assert_eq!(join_within(run, RUN_DEADLINE), Shutdown::Graceful);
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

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
                entries.contains(&tag.to_string()),
                "{tag} never landed under the hold: {entries:?}"
            );
        }
        assert_eq!(slot.waiting(), 0, "a lifecycle body took a ticket");

        signals.release();
        assert_eq!(join_within(run, RUN_DEADLINE), Shutdown::Graceful);
        // The drain, too, ran both `cleanup`s with the lane never released.
        assert!(
            shared.entries().contains(&"exit a/cleanup".to_string()),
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
    fn an_unqueued_run_announces_no_queue_event() {
        // An **uncontended** run is byte-for-byte today's run. Two legs, because
        // there are two ways to be uncontended: a service naming no queue at all, and a
        // service naming one whose lane happens to be free — neither waits, so neither
        // announces. And no `step:*:queue *` crumb survives anywhere; the state replaced
        // it.
        for lane in [None, Some(QueueSlot::new("heavy"))] {
            let shared = LaneLog::default();
            let svc = lane_service(
                "svc",
                LaneRunner::new("svc", &shared),
                vec![Tick::Elapsed, Tick::UntilStop],
                Body::default(),
                Body::default(),
                lane.clone(),
            );
            let reporter = Arc::new(RecordingReporter::new());
            let events = reporter.events();
            let supervisor = Supervisor::new(vec![svc]).with_reporter(reporter);
            let signals: Arc<dyn SignalSource + Send + Sync> = Arc::new(ScriptedSignals::new(1));
            let groups = MockProcessGroups::new();

            assert_eq!(
                supervisor.run(signals, &groups, &|_: &str| {}),
                Shutdown::Graceful
            );

            let seen = events.lock().unwrap();
            assert!(
                seen.iter().any(|e| e == "run_ok:svc"),
                "the run did not run (lane {lane:?}): {seen:?}"
            );
            assert!(
                !seen
                    .iter()
                    .any(|e| e.starts_with("queued:") || e.starts_with("step:svc:queue")),
                "an uncontended run announced a lane (lane {lane:?}): {seen:?}"
            );
        }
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
                &"queued:svc:heavy".to_string(),
                &"run_started:svc".to_string(),
                &"run_ok:svc".to_string(),
            ],
            "the wait must be announced before the run bracket, and no crumb after it: \
             {seen:?}"
        );
    }

    #[test]
    fn a_queued_runs_span_excludes_the_wait() {
        // The engine-measured run
        // duration is the **body's**, not body + wait. `svc` is parked behind `holder`'s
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
                self.0.lock().unwrap().push((service.to_string(), elapsed));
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
        //: they do not wait for it, so the hold outlives the join.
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
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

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
            thread::spawn(move || supervisor.run(sig_for_run, &MockProcessGroups::new(), &|_| {}));
        (sender, signals, run)
    }

    /// [`QueueSlot::hold`], retried to a deadline instead of panicking on the first
    /// refusal.
    ///
    /// For the one shape `hold` cannot serve: taking the lane the instant a **run
    /// completion event** is observed. The queue wrap sits *outside* the reporter, so a
    /// run's lane guard is released after its `run_ok`/`run_failed` is emitted — the
    /// lane is free microseconds later, but `hold` panics on the spot rather than waiting.
    /// A free lane is taken even under a flipped stop and a held one returns `None` at
    /// once, so this is a poll, never a wait on the lane itself.
    fn hold_when_free(slot: &QueueSlot) -> crate::queue::QueueGuard<'_> {
        let deadline = std::time::Instant::now() + RUN_DEADLINE;
        loop {
            let stop = StopToken::new();
            stop.stop();
            if let Some(guard) = slot.acquire(afkd_lang::QueuePriority::Normal, &stop) {
                return guard;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "`{}` never came free",
                slot.name()
            );
            thread::sleep(std::time::Duration::from_millis(2));
        }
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
    fn a_restart_settles_while_a_lane_mate_holds_the_lane() {
        // The reported symptom, end to end: a `Restart` is how an operator reloads one
        // service's config, and it tears the service down through `cleanup` and back up
        // through a fresh `init`. With those on the lane it parked behind the lane-mate's
        // build — no `Stopped` edge, no re-arm, an ack that never resolved, and a row in
        // `afkd top` that simply hung. Here `holder` is pinned inside its run for the
        // whole test, so the restart only settles if neither body waits for the lane.
        let shared = LaneLog::default();
        let slot = QueueSlot::new("heavy");
        let gate = Arc::new(Gate::default());
        let runner = RecordingRunner::new();
        let log = runner.log();
        let services = vec![
            gated_lane_holder(&shared, &gate, &slot),
            queued_service(
                "svc",
                Arc::new(runner),
                // One park per arm: the original, then the restart's.
                vec![Tick::UntilStop, Tick::UntilStop],
                RecordingRunner::body("init"),
                RecordingRunner::body("cleanup"),
                Some(Arc::clone(&slot)),
            ),
        ];
        let stop = StopToken::new();
        let (sender, events, signals, run) = spawn_run(services);

        wait_for(&events, "armed:svc");
        shared.wait_for_entry("enter holder/run");

        assert_eq!(
            awaited(
                &sender,
                ServiceControl::Restart { name: "svc".into() },
                &stop
            ),
            LifecycleOutcome::Completed,
            "the restart never settled while the lane was held"
        );
        wait_for_count(&events, "armed:svc", 2);
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                "init".to_string(),
                "cleanup".to_string(),
                "init".to_string(),
            ],
            "the restart's cleanup and its fresh init must both have run"
        );
        // …and none of it waited: the gate is still shut, so `holder` is still inside the
        // run it entered before the `Restart` was ever sent.
        let entries = shared.entries();
        assert!(
            !entries.contains(&"exit holder/run".to_string()),
            "the hold lifted before the restart settled, so this proved nothing: {entries:?}"
        );

        gate.open();
        signals.release();
        assert_eq!(join_within(run, RUN_DEADLINE), Shutdown::Graceful);
    }

    #[test]
    fn a_lane_mates_in_flight_run_never_delays_the_others_init() {
        // `holder` is pinned inside its own run
        // rather than the test thread sitting on the slot. `svc` is boot-stopped and
        // started by control only once that hold is an observed fact, so its `init`
        // provably meets a busy lane — and must still run start to finish and arm.
        let shared = LaneLog::default();
        let slot = QueueSlot::new("heavy");
        let gate = Arc::new(Gate::default());
        let mut svc = lane_service(
            "svc",
            LaneRunner::new("svc", &shared),
            vec![Tick::UntilStop],
            RecordingRunner::body("init"),
            RecordingRunner::body("cleanup"),
            Some(Arc::clone(&slot)),
        );
        svc.autostart = false;
        let stop = StopToken::new();
        let (sender, events, signals, run) =
            spawn_run(vec![gated_lane_holder(&shared, &gate, &slot), svc]);

        shared.wait_for_entry("enter holder/run");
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
            "the start never settled while the lane was held"
        );
        wait_for(&events, "armed:svc");

        let entries = shared.entries();
        for tag in ["enter svc/init", "exit svc/init"] {
            assert!(
                entries.contains(&tag.to_string()),
                "{tag} never landed under the hold: {entries:?}"
            );
        }
        assert!(
            !entries.contains(&"exit holder/run".to_string()),
            "the hold lifted before `svc` armed: {entries:?}"
        );
        // The structural half: it did not merely win a race, it never took a ticket.
        assert_eq!(slot.waiting(), 0, "the `init` queued on the lane");

        gate.open();
        signals.release();
        assert_eq!(join_within(run, RUN_DEADLINE), Shutdown::Graceful);
    }

    #[test]
    fn a_cleanup_runs_on_a_held_lane_when_init_faults_and_when_the_drive_returns_clean() {
        // The lane is held by the test thread from before boot and never released, so
        // both `cleanup`s run against a lane they cannot get.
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
        while *bad_init_log.lock().unwrap() != ["init".to_string(), "cleanup".to_string()] {
            assert!(
                std::time::Instant::now() < deadline,
                "the faulted `init`'s cleanup never ran on the held lane: {:?}",
                bad_init_log.lock().unwrap()
            );
            thread::sleep(std::time::Duration::from_millis(5));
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
            vec!["init".to_string(), "cleanup".to_string()],
            "a clean drive return must still clean up on a held lane"
        );
        drop(held);
    }

    #[test]
    fn a_cleanup_runs_on_a_held_lane_after_a_faulted_run() {
        // The lane is deliberately free at boot, because the fault has to happen inside
        // a run that really ran; the hold is taken only once `run_failed` is observed.
        // That observation *races* the guard drop — the queue wrap sits **outside** the
        // reporter, so the run's lane guard is released just after its `run_failed` —
        // which is why the hold is `hold_when_free`'s retrying one rather than `hold`'s
        // panicking single shot.
        let slot = QueueSlot::new("heavy");
        let runner = RecordingRunner::faulting_on("run");
        let log = runner.log();
        let svc = queued_service(
            "svc",
            Arc::new(runner),
            vec![Tick::Elapsed, Tick::UntilStop],
            RecordingRunner::body("init"),
            RecordingRunner::body("cleanup"),
            Some(Arc::clone(&slot)),
        );
        let reporter = Arc::new(RecordingReporter::new());
        let supervisor = Supervisor::new(vec![svc]).with_reporter(Arc::clone(&reporter) as Arc<_>);
        let signals = Arc::new(GatedSignals::new());
        let sig_for_run: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&signals) as Arc<dyn SignalSource + Send + Sync>;
        let groups = Arc::new(MockProcessGroups::new());
        let groups_for_run = Arc::clone(&groups);
        let run =
            thread::spawn(move || supervisor.run(sig_for_run, groups_for_run.as_ref(), &|_| {}));

        assert!(
            reporter.wait_for("run_failed:svc:", RUN_DEADLINE),
            "the run never faulted: {:?}",
            reporter.snapshot()
        );
        // Its only remaining tick is `UntilStop`, so nothing can be contending for the
        // lane now — the retry only ever absorbs the faulted run's own guard drop.
        let held = hold_when_free(&slot);
        assert_eq!(
            *log.lock().unwrap(),
            vec!["init".to_string(), "run".to_string()],
            "`cleanup` must not have run yet"
        );
        assert_eq!(slot.waiting(), 0);

        signals.release();
        assert_eq!(join_within(run, RUN_DEADLINE), Shutdown::Graceful);
        assert_eq!(
            *log.lock().unwrap(),
            vec!["init".to_string(), "run".to_string(), "cleanup".to_string(),],
            "a faulted drive must still clean up on a held lane"
        );
        drop(held);
    }
}
