//! The control seam: the write-side mirror of the read-only
//! [`Reporter`](crate::report::Reporter) (ADR-0026). A front-end, or a running step
//! through the [`ControlHandle`] on its context, sends per-service commands into the
//! supervisor. A command a step waits on carries a single-shot [`AckSender`] whose `Drop`
//! resolves [`LifecycleOutcome::Undelivered`], so a request that dies undispatched never
//! hangs its service thread.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use afkd_lang::{fold_name, instance_family, LifecycleAction};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::clock::{Clock, WaitOutcome};
use crate::schedule::MAX_WAIT;
use crate::supervisor::SupervisedService;
use crate::sync::{lock, StopToken};

/// A command into the supervisor naming one service, carrying the engine-native
/// [`SupervisedService`] recipe for the reload primitives. Not `Clone` or derived
/// `Debug`, because a recipe holds trait objects; the hand-written `Debug` elides it.
pub enum ServiceControl {
    /// Starts (re-arms) the named service, only if it is stopped. `recipe` replaces the
    /// retained spec before arming; `None` re-arms from it.
    Start {
        /// The service to (re-)arm.
        name: String,
        /// The replacement arm-recipe, or `None` to re-arm from the retained spec.
        recipe: Option<Box<SupervisedService>>,
    },
    /// Stops (drain, cleanup, park) the named service, only if it is running.
    Stop(String),
    /// Stops the named service and re-arms it on the `Stopped` edge, inside the supervisor so
    /// a `Stop` then `Start` cannot race the `Start` guard; a stopped service just starts.
    /// A no-op while a stop is in flight. An orphan's restart is a stop: see
    /// [`Orphan`](Self::Orphan).
    Restart {
        /// The service to stop-then-re-arm.
        name: String,
    },
    /// Forces one run of the named service's trigger (`[t]`), only if it is running.
    Run {
        /// The service whose trigger to run.
        name: String,
    },
    /// Settles a service stuck mid-stop as poisoned now: kills its in-flight run's child group
    /// and leaks its thread rather than wait on the join, since Rust cannot kill a thread. A
    /// no-op unless the service is `Stopping`/`Restarting`.
    Force(String),
    /// Engine-internal: the named service's `init` or trigger loop faulted or panicked on
    /// `thread`. Join that thread and park the entry, re-announcing the crash; a no-op unless
    /// still `Running` on it.
    Crashed {
        /// The service whose arm crashed.
        name: String,
        /// The fault that downed the service, re-announced on the settle.
        reason: String,
        /// The crashed arm's own thread, so a stale notice cannot park a fresh one.
        thread: std::thread::ThreadId,
    },
    /// Parks a reload-added service `Stopped` with its recipe. A parked entry of that name takes
    /// the recipe; a no-op on a live one.
    Insert(Box<SupervisedService>),
    /// Drops a stopped service's entry, the second half of a pool's retire. A no-op
    /// unless the entry is `Stopped`, so it can never race a live thread or strand an
    /// abandoned one still holding a board claim.
    Remove(String),
    /// Stages `recipe` beside a service's retained spec for the next re-arm to adopt, leaving
    /// the running instance and its live run gate untouched.
    Restage {
        /// The service to stage the recipe on.
        name: String,
        /// The staged replacement recipe a later re-arm adopts.
        recipe: Box<SupervisedService>,
    },
    /// Stages `recipe` as `Restage` does and restarts a running service onto it as soon as
    /// it has no run in flight: at once when it is idle or waiting at a lane's door, and
    /// otherwise when its run ends, its token untouched until then. A reload's verb for a
    /// changed running service; on a stopped one it only stages.
    Adopt {
        /// The service to restart onto the recipe.
        name: String,
        /// The recipe the restart arms.
        recipe: Box<SupervisedService>,
    },
    /// Marks the named service an orphan: a reload removed its definition while it ran. It
    /// keeps running, but is never re-armed: a `Restart` stops it as `Stop` does, a `Start`
    /// without a recipe is a no-op, and one caught mid-restart parks instead. A `Restage`, an
    /// `Insert` or a `Start` carrying a recipe gives it a definition again and lifts the mark.
    /// A no-op on an unknown name.
    Orphan(String),
}

