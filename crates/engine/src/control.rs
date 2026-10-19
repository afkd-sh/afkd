//! The control seam: the **write-side** mirror of the read-only
//! [`Reporter`](crate::report::Reporter) (ADR-0026).
//!
//! Where the observer carries events *out* of the supervisor, this carries
//! commands *in*: a front-end (the `afkd-tui` dashboard) can **start** or
//! **stop** an *individual* service while the supervisor runs. The seam is
//! **OS-free and vendor-blind** — a plain enum naming a service by `String`, with
//! no TTY, no `std::process`, and no render vocabulary, exactly like the observer.
//!
//! The supervisor owns the receiver; the front-end holds the sender. Like the
//! observer's `with_reporter`, the front-end's control channel is **optional**: the
//! supervisor takes an `Option<Receiver<ControlRequest>>`, and with `None` attached the
//! headless `run` path dispatches nothing a front-end sent.
//!
//! A **running step** reaches the same sink through the write-side [`ControlHandle`] the
//! supervisor seeds onto every [`RunContext`](crate::context::RunContext) — the exact
//! mirror of the read-only [`ReportHandle`](crate::report::ReportHandle) (ADR-0052 §5).
//! The supervisor mints *that* channel itself, so a lifecycle step behaves identically
//! under `run` and `run -i`. Outside a supervised service the handle is
//! [detached](ControlHandle::noop) and every send is inert.
//!
//! A command that a step wants to **wait on** rides the same channel as a
//! [`ControlRequest`] carrying a single-shot [`AckSender`], which the supervisor resolves
//! from the beats it already runs (ADR-0052 §5a). The step blocks on the paired
//! [`AckWaiter`]; the seam is *total* because [`AckSender`]'s `Drop` releases the waiter
//! as [`LifecycleOutcome::Undelivered`], so a request that dies undispatched never hangs
//! its service thread.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::clock::{Clock, WaitOutcome};
use crate::schedule::MAX_WAIT;
use crate::supervisor::SupervisedService;
use crate::sync::StopToken;

