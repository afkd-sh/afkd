//! The view-model adapter over the engine's [`Reporter`] vocabulary: [`ServiceEvent`] is a
//! one-to-one transcription of a `Reporter` call, decoded off the wire by `afkd top` and
//! folded on the main thread.

use std::time::Duration;

// Only the docs link the trait: each transcribed variant names its `Reporter` method.
#[cfg(doc)]
use afkd_engine::report::Reporter;

/// One observed event folded into the dashboard model. Most variants transcribe one
/// [`Reporter`] call; the optimistic and reconcile groups are synthesized app-side and go
/// through the same [`DashboardModel::apply`](crate::model::DashboardModel::apply), so every
/// model transition stays in one reducer. Not `Eq`: `AgentFinished` carries an `f64` cost.
#[derive(Debug, Clone, PartialEq)]
pub enum ServiceEvent {
    /// [`Reporter::service_armed`].
    Armed {
        /// The service that armed.
        service: String,
    },
    /// [`Reporter::service_paused`].
    Paused {
        /// The service whose pause state changed.
        service: String,
        /// The new pause state.
        paused: bool,
    },
    /// [`Reporter::queue_waiting`].
    Queued {
        /// The service whose run is parked at a lane's door.
        service: String,
        /// The resolved lane it is waiting on.
        queue: String,
    },
    /// [`Reporter::check_started`]: the beat holds its lane and is about to ask its vendor
    /// for work. Also closes any [`Queued`](ServiceEvent::Queued) wait before it.
    Checking {
        /// The service whose beat is looking at its board.
        service: String,
    },
    /// [`Reporter::check_finished`]. It may land after the run the check started already
    /// finished, so the fold only moves a card still reading
    /// [`Checking`](crate::model::Badge::Checking).
    CheckDone {
        /// The service whose check is over.
        service: String,
    },
    /// [`Reporter::run_started`].
    RunStarted {
        /// The service whose run began.
        service: String,
    },
    /// [`Reporter::step_entered`].
    StepEntered {
        /// The service the breadcrumb belongs to.
        service: String,
        /// The render-agnostic breadcrumb label.
        breadcrumb: String,
    },
    /// [`Reporter::run_queue_waiting`]: the running run has a `with queue(…)` block waiting
    /// for a place on a lane, until a [`RunQueueEntered`](ServiceEvent::RunQueueEntered).
    RunQueueWaiting {
        /// The service whose run is waiting mid-run.
        service: String,
        /// The resolved lane the block is waiting on.
        queue: String,
    },
    /// [`Reporter::run_queue_entered`]: the block's wait ended, its place taken or the wait
    /// cut by a stop; the run goes on.
    RunQueueEntered {
        /// The service whose run waits no longer.
        service: String,
    },
    /// [`Reporter::run_ok`].
    RunOk {
        /// The service whose run finished cleanly.
        service: String,
        /// The engine-measured run duration, folded rather than subtracting arrival instants.
        elapsed: Duration,
    },
    /// [`Reporter::run_failed`].
    RunFailed {
        /// The service whose run faulted.
        service: String,
        /// The fault's message.
        reason: String,
        /// The engine-measured run duration.
        elapsed: Duration,
    },
    /// [`Reporter::agent_finished`]: one `run_agent` step finished, with its usage.
    AgentFinished {
        /// The service the agent run belongs to.
        service: String,
        /// The agent turn count, when the envelope reported it.
        turns: Option<u32>,
        /// The total tokens consumed (input + output + cache), when reported.
        tokens: Option<u64>,
        /// The run cost in USD, when the envelope reported it.
        cost: Option<f64>,
    },
    /// [`Reporter::service_error`]: afkd's own diagnostic, shown without counting it as a
    /// failed run.
    Errored {
        /// The service whose trigger/service diagnostic fired.
        service: String,
        /// The diagnostic's message.
        reason: String,
    },
    /// [`Reporter::service_crashed`] and [`Reporter::service_abandoned`]: an `init` fault (a
    /// re-armable crash) or a force-abandon mid-stop (poisoned, never re-armable).
    Crashed {
        /// The service that crashed.
        service: String,
        /// The crash / poison message.
        reason: String,
        /// Whether this is a poisoned force-abandon rather than a re-armable crash.
        poisoned: bool,
    },
    /// [`Reporter::service_stopping`]: a graceful drain is stopping this service. Unlike the
    /// optimistic `Stopping`, this one is engine-transcribed.
    Draining {
        /// The service being drained to stopping.
        service: String,
    },
    /// [`Reporter::quit_requested`]: an `afkd_quit` step raised daemon-wide quit intent,
    /// which drains exactly as a `q` does.
    QuitRequested {
        /// The service whose body ran `afkd_quit`; the intent is process-wide.
        service: String,
    },
    // The optimistic group: when the dashboard sends a verb it folds one of these at once,
    // and the engine's later `Armed` / `Paused(true)` settles the badge.
    /// A start is in flight: `starting` until `Armed` confirms `idle`.
    Starting {
        /// The service being started.
        service: String,
    },
    /// A stop is in flight: `stopping` until `Paused(true)` confirms `stopped`.
    Stopping {
        /// The service being stopped.
        service: String,
    },
    /// The daemon resolved the command behind an optimistic edge as a no-op, so no settle
    /// event is coming: restore the card to the state the edge overwrote. Inert on a card
    /// a real event already moved.
    ControlNoOp {
        /// The service whose command no-op'd.
        service: String,
    },
    /// A quitting daemon refused the command behind an optimistic edge: that service's quit
    /// stage has begun. The edge is taken back, as for a no-op, and the reason flashed.
    ControlRefused {
        /// The service whose command was refused.
        service: String,
        /// The daemon's reason, to flash: `The daemon is shutting down`.
        message: String,
    },
    // The reconcile group, synthesized by the cold-reload wiring.
    /// A new service from a reload: a Stopped card with its whole [`ServiceSpec`], so it
    /// renders under its true header with full detail.
    Added {
        /// The new service's name.
        service: String,
        /// The new service's config-derived card metadata.
        spec: ServiceSpec,
    },
    /// A surviving service whose metadata drifted across a reload: overwrite its
    /// [`ServiceSpec`] in place, leaving its live state untouched.
    Changed {
        /// The changed service's name; a no-op when no card carries it.
        service: String,
        /// The fresh config-derived card metadata.
        spec: ServiceSpec,
    },
    /// A removed but still running service: flag the card orphan.
    Orphaned {
        /// The orphaned service's name.
        service: String,
    },
    /// A returning id re-bound to its running orphan: clear the orphan flag.
    Adopted {
        /// The re-bound service's name.
        service: String,
    },
    /// A changed but still running service: flag it stale (🕸️). A cold reload never bounces
    /// a running instance; the flag clears on the next [`Armed`](ServiceEvent::Armed).
    Staled {
        /// The stale service's name.
        service: String,
    },
    /// A removed and not running service: drop its card, since dead controls would lie.
    Dropped {
        /// The dropped service's name.
        service: String,
    },
    /// A queue lane's capacity changed on the daemon. Lane-named, not service-named: the
    /// fold re-stamps every card on the lane.
    QueueCapacity {
        /// The lane, by the resolved canonical name the cards carry.
        queue: String,
        /// How many runs it now admits at once.
        capacity: u32,
    },
}