impl std::fmt::Debug for ServiceControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The recipe is opaque, so only the variant and name print.
        match self {
            Self::Start { name, recipe } => f
                .debug_struct("Start")
                .field("name", name)
                .field("recipe", &recipe.as_ref().map(|_| "<recipe>"))
                .finish(),
            Self::Stop(name) => f.debug_tuple("Stop").field(name).finish(),
            Self::Restart { name } => f.debug_struct("Restart").field("name", name).finish(),
            Self::Run { name } => f.debug_struct("Run").field("name", name).finish(),
            Self::Force(name) => f.debug_tuple("Force").field(name).finish(),
            Self::Crashed {
                name,
                reason,
                thread,
            } => f
                .debug_struct("Crashed")
                .field("name", name)
                .field("reason", reason)
                .field("thread", thread)
                .finish(),
            Self::Insert(svc) => f.debug_tuple("Insert").field(&svc.name).finish(),
            Self::Remove(name) => f.debug_tuple("Remove").field(name).finish(),
            Self::Restage { name, .. } => f
                .debug_struct("Restage")
                .field("name", name)
                .field("recipe", &"<recipe>")
                .finish(),
            Self::Adopt { name, .. } => f
                .debug_struct("Adopt")
                .field("name", name)
                .field("recipe", &"<recipe>")
                .finish(),
            Self::Orphan(name) => f.debug_tuple("Orphan").field(name).finish(),
        }
    }
}

/// The plain-data variants of [`ServiceControl`] as serde reads and writes them: the ones that
/// hold no recipe and no thread. `Start` is the one without a recipe.
#[derive(Serialize, Deserialize)]
#[serde(rename = "ServiceControl")]
enum PlainControl {
    Start { name: String },
    Stop(String),
    Restart { name: String },
    Run { name: String },
    Force(String),
    Remove(String),
    Orphan(String),
}

/// Serialises the variants that are plain data. A recipe holds trait objects and a thread id
/// names a thread of this process, so `Start` with a recipe, `Insert`, `Restage`, `Adopt` and
/// `Crashed` are an error: they stay in their process.
impl Serialize for ServiceControl {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let plain = match self {
            Self::Start { name, recipe: None } => PlainControl::Start { name: name.clone() },
            Self::Stop(name) => PlainControl::Stop(name.clone()),
            Self::Restart { name } => PlainControl::Restart { name: name.clone() },
            Self::Run { name } => PlainControl::Run { name: name.clone() },
            Self::Force(name) => PlainControl::Force(name.clone()),
            Self::Remove(name) => PlainControl::Remove(name.clone()),
            Self::Orphan(name) => PlainControl::Orphan(name.clone()),
            Self::Start {
                recipe: Some(_), ..
            } => return Err(stays("Start with a recipe", "a recipe")),
            Self::Insert(_) => return Err(stays("Insert", "a recipe")),
            Self::Restage { .. } => return Err(stays("Restage", "a recipe")),
            Self::Adopt { .. } => return Err(stays("Adopt", "a recipe")),
            Self::Crashed { .. } => return Err(stays("Crashed", "a thread")),
        };
        plain.serialize(serializer)
    }
}

/// The error for a control that holds `holds`, which cannot leave its process.
fn stays<E: serde::ser::Error>(variant: &str, holds: &str) -> E {
    E::custom(format!(
        "ServiceControl::{variant} holds {holds} and stays in its process"
    ))
}

/// Reads the plain-data variants; a `Start` has no recipe.
impl<'de> Deserialize<'de> for ServiceControl {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match PlainControl::deserialize(deserializer)? {
            PlainControl::Start { name } => Self::Start { name, recipe: None },
            PlainControl::Stop(name) => Self::Stop(name),
            PlainControl::Restart { name } => Self::Restart { name },
            PlainControl::Run { name } => Self::Run { name },
            PlainControl::Force(name) => Self::Force(name),
            PlainControl::Remove(name) => Self::Remove(name),
            PlainControl::Orphan(name) => Self::Orphan(name),
        })
    }
}

/// Why a quitting daemon refuses a command, the wording every surface answering
/// [`LifecycleOutcome::Refused`] carries.
pub const QUIT_REFUSAL: &str = "the daemon is shutting down";