/// A command into the supervisor naming one service (ADR-0026, ADR-0028).
///
/// Names a service — and, for the reload primitives, carries the engine-native
/// [`SupervisedService`] recipe the command arms from. It still names no OS or
/// process concept; the recipe is an engine type built by the wiring, not a config or
/// vendor one. The supervisor reads these off the receiver half ([`control_channel`])
/// and dispatches per-service start/stop:
///
/// - [`Start`](ServiceControl::Start) — re-run the service's `init`, then re-arm its
///   trigger on a fresh thread with a fresh stop. A no-op if it is not currently
///   stopped. With `recipe: Some(_)` the supervisor **replaces** the retained spec
///   with the supplied one before arming (the ADR-0028 replaceable-spec amendment, so
///   a reloaded service starts onto the current config); with `None` it re-arms from
///   the retained spec (today's headless behaviour, byte-for-byte).
/// - [`Stop`](ServiceControl::Stop) — flip *that* service's stop so its in-flight
///   run drains, run its `cleanup`, then park the service. A no-op if it is
///   already stopped.
/// - [`Restart`](ServiceControl::Restart) — stop the named service and re-arm it **on
///   the `Stopped` edge** (ADR-0052 §5): the supervisor flips the stop exactly as
///   `Stop` does and, when the joiner reports the thread (and its `cleanup`) finished,
///   re-arms instead of parking. On an already-stopped target there is nothing to drain,
///   so it simply starts it. A no-op on a `Stopping`/`Restarting`/unknown service. The
///   edge lives **inside** the supervisor precisely so a headless lifecycle step gets a
///   restart the interactive front-end's `pending_restart` tracker cannot provide, and so
///   a naive `Stop`-then-`Start` cannot race the `Start` guard.
/// - [`Run`](ServiceControl::Run) — deliver an **operator run signal** to the named
///   service's trigger (the `[t]` key, which forces one run of any idle service): route
///   it to the running service's retained `Trigger` via
///   [`Trigger::run_now`](crate::trigger::Trigger::run_now), whatever its kind, so its blocked
///   drive loop runs once. A no-op if the service is not currently running (a
///   parked/again-arming service has no live drive to run; the UI already gates it to a
///   running, idle service).
/// - [`Force`](ServiceControl::Force) — the **manual abandon** the STOP_JOIN_GRACE
///   rip-out queued: force-settle a service **stuck in `Stopping`/`Restarting`** into a
///   terminal *poisoned* state **now**, without waiting for its (possibly wedged) thread
///   to join. First it **SIGKILLs the wedged run's in-flight run child group** (ADR-0026):
///   the live agent and everything it spawned die immediately, so a killed service can no
///   longer act on the world (send its mail, write its file) after the operator stopped it.
///   Rust cannot kill a *thread*, though, so the abandoned thread itself is still **leaked**
///   — with whatever socket/fd it holds — until it finally exits on its own; the service is
///   marked poisoned and refuses a re-arm for exactly that long, and the reason string says
///   so. The joiner spawned at `Stop`/`Restart` dispatch outlives the abandon, so the leaked
///   thread's late `Event::Stopped` is **reclaimed**: the service parks `Stopped`, the poison
///   lifts, and a re-arm works with no daemon restart. A no-op on any state that is not
///   mid-stop (a
///   `Running`/`Idle` service takes a plain `Stop`; a `Stopped` one has nothing to force),
///   on an unknown name, or when the wedged run's child already exited (no group to cut).
/// - [`Crashed`](ServiceControl::Crashed) — the **engine-internal** notice a service
///   thread posts when its `init` faulted: "this arm is over, join it and park it". Never
///   sent by a front-end. The supervisor joins that exact thread (matched by
///   [`ThreadId`](std::thread::ThreadId), so a notice that arrives after an operator
///   `[r]` already re-armed cannot park the fresh thread) and settles the entry
///   `Stopped`, so a later `Start` re-arms it. The settle **re-announces the crash**
///   (`service_crashed` with the carried `reason`) rather than emitting
///   `service_paused(true)`: the card keeps its `Crashed` alarm, and a `Start` that
///   raced the crash window — refused while the entry was still `Running` — is folded
///   out of its optimistic `Starting` badge by that edge instead of stranding there.
/// - [`Insert`](ServiceControl::Insert) — park a brand-new service as **Stopped**
///   carrying its arm-recipe (ADR-0028 reload "added" case); a later `Start` arms it.
///   A no-op if a service of that name already exists.
/// - [`Remove`](ServiceControl::Remove) — drop a **stopped** service's entry entirely,
///   the inverse of `Insert` and the second half of an `instances auto` retire
///   (ADR-0047). A no-op unless the entry is `Stopped` — its thread joined, its retained
///   spec inert — so it can never race a live thread; a no-op on an unknown name too.
/// - [`Restage`](ServiceControl::Restage) — stage a supplied recipe **beside** a service's
///   retained spec, leaving both the live spec and the run state untouched (no stop, no
///   re-arm). A **running** instance keeps driving its old recipe — and the run gate that
///   recipe's trigger owns, so an operator `Run` still reaches it while staged — until the
///   operator's next `Restart` adopts the staged one (ADR-0028 cold reload — a changed
///   running service is *staged*, not bounced); a **stopped** entry has nothing to protect,
///   so its next `Start` arms straight from the staged spec. A no-op on an unknown name.
///
/// **Not `Clone`/`PartialEq`/`Eq`/derived-`Debug`:** a [`SupervisedService`] carries
/// trait objects (its trigger/runner/clock/sink), so the enum cannot derive those. A
/// hand-written [`Debug`](std::fmt::Debug) prints the variant + service name and elides
/// the opaque recipe; tests match on the variant rather than comparing by value.
pub enum ServiceControl {
    /// Start (re-arm) the named service — only if it is currently stopped. `recipe`
    /// `Some(_)` replaces the retained spec before arming; `None` re-arms from it.
    Start {
        /// The service to (re-)arm.
        name: String,
        /// The replacement arm-recipe, or `None` to re-arm from the retained spec.
        recipe: Option<Box<SupervisedService>>,
    },
    /// Stop (drain → cleanup → park) the named service — only if it is running.
    Stop(String),
    /// Stop the named service and re-arm it on the `Stopped` edge (ADR-0052 §5); on an
    /// already-stopped service, start it. A no-op while a stop is already in flight
    /// (`Stopping`/`Restarting`) or on an unknown name.
    Restart {
        /// The service to stop-then-re-arm.
        name: String,
    },
    /// Deliver an operator run signal to the named service's trigger, forcing one run
    /// whatever its kind — only if it is currently running. A no-op otherwise (nothing
    /// to run).
    Run {
        /// The service whose trigger to run.
        name: String,
    },
    /// Force-abandon a service stuck mid-stop into a terminal **poisoned** state now:
    /// SIGKILL its in-flight run's child group (the live agent + descendants, ADR-0026)
    /// then leak its (possibly wedged) thread rather than waiting on the join. A no-op
    /// unless the service is `Stopping`/`Restarting`.
    Force(String),
    /// Engine-internal: the named service's arm ended because its `init` faulted, on the
    /// thread identified by `thread`. Join that thread and park the entry `Stopped` so a
    /// later `Start` re-arms it, re-announcing the crash on the settle. A no-op unless the
    /// entry is still `Running` on that exact thread.
    Crashed {
        /// The service whose arm crashed.
        name: String,
        /// The fault that downed the `init`, re-announced on the settle.
        reason: String,
        /// The crashed arm's own thread, so a stale notice cannot park a fresh one.
        thread: std::thread::ThreadId,
    },
    /// Park a brand-new service as Stopped carrying its arm-recipe (ADR-0028); a
    /// later `Start` arms it. A no-op if the name already exists.
    Insert(Box<SupervisedService>),
    /// Drop a **stopped** service's entry from the supervisor's table, so nothing
    /// remains of it — the inverse of [`Insert`](Self::Insert). The retired half of an
    /// `instances auto` pool (ADR-0047): the controller stops the copy, and drops it on
    /// the `Stopped` edge.
    ///
    /// A **documented no-op unless the entry's state is `Stopped`** (its thread joined,
    /// its retained spec inert) and on an unknown name. That guard is what makes the verb
    /// safe: it can never race a live thread, drop a service mid-`cleanup`, or strand a
    /// force-abandoned entry whose leaked thread still holds a board claim. An operator
    /// who re-arms a retiring copy before the remove lands therefore keeps it.
    Remove(String),
    /// Stage `recipe` beside a service's retained spec, leaving the live spec and the run
    /// state untouched — the next re-arm adopts the staged spec (ADR-0028). A running
    /// instance therefore keeps its old recipe *and* its live run gate. A no-op on an
    /// unknown name.
    Restage {
        /// The service to stage the recipe on.
        name: String,
        /// The staged replacement recipe a later re-arm adopts.
        recipe: Box<SupervisedService>,
    },
}