/// A service's config-derived card metadata, as a reload's reconcile carries it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ServiceSpec {
    /// The trigger·cadence label for the list cell.
    pub trigger_label: String,
    /// The expanded trigger string for the info view.
    pub trigger_detail: String,
    /// The structured trigger config as ordered `(key, value)` rows; empty for a kind the
    /// info view shows as the flat line.
    pub trigger_fields: Vec<(String, String)>,
    /// Whether the service applies an `in_sandbox` scope.
    pub confined: bool,
    /// The dashboard group. The real group, not `""`, keeps a reload-added service under
    /// its true header.
    pub group: String,
    /// The service icon; empty for the 🔹 default.
    pub icon: String,
    /// The service's own sentence, the info view's `About` band; empty draws none.
    pub description: String,
    /// The resolved `queue NAME` lane; empty renders no `Queue` row.
    pub queue: String,
    /// The level the service waits at on that lane (`low`/`normal`/`high`).
    pub queue_priority: String,
    /// The lane's live capacity; `None` when the daemon sent none, and the row shows the
    /// bare lane.
    pub queue_capacity: Option<u32>,
    /// Whether the service's trigger is a poller. Carried, but not rendered.
    pub is_poller: bool,
}

impl ServiceEvent {
    /// The service this event names, or `None` for the lane-named
    /// [`QueueCapacity`](Self::QueueCapacity).
    pub fn service(&self) -> Option<&str> {
        match self {
            ServiceEvent::Armed { service }
            | ServiceEvent::Paused { service, .. }
            | ServiceEvent::Queued { service, .. }
            | ServiceEvent::Checking { service }
            | ServiceEvent::CheckDone { service }
            | ServiceEvent::RunStarted { service }
            | ServiceEvent::StepEntered { service, .. }
            | ServiceEvent::RunQueueWaiting { service, .. }
            | ServiceEvent::RunQueueEntered { service }
            | ServiceEvent::RunOk { service, .. }
            | ServiceEvent::RunFailed { service, .. }
            | ServiceEvent::AgentFinished { service, .. }
            | ServiceEvent::Errored { service, .. }
            | ServiceEvent::Crashed { service, .. }
            | ServiceEvent::Draining { service }
            | ServiceEvent::QuitRequested { service }
            | ServiceEvent::Starting { service }
            | ServiceEvent::Stopping { service }
            | ServiceEvent::ControlNoOp { service }
            | ServiceEvent::ControlRefused { service, .. }
            | ServiceEvent::Added { service, .. }
            | ServiceEvent::Changed { service, .. }
            | ServiceEvent::Orphaned { service }
            | ServiceEvent::Adopted { service }
            | ServiceEvent::Staled { service }
            | ServiceEvent::Dropped { service } => Some(service),
            ServiceEvent::QueueCapacity { .. } => None,
        }
    }
}