/// How one dispatched [`ServiceControl`] ended, as reported to a `wait true` step. Only
/// [`TimedOut`](Self::TimedOut) and [`Refused`](Self::Refused) fault the step: shutdown,
/// an undelivered control and another actor's supersede are not this step's error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LifecycleOutcome {
    /// The command reached its terminal state: parked, re-armed, or the run delivered.
    Completed,
    /// A dispatch guard made the command a no-op, or it names no runtime service.
    NoOp,
    /// Another command overtook this one before its terminal state.
    Superseded,
    /// The waiting step's own stop was flipped: the daemon is shutting down.
    Interrupted,
    /// The request never reached a dispatch.
    Undelivered,
    /// The step's `timeout` elapsed before the command reached its terminal state.
    TimedOut,
    /// The daemon is shutting down and this command would start work its quit has stopped,
    /// or is one a quit never serves. Answered, never dropped.
    Refused,
}

/// The completion cell an [`AckSender`]/[`AckWaiter`] pair share.
struct AckInner {
    /// The resolved outcome, written exactly once (by `resolve` or by `Drop`).
    outcome: Mutex<Option<LifecycleOutcome>>,
    /// A child of the waiting step's `StopToken`, so a daemon shutdown drains the wait.
    wake: StopToken,
}

/// The supervisor's half of one completion handle: single-shot, and total by `Drop`,
/// which resolves an unresolved sender [`LifecycleOutcome::Undelivered`].
pub struct AckSender {
    /// `None` once resolved, so `resolve` can consume `self` without `mem::forget`.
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
    /// Resolves the request as `outcome`. The store precedes the wake, so a woken waiter
    /// always finds the cell filled.
    pub fn resolve(mut self, outcome: LifecycleOutcome) {
        let Some(inner) = self.inner.take() else {
            return; // only `resolve` and `Drop` take `inner`
        };
        fill(&inner, outcome);
    }
}

impl Drop for AckSender {
    /// A request that died without a dispatch releases its waiter as `Undelivered`.
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take() {
            fill(&inner, LifecycleOutcome::Undelivered);
        }
    }
}

/// Stores `outcome`, then wakes the waiter, with the lock released first since the woken
/// waiter takes it. Called at most once per pair.
fn fill(inner: &Arc<AckInner>, outcome: LifecycleOutcome) {
    {
        let mut cell = lock(&inner.outcome);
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
    /// Mints a connected pair whose wake is a child of `stop`, so a daemon shutdown flips it
    /// without the supervisor knowing this wait exists.
    #[must_use]
    pub fn pair(stop: &StopToken) -> (AckSender, Self) {
        let inner = Arc::new(AckInner {
            outcome: Mutex::new(None),
            wake: stop.child(),
        });
        (
            AckSender {
                inner: Some(Arc::clone(&inner)),
            },
            Self { inner },
        )
    }

    /// Blocks until the request resolves, `stop` is flipped, or `timeout` elapses.
    ///
    /// The cell is read first on every pass, so an early resolve is never lost. Unbounded,
    /// the wait rides `MAX_WAIT` and an `Elapsed` only means "look again"; it terminates
    /// because everything that flips the wake also fills the cell or stops the token.
    pub fn wait(
        self,
        clock: &dyn Clock,
        stop: &StopToken,
        timeout: Option<Duration>,
    ) -> LifecycleOutcome {
        match timeout {
            Some(bound) => {
                let waited = clock.wait(bound, &self.inner.wake);
                if let Some(outcome) = self.settled(stop) {
                    return outcome;
                }
                match waited {
                    WaitOutcome::Elapsed => LifecycleOutcome::TimedOut,
                    // Woken with an empty cell and no stop: treat it as a drain.
                    WaitOutcome::Interrupted => LifecycleOutcome::Interrupted,
                }
            }
            None => loop {
                if let Some(outcome) = self.settled(stop) {
                    return outcome;
                }
                // Unbounded, an `Elapsed` is just the cap firing, not a deadline.
                clock.wait(MAX_WAIT, &self.inner.wake);
            },
        }
    }

    /// The resolved outcome, else `Interrupted` if the step's stop is flipped, else `None`.
    fn settled(&self, stop: &StopToken) -> Option<LifecycleOutcome> {
        let cell = *lock(&self.inner.outcome);
        cell.or_else(|| stop.is_stopped().then_some(LifecycleOutcome::Interrupted))
    }
}

/// Whether a request's name addresses one service or its whole instance family: `bosse`
/// means every live copy, `bosse.2` that copy alone. Carried on the envelope rather than
/// inferred, because the pool controller sends the same `Stop(name)` to retire one copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlScope {
    /// The name addresses exactly the service it spells. Every sender's default.
    One,
    /// The name addresses its instance family; minted by a run's lifecycle calls
    /// ([`ControlHandle::send_family`] and its awaiting twin) and by the cloud link's stop.
    Family,
}