impl std::fmt::Debug for ServiceControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Print the variant + service name; the recipe is opaque (trait objects), so it
        // is elided to keep the seam vendor-blind and the impl total.
        match self {
            ServiceControl::Start { name, recipe } => f
                .debug_struct("Start")
                .field("name", name)
                .field("recipe", &recipe.as_ref().map(|_| "<recipe>"))
                .finish(),
            ServiceControl::Stop(name) => f.debug_tuple("Stop").field(name).finish(),
            ServiceControl::Restart { name } => {
                f.debug_struct("Restart").field("name", name).finish()
            }
            ServiceControl::Run { name } => f.debug_struct("Run").field("name", name).finish(),
            ServiceControl::Force(name) => f.debug_tuple("Force").field(name).finish(),
            ServiceControl::Crashed {
                name,
                reason,
                thread,
            } => f
                .debug_struct("Crashed")
                .field("name", name)
                .field("reason", reason)
                .field("thread", thread)
                .finish(),
            ServiceControl::Insert(svc) => f.debug_tuple("Insert").field(&svc.name).finish(),
            ServiceControl::Remove(name) => f.debug_tuple("Remove").field(name).finish(),
            ServiceControl::Restage { name, .. } => f
                .debug_struct("Restage")
                .field("name", name)
                .field("recipe", &"<recipe>")
                .finish(),
        }
    }
}

/// Why a quitting daemon refuses a command (ADR-0026's 2026-10-07 amendment): the one
/// wording every surface that answers a [`LifecycleOutcome::Refused`] carries.
pub const QUIT_REFUSAL: &str = "the daemon is shutting down";

/// How one dispatched [`ServiceControl`] ended, as reported back to a `wait true`
/// lifecycle step (ADR-0052 §5a).
///
/// Only [`TimedOut`](Self::TimedOut) and [`Refused`](Self::Refused) raise a
/// `Signal::Fault`; every other outcome lets the step proceed. `Interrupted` because
/// shutdown is not a run failure; `Undelivered` because a control reaching no supervisor
/// is inert, never fatal; `Superseded` because the supersede is another actor's decision,
/// not this step's error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleOutcome {
    /// The command reached its terminal state: the service parked `Stopped` (a stop), was
    /// re-armed (a start/restart), or the run was delivered to its gate (a trigger).
    Completed,
    /// A dispatch guard made the command a no-op — the target was in a state the verb
    /// does nothing from, or it names no runtime service.
    NoOp,
    /// Another command overtook this one before it reached its terminal state (a `Stop`
    /// landing on a pending `Restart`, or a drain cancelling one).
    Superseded,
    /// The waiting step's own stop was flipped: the daemon is shutting down.
    Interrupted,
    /// The request never reached a dispatch — a detached handle, a closed channel, the
    /// drain dropping it, or the service table being torn down at run exit.
    Undelivered,
    /// The step's `timeout` elapsed before the command reached its terminal state.
    TimedOut,
    /// The daemon is shutting down and this command would start work in a service its
    /// quit has stopped or is stopping — or it is one a quit never serves (ADR-0026's
    /// 2026-10-07 amendment). Answered, never dropped, so the caller sees why.
    Refused,
}

/// The completion cell an [`AckSender`]/[`AckWaiter`] pair share.
struct AckInner {
    /// The resolved outcome, written exactly once (by `resolve` or by `Drop`).
    outcome: Mutex<Option<LifecycleOutcome>>,
    /// A child of the waiting step's `StopToken`: flipping it wakes the wait, and a
    /// daemon shutdown cascades in through the parent and drains it (ADR-0052 §5a).
    wake: StopToken,
}

/// The supervisor's half of one completion handle: single-shot, and **total** by `Drop`.
///
/// [`resolve`](Self::resolve) stores the outcome and wakes the waiter. Dropping an
/// unresolved sender resolves [`LifecycleOutcome::Undelivered`] instead — the property
/// that lets the drain's drop arm, a closed channel, and the service table's teardown all
/// release their waiters rather than hang them.
pub struct AckSender {
    /// `None` once resolved: taking the `Option` disarms [`Drop`], so `resolve` can
    /// consume `self` while a `Drop` impl exists (no `mem::forget`, no `unsafe`).
    inner: Option<Arc<AckInner>>,
}

impl std::fmt::Debug for AckSender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AckSender")
            .field("armed", &self.inner.is_some())
            .finish()
    }
}

impl AckSender {
    /// Resolve the request as `outcome`: store it, **then** wake the waiter. The store
    /// precedes the flip so a waiter woken by it always finds the cell filled.
    pub fn resolve(mut self, outcome: LifecycleOutcome) {
        let Some(inner) = self.inner.take() else {
            return; // unreachable: `inner` is only taken here and in `Drop`
        };
        fill(&inner, outcome);
    }
}

impl Drop for AckSender {
    /// A request that died without a dispatch releases its waiter as
    /// [`Undelivered`](LifecycleOutcome::Undelivered) — never hangs it (ADR-0052 §5a).
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take() {
            fill(&inner, LifecycleOutcome::Undelivered);
        }
    }
}

/// Store `outcome` in the shared cell, **then** wake the waiter. Called once per pair —
/// `resolve` consumes the sender and `Drop` takes the same `Option` — so it never
/// overwrites a settled outcome. The lock is released before the flip: the woken waiter
/// takes it to read the cell.
fn fill(inner: &Arc<AckInner>, outcome: LifecycleOutcome) {
    {
        let mut cell = inner.outcome.lock().unwrap_or_else(|p| p.into_inner());
        *cell = Some(outcome);
    }
    inner.wake.stop();
}

/// The waiting step's half of one completion handle: block until the supervisor resolves
/// the request, the step's own stop cascades in, or `timeout` elapses.
pub struct AckWaiter {
    inner: Arc<AckInner>,
}

impl std::fmt::Debug for AckWaiter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AckWaiter").finish()
    }
}

impl AckWaiter {
    /// Mint a connected pair whose wake is a **child** of `stop` (the `RunGate::begin_wait`
    /// idiom), so a daemon shutdown flips it without the supervisor knowing this wait exists.
    pub fn pair(stop: &StopToken) -> (AckSender, AckWaiter) {
        let inner = Arc::new(AckInner {
            outcome: Mutex::new(None),
            wake: stop.child(),
        });
        (
            AckSender {
                inner: Some(Arc::clone(&inner)),
            },
            AckWaiter { inner },
        )
    }

    /// Block until the request resolves, `stop` is flipped, or `timeout` elapses.
    ///
    /// The cell is read **first** on every pass, so a resolve landing before the wait
    /// begins can never be lost; `stop` is checked before the [`WaitOutcome`], which is
    /// `wait_or_run_now`'s own precedence.
    ///
    /// Bounded and unbounded are two different loops. With a `timeout` there is exactly
    /// one `clock.wait`, and an `Elapsed` from it *is* the deadline — the step faults.
    /// Without one the wait rides `MAX_WAIT` like the wall-clock triggers, and `Elapsed`
    /// only means "a minute passed, look again"; it terminates because everything that
    /// flips the wake (a `resolve`, an `AckSender` drop, a parent stop cascade) either
    /// fills the cell or stops the token.
    pub fn wait(
        self,
        clock: &dyn Clock,
        stop: &StopToken,
        timeout: Option<Duration>,
    ) -> LifecycleOutcome {
        match timeout {
            Some(bound) => {
                // Exactly one wait: a resolve that lands before it is not lost, because
                // the cell is read after it, and a `wake` already flipped returns at once.
                let waited = clock.wait(bound, &self.inner.wake);
                if let Some(outcome) = self.settled(stop) {
                    return outcome;
                }
                match waited {
                    WaitOutcome::Elapsed => LifecycleOutcome::TimedOut,
                    // Woken with an empty cell and no stop: nothing left to wait for that
                    // this loop could observe, so treat it as a drain (`wait_or_run_now`'s
                    // spurious-interrupt rule).
                    WaitOutcome::Interrupted => LifecycleOutcome::Interrupted,
                }
            }
            None => loop {
                if let Some(outcome) = self.settled(stop) {
                    return outcome;
                }
                // The `WaitOutcome` is deliberately discarded: unbounded, an `Elapsed`
                // is just the `MAX_WAIT` cap firing, not a deadline.
                clock.wait(MAX_WAIT, &self.inner.wake);
            },
        }
    }

    /// The resolved outcome if the request has settled, else `Interrupted` if the step's
    /// own stop is flipped, else `None` (keep waiting). Cell first, `stop` second.
    fn settled(&self, stop: &StopToken) -> Option<LifecycleOutcome> {
        let cell = *self.inner.outcome.lock().unwrap_or_else(|p| p.into_inner());
        cell.or_else(|| stop.is_stopped().then_some(LifecycleOutcome::Interrupted))
    }
}