/// Whether a family-scoped command naming `name` fans out over `members`, its live instance
/// family (`instance_family`): any member but `name` itself, folded. A family of one that is
/// the name itself is the single service it spells, dispatched by its exact name. A family is
/// anchored on its copy 0, so an `auto` pool whose only live copy is `bosse.0` still fans out.
pub(crate) fn fans_out(name: &str, members: &[String]) -> bool {
    match members {
        [] => false,
        [only] => fold_name(only) != fold_name(name),
        _ => true,
    }
}

/// The names of the services a supervisor's table holds, kept by the supervisor as its table
/// changes and read through every run's [`ControlHandle`], so a name a run computes is judged
/// before it is sent. Clones share one set.
#[derive(Clone, Debug, Default)]
pub struct Roster(Arc<Mutex<HashSet<String>>>);

impl Roster {
    /// Adds `name`, a service the table now holds.
    pub(crate) fn insert(&self, name: String) {
        lock(&self.0).insert(name);
    }

    /// Drops `name`, a service the table no longer holds.
    pub(crate) fn remove(&self, name: &str) {
        lock(&self.0).remove(name);
    }

    /// Whether a family-scoped command naming `name` reaches a service here: the entry spelt
    /// `name`, or a family it fans out over ([`fans_out`]), as the supervisor's dispatch
    /// reaches one.
    pub(crate) fn reaches(&self, name: &str) -> bool {
        let names = lock(&self.0);
        names.contains(name)
            || fans_out(
                name,
                &instance_family(name, names.iter().map(String::as_str)),
            )
    }
}

/// One command on the wire, with the optional single-shot handle the supervisor resolves
/// it through; `None` is fire-and-forget.
#[derive(Debug)]
pub struct ControlRequest {
    /// The command to dispatch.
    pub command: ServiceControl,
    /// Where to report the command's terminal state, or `None` to fire and forget.
    pub ack: Option<AckSender>,
    /// Whether `command`'s name addresses one service or its whole instance family.
    pub scope: ControlScope,
}

/// The sender half a front-end holds. A send after the supervisor wound down is dropped.
#[derive(Clone, Debug)]
pub struct ControlSender {
    tx: std::sync::mpsc::Sender<ControlRequest>,
}

impl ControlSender {
    /// Sends a fire-and-forget control command; a closed channel drops it.
    pub fn send(&self, control: ServiceControl) {
        self.send_request(ControlRequest {
            command: control,
            ack: None,
            scope: ControlScope::One,
        });
    }

    /// Sends a request that may carry a completion handle. A closed channel hands it back in
    /// the discarded `Err`, whose drop resolves any ack `Undelivered`.
    pub fn send_request(&self, request: ControlRequest) {
        let _ = self.tx.send(request);
    }
}

/// The write-side handle a running step reaches the supervisor through, carried on
/// [`RunContext`](crate::context::RunContext). Detached by default, so a path that never
/// meets a supervisor sends into the void; a handle outliving the supervisor is inert.
#[derive(Clone, Debug)]
pub struct ControlHandle {
    /// Where the handle's commands go.
    route: Route,
    /// The services the supervisor's table holds, which a name is judged against before it
    /// is sent.
    roster: Roster,
}

/// Where a [`ControlHandle`]'s commands go.
#[derive(Clone, Debug)]
enum Route {
    /// Nowhere: the detached Null Object.
    Detached,
    /// The supervisor's own control channel.
    Supervisor(ControlSender),
    /// A port to the process the supervisor runs in, which answers the lifecycle calls and the
    /// read of the drain.
    Port(Arc<dyn ControlPort>),
}