/// Whether a request's name addresses **one** service or its whole instance family
/// (ADR-0047 decision #8): `bosse` means every live `bosse.<index>` (or `bosse` itself,
/// when it has no copies), while `bosse.2` means that copy alone.
///
/// Carried on the **envelope**, never inferred from the [`ServiceControl`] variant. Fan-out
/// is a property of how the command was *addressed*, and the same `Stop(name)` is sent by
/// an operator naming a family and by the pool controller retiring one copy it chose —
/// inferring would tear a whole pool down on one retire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlScope {
    /// The name addresses exactly the service it spells. Every sender's default.
    One,
    /// The name addresses its instance family, if it has one — minted only by
    /// [`ControlHandle::send_family`] and its awaiting twin.
    Family,
}

/// One command on the wire, with the optional single-shot handle the supervisor resolves
/// it through (ADR-0052 §5a). `ack: None` is fire-and-forget — every front-end caller, and
/// every `wait false` step.
#[derive(Debug)]
pub struct ControlRequest {
    /// The command to dispatch.
    pub command: ServiceControl,
    /// Where to report the command's terminal state, or `None` to fire and forget.
    pub ack: Option<AckSender>,
    /// Whether `command`'s name addresses one service or its whole instance family.
    pub scope: ControlScope,
}

/// The sender half a front-end holds to drive per-service start/stop. A best-effort
/// handle: a send after the supervisor has wound down is simply dropped (the front-end
/// never back-pressures or panics on the run).
#[derive(Clone, Debug)]
pub struct ControlSender {
    tx: std::sync::mpsc::Sender<ControlRequest>,
}

impl ControlSender {
    /// Send a fire-and-forget control command to the supervisor. Best-effort: a closed
    /// channel (the supervisor wound down) drops the command rather than faulting.
    pub fn send(&self, control: ServiceControl) {
        self.send_request(ControlRequest {
            command: control,
            ack: None,
            scope: ControlScope::One,
        });
    }

    /// Send a request that may carry a completion handle. Best-effort in the same way —
    /// and a closed channel hands the request back inside the discarded `Err`, whose drop
    /// resolves any ack [`Undelivered`](LifecycleOutcome::Undelivered) rather than
    /// stranding its waiter.
    pub fn send_request(&self, request: ControlRequest) {
        let _ = self.tx.send(request);
    }
}

/// The **write-side** handle a running step reaches the supervisor through (ADR-0052 §5)
/// — the exact mirror of the read-only [`ReportHandle`](crate::report::ReportHandle),
/// carried on [`RunContext`](crate::context::RunContext) beside it.
///
/// A Null Object over an optional [`ControlSender`]: **detached** ([`noop`](Self::noop))
/// is the context default, so every `run`/`load`/`doctor` path that never meets a
/// supervisor sends into the void and behaves byte-for-byte as before. The supervisor's
/// [`ReportingRunner`](crate::supervisor::ReportingRunner) stamps the attached handle onto
/// the per-run/per-body context, so `init`, `on_trigger`, and `cleanup` alike can enqueue
/// a [`ServiceControl`] — headless included.
///
/// Sends stay best-effort at every layer: a handle outliving the supervisor (its receiver
/// dropped) is inert, never fatal.
#[derive(Clone, Debug)]
pub struct ControlHandle {
    /// `None` is the detached Null Object; `Some` is the supervisor's own sender.
    sender: Option<ControlSender>,
}

impl ControlHandle {
    /// A **detached** handle: [`send`](Self::send) is inert. The
    /// [`RunContext`](crate::context::RunContext) default, so a step outside a supervised
    /// service never has to handle an absent handle.
    pub fn noop() -> Self {
        Self { sender: None }
    }

    /// An **attached** handle writing onto the supervisor's own control channel.
    pub fn new(sender: ControlSender) -> Self {
        Self {
            sender: Some(sender),
        }
    }

    /// Enqueue `control` onto the supervisor's channel and return. A no-op when detached,
    /// and best-effort when attached — the step never back-pressures or panics on the run.
    ///
    /// The command is **never re-entrant**: enqueue-and-return is what keeps the dispatch
    /// off this thread. It is not *deferred* past this run — the select loop and the
    /// service thread are concurrent, so the supervisor is free to dispatch it while the
    /// run that enqueued it is still running (ADR-0052 §6, as amended).
    pub fn send(&self, control: ServiceControl) {
        if let Some(sender) = &self.sender {
            sender.send(control);
        }
    }

    /// Enqueue `control` carrying a completion handle, returning the [`AckWaiter`] the
    /// step blocks on (ADR-0052 §5a). `None` when **detached**: there is no supervisor to
    /// resolve the request, so a `wait true` step proceeds without waiting — the same
    /// "inert, never fatal" contract [`send`](Self::send) already keeps.
    ///
    /// `stop` is the waiting step's own token; the ack's wake is a child of it, so a
    /// daemon shutdown drains the wait.
    pub(crate) fn send_awaiting(
        &self,
        control: ServiceControl,
        stop: &StopToken,
    ) -> Option<AckWaiter> {
        let sender = self.sender.as_ref()?;
        let (ack, waiter) = AckWaiter::pair(stop);
        sender.send_request(ControlRequest {
            command: control,
            ack: Some(ack),
            scope: ControlScope::One,
        });
        Some(waiter)
    }