/// What a run in another process reaches its daemon's control through: the two answers of a
/// [`ControlHandle`] that are the daemon's to give.
pub(crate) trait ControlPort: Send + Sync + std::fmt::Debug {
    /// What [`ControlHandle::lifecycle`] gives, answered by the daemon.
    fn lifecycle(
        &self,
        action: LifecycleAction,
        name: &str,
        wait: bool,
        timeout: Duration,
        stop: &StopToken,
    ) -> Option<LifecycleOutcome>;

    /// What [`ControlHandle::is_stopping`] gives, read off the daemon.
    fn is_stopping(&self) -> bool;
}

/// The [`ServiceControl`] a lifecycle `action` on the service `name` sends.
pub(crate) fn control_of(action: LifecycleAction, name: String) -> ServiceControl {
    match action {
        LifecycleAction::Start => ServiceControl::Start { name, recipe: None },
        LifecycleAction::Stop => ServiceControl::Stop(name),
        LifecycleAction::Restart => ServiceControl::Restart { name },
        LifecycleAction::Trigger => ServiceControl::Run { name },
    }
}

impl ControlHandle {
    /// A detached handle: [`send`](Self::send) is inert.
    #[must_use]
    pub fn noop() -> Self {
        Self {
            route: Route::Detached,
            roster: Roster::default(),
        }
    }

    /// An attached handle writing onto the supervisor's own control channel, judging names
    /// against `roster`, the services that supervisor's table holds.
    #[must_use]
    pub fn new(sender: ControlSender, roster: Roster) -> Self {
        Self {
            route: Route::Supervisor(sender),
            roster,
        }
    }

    /// An attached handle whose lifecycle calls and read of the drain go through `port`. Its
    /// sends are inert and it judges no name: the far side's handle does.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "a jail's channel makes the port handle; in this part only tests do"
        )
    )]
    #[must_use]
    pub(crate) fn ported(port: Arc<dyn ControlPort>) -> Self {
        Self {
            route: Route::Port(port),
            roster: Roster::default(),
        }
    }

    /// Whether a supervisor is on the other end: a daemon's run, or a port to one. A script's
    /// handle is detached, so its daemon calls go to its daemon over the control endpoint
    /// instead.
    #[must_use]
    pub fn is_attached(&self) -> bool {
        !matches!(self.route, Route::Detached)
    }

    /// The supervisor's own sender, when the handle has one: a port's far side judges and
    /// sends for itself.
    fn supervisor(&self) -> Option<&ControlSender> {
        match &self.route {
            Route::Supervisor(sender) => Some(sender),
            Route::Detached | Route::Port(_) => None,
        }
    }

    /// Whether the supervisor this handle reaches has no service `name` addresses
    /// ([`Roster::reaches`]), so a lifecycle command naming it would change nothing. `false`
    /// when detached or ported: there is no supervisor here to judge it, and a send goes
    /// nowhere anyway.
    pub(crate) fn lacks_service(&self, name: &str) -> bool {
        self.supervisor().is_some() && !self.roster.reaches(name)
    }

    /// Enqueues `control` and returns; a no-op when detached or ported. Never re-entrant, but
    /// not deferred past this run either: the supervisor may dispatch it while the run is
    /// still running.
    pub fn send(&self, control: ServiceControl) {
        if let Some(sender) = self.supervisor() {
            sender.send(control);
        }
    }

    /// [`send`](Self::send) with the name read as a family, dispatched once per live copy.
    /// A run's only producer of [`ControlScope::Family`] beside its awaiting twin.
    pub(crate) fn send_family(&self, control: ServiceControl) {
        if let Some(sender) = self.supervisor() {
            sender.send_request(ControlRequest {
                command: control,
                ack: None,
                scope: ControlScope::Family,
            });
        }
    }

    /// [`send_family`](Self::send_family) carrying a completion handle, returning the
    /// [`AckWaiter`] that resolves once every copy has settled. `None` when detached or
    /// ported, so a `wait true` step proceeds without waiting. The wake is a child of `stop`.
    pub(crate) fn send_family_awaiting(
        &self,
        control: ServiceControl,
        stop: &StopToken,
    ) -> Option<AckWaiter> {
        let sender = self.supervisor()?;
        let (ack, waiter) = AckWaiter::pair(stop);
        sender.send_request(ControlRequest {
            command: control,
            ack: Some(ack),
            scope: ControlScope::Family,
        });
        Some(waiter)
    }

    /// Sends the lifecycle `action` to another service `name`, every live copy of it, and
    /// waits for the supervisor's answer when `wait` is true, bounded by `timeout` on `clock`:
    /// `None` when it was queued without waiting. A name the supervisor has no service by is
    /// sent nowhere and answers `NoOp`, waiting or not. A call on the running service's own
    /// family never comes here: `service_action` defers it until the code has ended. A ported
    /// handle asks its port, whose far side judges the name.
    pub fn lifecycle(
        &self,
        action: LifecycleAction,
        name: &str,
        wait: bool,
        timeout: Duration,
        clock: &dyn Clock,
        stop: &StopToken,
    ) -> Option<LifecycleOutcome> {
        if let Route::Port(port) = &self.route {
            return port.lifecycle(action, name, wait, timeout, stop);
        }
        // A name the daemon has no service by is a no-op: nothing reaches the supervisor, so
        // it reports no state for a service it does not run.
        if self.lacks_service(name) {
            return Some(LifecycleOutcome::NoOp);
        }
        let command = control_of(action, name.to_owned());
        if !wait {
            self.send_family(command);
            return None;
        }
        // A detached handle makes a waiting action `Undelivered`, and the action proceeds.
        let outcome = match self.send_family_awaiting(command, stop) {
            Some(waiter) => waiter.wait(clock, stop, Some(timeout)),
            None => LifecycleOutcome::Undelivered,
        };
        Some(outcome)
    }

    /// Whether the run is being drained (`afkd.is_stopping`): `stop`'s own reading, or the
    /// daemon's through a port.
    #[must_use]
    pub fn is_stopping(&self, stop: &StopToken) -> bool {
        match &self.route {
            Route::Port(port) => port.is_stopping(),
            Route::Detached | Route::Supervisor(_) => stop.is_stopped(),
        }
    }
}

/// Builds a connected control pair: the [`ControlSender`] a producer holds and the
/// receiver the supervisor owns.
#[must_use]
pub fn control_channel() -> (ControlSender, std::sync::mpsc::Receiver<ControlRequest>) {
    let (tx, rx) = std::sync::mpsc::channel();
    (ControlSender { tx }, rx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{FakeClock, Tick};

    /// Every way a lifecycle command can end comes back equal from its JSON.
    #[test]
    fn a_lifecycle_outcome_round_trips_through_serde_json() {
        let outcomes = [
            LifecycleOutcome::Completed,
            LifecycleOutcome::NoOp,
            LifecycleOutcome::Superseded,
            LifecycleOutcome::Interrupted,
            LifecycleOutcome::Undelivered,
            LifecycleOutcome::TimedOut,
            LifecycleOutcome::Refused,
        ];
        for outcome in outcomes {
            let text = serde_json::to_string(&outcome).unwrap();
            assert_eq!(
                serde_json::from_str::<LifecycleOutcome>(&text).unwrap(),
                outcome
            );
        }
    }

    #[test]
    fn a_plain_control_round_trips_and_one_that_holds_a_thread_does_not_serialise() {
        let plain = [
            ServiceControl::Start {
                name: "a".into(),
                recipe: None,
            },
            ServiceControl::Stop("b".into()),
            ServiceControl::Restart { name: "c".into() },
            ServiceControl::Run { name: "d".into() },
            ServiceControl::Force("e".into()),
            ServiceControl::Remove("f".into()),
            ServiceControl::Orphan("g".into()),
        ];
        for control in plain {
            let text = serde_json::to_string(&control).unwrap();
            let read: ServiceControl = serde_json::from_str(&text).unwrap();
            assert_eq!(format!("{read:?}"), format!("{control:?}"));
        }
        let crashed = ServiceControl::Crashed {
            name: "h".into(),
            reason: "boom".into(),
            thread: std::thread::current().id(),
        };
        let error = serde_json::to_string(&crashed).unwrap_err().to_string();
        assert!(error.contains("Crashed"), "{error}");
        assert!(error.contains("a thread"), "{error}");
        assert!(error.contains("stays in its process"), "{error}");
    }

    // --- the ack seam (ADR-0052 §5a) ---

    /// Waits on `waiter` against a clock scripted with `ticks`, unbounded unless `timeout`.
    fn waited(
        waiter: AckWaiter,
        stop: &StopToken,
        ticks: impl IntoIterator<Item = Tick>,
        timeout: Option<Duration>,
    ) -> LifecycleOutcome {
        waiter.wait(&FakeClock::new(ticks), stop, timeout)
    }

    /// What a step's ack wait resolves to, one row per way the request ends, waited on a
    /// clock scripted with the row's ticks. Cell-first: an outcome that lands before the
    /// wait begins cannot be lost, and one racing a bounded deadline is never reported as
    /// a timeout. A dropped sender releases the waiter rather than hanging it (the drain's
    /// drop arm, the table's teardown). A bounded wait whose deadline passes with the
    /// cell empty times out, the one outcome that faults the step.
    #[test]
    fn an_ack_wait_resolves_to() {
        enum Before {
            Resolved(LifecycleOutcome),
            Dropped,
            Pending,
        }
        let bounded = Some(Duration::from_secs(30));
        let rows = [
            (
                "resolved first",
                Before::Resolved(LifecycleOutcome::Completed),
                vec![],
                None,
                LifecycleOutcome::Completed,
            ),
            (
                "sender dropped",
                Before::Dropped,
                vec![],
                None,
                LifecycleOutcome::Undelivered,
            ),
            (
                "deadline passed",
                Before::Pending,
                vec![Tick::Elapsed],
                bounded,
                LifecycleOutcome::TimedOut,
            ),
            (
                "resolved before the deadline",
                Before::Resolved(LifecycleOutcome::NoOp),
                vec![Tick::Elapsed],
                bounded,
                LifecycleOutcome::NoOp,
            ),
        ];
        for (label, before, ticks, timeout, expected) in rows {
            let stop = StopToken::new();
            let (ack, waiter) = AckWaiter::pair(&stop);
            let _pending = match before {
                Before::Resolved(outcome) => {
                    ack.resolve(outcome);
                    None
                }
                Before::Dropped => {
                    drop(ack);
                    None
                }
                Before::Pending => Some(ack),
            };
            assert_eq!(waited(waiter, &stop, ticks, timeout), expected, "{label}");
        }

        // Unbounded, an `Elapsed` is only the `MAX_WAIT` cap firing ("look again"), never
        // a deadline: the loop goes round and reads the outcome the second wait lands.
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
        assert_eq!(*clock.calls.lock().unwrap(), 2);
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
    fn send_family_awaiting_on_a_detached_handle_returns_none() {
        // No supervisor to resolve the request, so a `wait true` step proceeds without
        // waiting — the same "inert, never fatal" contract a detached `send` keeps.
        let stop = StopToken::new();
        assert!(ControlHandle::noop()
            .send_family_awaiting(ServiceControl::Stop("svc".into()), &stop)
            .is_none());
    }

    #[test]
    fn only_a_handle_onto_a_supervisor_is_attached() {
        // A script's run has no supervisor, and its daemon calls read this to leave the
        // process; a handle that outlives its supervisor still says it was given one.
        assert!(!ControlHandle::noop().is_attached());
        let (sender, rx) = control_channel();
        let handle = ControlHandle::new(sender, Roster::default());
        assert!(handle.is_attached());
        drop(rx);
        assert!(handle.is_attached());
    }

    /// A port that records each call it is asked and answers as it was told to.
    #[derive(Debug)]
    struct RecordingPort {
        calls: Mutex<Vec<String>>,
        outcome: Option<LifecycleOutcome>,
        stopping: bool,
    }

    impl ControlPort for RecordingPort {
        fn lifecycle(
            &self,
            action: LifecycleAction,
            name: &str,
            wait: bool,
            timeout: Duration,
            stop: &StopToken,
        ) -> Option<LifecycleOutcome> {
            let call = format!(
                "lifecycle {action:?} {name} wait={wait} timeout={timeout:?} stopped={}",
                stop.is_stopped()
            );
            lock(&self.calls).push(call);
            self.outcome
        }

        fn is_stopping(&self) -> bool {
            lock(&self.calls).push("is_stopping".to_owned());
            self.stopping
        }
    }

    #[test]
    fn a_ported_handle_is_attached_forwards_both_calls_and_sends_nothing() {
        let port = Arc::new(RecordingPort {
            calls: Mutex::new(Vec::new()),
            outcome: Some(LifecycleOutcome::Superseded),
            stopping: true,
        });
        let handle = ControlHandle::ported(Arc::clone(&port) as Arc<dyn ControlPort>);
        assert!(handle.is_attached());
        // The port's far side judges the name: nothing here lacks a service.
        assert!(!handle.lacks_service("ops/ビルダー"));

        let stop = StopToken::new();
        let clock = FakeClock::new([]);
        let timeout = Duration::from_secs(90);
        let got = handle.lifecycle(
            LifecycleAction::Restart,
            "ops/ビルダー",
            true,
            timeout,
            &clock,
            &stop,
        );
        assert_eq!(got, Some(LifecycleOutcome::Superseded));
        // The stop is the run's own, read by the port as it is handed in; the port's answer
        // for the drain stands over it.
        assert!(!stop.is_stopped());
        assert!(handle.is_stopping(&stop));
        assert_eq!(
            *lock(&port.calls),
            [
                "lifecycle Restart ops/ビルダー wait=true timeout=90s stopped=false",
                "is_stopping"
            ]
        );

        // Nothing is sent, and an awaiting send has nothing to wait on.
        handle.send(ServiceControl::Stop("ops/ビルダー".into()));
        handle.send_family(ServiceControl::Stop("ops/ビルダー".into()));
        assert!(handle
            .send_family_awaiting(ServiceControl::Stop("ops/ビルダー".into()), &stop)
            .is_none());
        assert_eq!(lock(&port.calls).len(), 2, "a send reached the port");
        assert!(
            clock.waits().is_empty(),
            "the ported call waited on a clock"
        );
    }

    /// A handle that is not ported reads the drain off the stop it is handed.
    #[test]
    fn an_unported_handle_reads_the_drain_off_its_stop() {
        let stop = StopToken::new();
        let (sender, _rx) = control_channel();
        for handle in [
            ControlHandle::noop(),
            ControlHandle::new(sender, Roster::default()),
        ] {
            assert!(!handle.is_stopping(&stop));
        }
        stop.stop();
        let (sender, _rx) = control_channel();
        for handle in [
            ControlHandle::noop(),
            ControlHandle::new(sender, Roster::default()),
        ] {
            assert!(handle.is_stopping(&stop));
        }
    }

    #[test]
    fn a_roster_reaches_what_the_family_dispatch_reaches() {
        // The run's judgement and the supervisor's family dispatch read one rule: the entry
        // spelt as the name, or a family anchored on its copy 0 that the name fans out over.
        // A fold of a lone service is neither, so the supervisor would not reach it either.
        let roster = Roster::default();
        for name in ["web", "pool.0", "pool.1", "lone.1", "ops/builder"] {
            roster.insert(name.into());
        }
        let rows = [
            ("web", true),
            ("WEB", false),
            ("pool", true),
            ("POOL", true),
            ("pool.1", true),
            ("lone", false),
            ("lone.1", true),
            ("ops/builder", true),
            ("develop/ops/builder", false),
            ("nosuch", false),
        ];
        for (name, reached) in rows {
            assert_eq!(roster.reaches(name), reached, "{name}");
        }

        let (sender, _rx) = control_channel();
        let handle = ControlHandle::new(sender, roster.clone());
        assert!(!handle.lacks_service("web"), "a clone shares the set");
        roster.remove("web");
        assert!(handle.lacks_service("web"), "a removed service is lacked");
        assert!(
            !ControlHandle::noop().lacks_service("nosuch"),
            "a detached handle has no supervisor to judge a name"
        );
    }

    #[test]
    fn a_send_after_the_receiver_drops_releases_the_ack() {
        // The closed-channel path: `send_request` discards the `Err`, dropping the
        // request it carries back — and with it the ack, which releases the waiter.
        let stop = StopToken::new();
        let (sender, rx) = control_channel();
        let handle = ControlHandle::new(sender, Roster::default());
        drop(rx);
        let waiter = handle
            .send_family_awaiting(ServiceControl::Stop("svc".into()), &stop)
            .unwrap();
        assert_eq!(
            waited(waiter, &stop, [], None),
            LifecycleOutcome::Undelivered
        );
    }
}