    /// [`send`](Self::send) with the name read as a **family** (ADR-0047 decision #8): the
    /// command is dispatched once per live copy of the service it names, and unchanged for
    /// a service with no copies. The only producer of [`ControlScope::Family`], beside its
    /// awaiting twin — so no other call site can inherit fan-out by accident.
    pub(crate) fn send_family(&self, control: ServiceControl) {
        if let Some(sender) = &self.sender {
            sender.send_request(ControlRequest {
                command: control,
                ack: None,
                scope: ControlScope::Family,
            });
        }
    }

    /// [`send_awaiting`](Self::send_awaiting) over a family: the returned waiter resolves
    /// once **every** copy has reached its terminal state, folded into one outcome.
    pub(crate) fn send_family_awaiting(
        &self,
        control: ServiceControl,
        stop: &StopToken,
    ) -> Option<AckWaiter> {
        let sender = self.sender.as_ref()?;
        let (ack, waiter) = AckWaiter::pair(stop);
        sender.send_request(ControlRequest {
            command: control,
            ack: Some(ack),
            scope: ControlScope::Family,
        });
        Some(waiter)
    }
}

/// Build a connected control pair: the [`ControlSender`] a producer holds and the
/// receiver the supervisor owns. A front-end passes its receiver to
/// [`with_control`](crate::supervisor::Supervisor::with_control) as `Some(rx)`; the
/// supervisor mints a second, internal pair for the [`ControlHandle`] it seeds onto every
/// run context (ADR-0052 §5). Both receivers feed the one dispatch.
pub fn control_channel() -> (ControlSender, std::sync::mpsc::Receiver<ControlRequest>) {
    let (tx, rx) = std::sync::mpsc::channel();
    (ControlSender { tx }, rx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{RunContext, RunToken};
    use crate::testutil::{CountingRunner, FakeClock, Tick};
    use crate::trigger::IntervalTrigger;
    use std::sync::Arc;

    /// A minimal parked service named `name`, enough to construct the control
    /// variants; the recipe fields are opaque to the seam.
    fn svc(name: &str) -> Box<SupervisedService> {
        let base = RunContext::new("/work", "/scratch/run1", RunToken::new("run1"));
        Box::new(SupervisedService {
            name: name.to_string(),
            autostart: false,
            stop_on_error: false,
            keeps_runs: true,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base.clone())),
            runner: Arc::new(CountingRunner::new()),
            clock: Arc::new(FakeClock::new(Vec::new())),
            init: Default::default(),
            cleanup: Default::default(),
            lifecycle_base: base,
            host_requirements: Vec::new(),
            sink: SupervisedService::stdio_sink(),
            trace: SupervisedService::noop_trace(),
            queue: None,
        })
    }

    #[test]
    fn debug_names_the_variant_and_service_and_elides_the_recipe() {
        // The hand-written `Debug` prints the variant + service name and renders the
        // opaque recipe as the literal `"<recipe>"` (never dumping the trait objects).
        let stop = format!("{:?}", ServiceControl::Stop("web".into()));
        assert_eq!(stop, r#"Stop("web")"#);

        let run = format!("{:?}", ServiceControl::Run { name: "web".into() });
        assert_eq!(run, r#"Run { name: "web" }"#);

        let restart = format!("{:?}", ServiceControl::Restart { name: "web".into() });
        assert_eq!(restart, r#"Restart { name: "web" }"#);

        let force = format!("{:?}", ServiceControl::Force("web".into()));
        assert_eq!(force, r#"Force("web")"#);

        // The internal crash notice names the service, the fault it re-announces, and the
        // crashed arm's thread; the `ThreadId`'s printed value is not deterministic, so
        // only the prefix is pinned.
        let crashed = format!(
            "{:?}",
            ServiceControl::Crashed {
                name: "web".into(),
                reason: "init step 1 failed: exit status 1".into(),
                thread: std::thread::current().id(),
            }
        );
        assert!(
            crashed.starts_with(
                r#"Crashed { name: "web", reason: "init step 1 failed: exit status 1", thread: "#
            ),
            "the crash notice names its service and thread, got {crashed}"
        );

        let insert = format!("{:?}", ServiceControl::Insert(svc("db")));
        assert_eq!(insert, r#"Insert("db")"#);

        let remove = format!("{:?}", ServiceControl::Remove("db".into()));
        assert_eq!(remove, r#"Remove("db")"#);

        // `Restage` names the service and collapses the opaque staged recipe to a marker.
        let restage = format!(
            "{:?}",
            ServiceControl::Restage {
                name: "web".into(),
                recipe: svc("web"),
            }
        );
        assert_eq!(restage, r#"Restage { name: "web", recipe: "<recipe>" }"#);

        // `recipe: None` re-arms from the retained spec — the map yields `None`.
        let rearm = format!(
            "{:?}",
            ServiceControl::Start {
                name: "web".into(),
                recipe: None,
            }
        );
        assert_eq!(rearm, r#"Start { name: "web", recipe: None }"#);

        // `recipe: Some(_)` replaces the spec — the opaque recipe collapses to a marker.
        let replace = format!(
            "{:?}",
            ServiceControl::Start {
                name: "web".into(),
                recipe: Some(svc("web")),
            }
        );
        assert_eq!(
            replace,
            r#"Start { name: "web", recipe: Some("<recipe>") }"#
        );
    }

    #[test]
    fn a_sent_command_arrives_on_the_receiver() {
        // `ServiceControl` is no longer `PartialEq` (a recipe carries trait objects),
        // so the round-trip is asserted via `matches!` on the variant + name rather
        // than an `assert_eq!` by value (ADR-0028).
        let (sender, rx) = control_channel();
        sender.send(ServiceControl::Stop("svc".into()));
        sender.send(ServiceControl::Run { name: "svc".into() });
        sender.send(ServiceControl::Restart { name: "svc".into() });
        sender.send(ServiceControl::Start {
            name: "svc".into(),
            recipe: None,
        });
        sender.send(ServiceControl::Restage {
            name: "svc".into(),
            recipe: svc("svc"),
        });
        assert!(matches!(rx.recv().unwrap().command, ServiceControl::Stop(name) if name == "svc"));
        assert!(
            matches!(rx.recv().unwrap().command, ServiceControl::Run { name } if name == "svc")
        );
        assert!(
            matches!(rx.recv().unwrap().command, ServiceControl::Restart { name } if name == "svc")
        );
        assert!(matches!(
            rx.recv().unwrap().command,
            ServiceControl::Start { name, recipe: None } if name == "svc"
        ));
        assert!(matches!(
            rx.recv().unwrap().command,
            ServiceControl::Restage { name, .. } if name == "svc"
        ));
    }

    #[test]
    fn a_plain_send_carries_no_ack() {
        // `ControlSender::send` keeps its fire-and-forget signature: the front-end's
        // `t`/`r`/reload paths never mint a completion handle.
        let (sender, rx) = control_channel();
        sender.send(ServiceControl::Stop("svc".into()));
        assert!(rx.recv().unwrap().ack.is_none());
    }

    #[test]
    fn a_send_after_the_receiver_drops_is_silently_ignored() {
        let (sender, rx) = control_channel();
        drop(rx);
        // No panic, no fault — the front-end never back-pressures the run.
        sender.send(ServiceControl::Stop("svc".into()));
    }

    #[test]
    fn a_detached_handle_swallows_every_send() {
        // The `RunContext` default (ADR-0052 §5): a step outside a supervised service
        // holds a handle it can always call, which reaches nothing.
        let handle = ControlHandle::noop();
        handle.send(ServiceControl::Restart { name: "svc".into() });
    }

    #[test]
    fn an_attached_handle_delivers_onto_the_supervisors_channel() {
        // The write-side seam end-to-end: what a step enqueues is exactly what the
        // supervisor's `dispatch_control` reads off the receiver.
        let (sender, rx) = control_channel();
        let handle = ControlHandle::new(sender);
        handle.send(ServiceControl::Restart { name: "svc".into() });
        assert!(
            matches!(rx.recv().unwrap().command, ServiceControl::Restart { name } if name == "svc")
        );
    }

    #[test]
    fn an_attached_handle_outliving_the_supervisor_is_inert_not_fatal() {
        // A handle on a context still alive after the run wound down: best-effort at
        // every layer, so the send is dropped rather than faulting the step.
        let (sender, rx) = control_channel();
        let handle = ControlHandle::new(sender);
        drop(rx);
        handle.send(ServiceControl::Stop("svc".into()));
        // Still attached — a detached handle would hand back `None` instead of a waiter.
        assert!(
            handle
                .send_awaiting(ServiceControl::Stop("svc".into()), &StopToken::new())
                .is_some(),
            "attachment is about the sender, not the receiver"
        );
    }

    // --- the ack seam (ADR-0052 §5a) ---

    /// Wait on `waiter` against a clock scripted with `ticks`, unbounded unless `timeout`.
    fn waited(
        waiter: AckWaiter,
        stop: &StopToken,
        ticks: impl IntoIterator<Item = Tick>,
        timeout: Option<Duration>,
    ) -> LifecycleOutcome {
        waiter.wait(&FakeClock::new(ticks), stop, timeout)
    }

    #[test]
    fn resolve_before_the_wait_returns_the_outcome() {
        // Cell-first: an outcome that lands before the wait even begins cannot be lost,
        // so the step never parks on a request the supervisor has already answered.
        let stop = StopToken::new();
        let (ack, waiter) = AckWaiter::pair(&stop);
        ack.resolve(LifecycleOutcome::Completed);
        assert_eq!(
            waited(waiter, &stop, [], None),
            LifecycleOutcome::Completed,
            "the clock is never consulted: the cell is read first"
        );
    }

    #[test]
    fn a_dropped_sender_releases_the_waiter_as_undelivered() {
        // What makes the seam total: a request that dies without a dispatch releases its
        // waiter rather than hanging it (the drain's drop arm, the table's teardown).
        let stop = StopToken::new();
        let (ack, waiter) = AckWaiter::pair(&stop);
        drop(ack);
        assert_eq!(
            waited(waiter, &stop, [], None),
            LifecycleOutcome::Undelivered
        );
    }

    #[test]
    fn a_parent_stop_cascades_into_the_wait_as_interrupted() {
        // The wake is a child of the step's own stop, so a daemon shutdown drains a wait
        // the supervisor does not know exists. Flipped from another thread, so the wait
        // is genuinely blocked on the clock (`Tick::UntilStop` polls the wake child) when
        // the cascade arrives.
        let stop = StopToken::new();
        let (_ack, waiter) = AckWaiter::pair(&stop);
        let flipper = stop.clone();
        let handle = std::thread::spawn(move || flipper.stop());
        assert_eq!(
            waited(waiter, &stop, [Tick::UntilStop], None),
            LifecycleOutcome::Interrupted
        );
        handle.join().unwrap();
    }

    #[test]
    fn a_bounded_wait_that_elapses_reports_timed_out() {
        // The one outcome that faults the step: the deadline passed with the cell empty
        // and no stop in sight.
        let stop = StopToken::new();
        let (_ack, waiter) = AckWaiter::pair(&stop);
        assert_eq!(
            waited(
                waiter,
                &stop,
                [Tick::Elapsed],
                Some(Duration::from_secs(30))
            ),
            LifecycleOutcome::TimedOut
        );
    }

    #[test]
    fn a_bounded_wait_resolved_before_the_deadline_ignores_the_elapse() {
        // The cell beats the `Elapsed`: the bounded arm reads the outcome first, so a
        // resolve racing the deadline is never reported as a timeout.
        let stop = StopToken::new();
        let (ack, waiter) = AckWaiter::pair(&stop);
        ack.resolve(LifecycleOutcome::NoOp);
        assert_eq!(
            waited(
                waiter,
                &stop,
                [Tick::Elapsed],
                Some(Duration::from_secs(30))
            ),
            LifecycleOutcome::NoOp
        );
    }

    /// A clock whose **first** `wait` elapses and whose second resolves the pending ack:
    /// the deterministic driver for the unbounded arm, where an `Elapsed` is only the
    /// `MAX_WAIT` cap firing ("look again"), never a deadline. Local rather than
    /// [`crate::testutil::FakeClock`] because the clock here *is* the test's actuator —
    /// it resolves an `AckSender` from inside `wait` — where the shared clock only
    /// replays a script.
    struct ResolveOnSecondWait {
        calls: Mutex<u32>,
        ack: Mutex<Option<AckSender>>,
    }

    impl Clock for ResolveOnSecondWait {
        fn now(&self) -> std::time::Instant {
            std::time::Instant::now()
        }

        fn wait(&self, _dur: Duration, _stop: &StopToken) -> WaitOutcome {
            let mut calls = self.calls.lock().unwrap();
            *calls += 1;
            if *calls == 1 {
                return WaitOutcome::Elapsed;
            }
            if let Some(ack) = self.ack.lock().unwrap().take() {
                ack.resolve(LifecycleOutcome::Completed);
            }
            WaitOutcome::Interrupted
        }
    }

    #[test]
    fn an_unbounded_wait_treats_an_elapse_as_another_iteration() {
        let stop = StopToken::new();
        let (ack, waiter) = AckWaiter::pair(&stop);
        let clock = ResolveOnSecondWait {
            calls: Mutex::new(0),
            ack: Mutex::new(Some(ack)),
        };
        assert_eq!(
            waiter.wait(&clock, &stop, None),
            LifecycleOutcome::Completed,
            "an unbounded wait must not read `Elapsed` as a timeout"
        );
        assert_eq!(
            *clock.calls.lock().unwrap(),
            2,
            "the elapse was consumed and the loop went round again"
        );
    }

    #[test]
    fn send_awaiting_on_a_detached_handle_returns_none() {
        // No supervisor to resolve the request, so a `wait true` step proceeds without
        // waiting — the same "inert, never fatal" contract a detached `send` keeps.
        let stop = StopToken::new();
        assert!(ControlHandle::noop()
            .send_awaiting(ServiceControl::Stop("svc".into()), &stop)
            .is_none());
    }

    #[test]
    fn a_send_after_the_receiver_drops_releases_the_ack() {
        // The closed-channel path: `send_request` discards the `Err`, dropping the
        // request it carries back — and with it the ack, which releases the waiter.
        let stop = StopToken::new();
        let (sender, rx) = control_channel();
        let handle = ControlHandle::new(sender);
        drop(rx);
        let waiter = handle
            .send_awaiting(ServiceControl::Stop("svc".into()), &stop)
            .unwrap();
        assert_eq!(
            waited(waiter, &stop, [], None),
            LifecycleOutcome::Undelivered
        );
    }
}
