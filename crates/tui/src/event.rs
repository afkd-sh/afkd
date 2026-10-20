//! The view-model adapter over the engine's [`Reporter`] vocabulary (ADR-0024).
//!
//! The engine defines the observer seam; this module consumes it, defining **no**
//! parallel vocabulary of its own beyond the [`ServiceEvent`] value the channel
//! carries (a one-to-one transcription of a [`Reporter`] call). The
//! [`ChannelReporter`] is the `Arc<dyn Reporter>` the app attaches to the
//! supervisor: each engine call becomes one `ServiceEvent` pushed onto an
//! `mpsc::Sender`, drained by the shell's tick loop on the main thread. Service
//! threads only ever *send*; the render loop only ever *reads* — no shared mutable
//! model crosses threads.

use std::sync::mpsc::Sender;
use std::time::Duration;

use afkd_engine::report::Reporter;

/// One observed event folded into the dashboard model.
///
/// **Two groups, one fold.** Most variants are a direct one-to-one transcription of a
/// [`Reporter`] method call: [`ChannelReporter`] turns each engine call into one of
/// these and sends it down the channel (the engine seam is clock-free, so the shell
/// stamps an arrival [`std::time::Instant`] when it folds the event).
///
/// The **reconcile group** ([`Added`](ServiceEvent::Added),
/// [`Orphaned`](ServiceEvent::Orphaned), [`Adopted`](ServiceEvent::Adopted),
/// [`Staled`](ServiceEvent::Staled)) is different
/// (ADR-0028): these are **app-synthesized** by the cold-reload wiring and applied
/// **app-side** via [`DashboardModel::apply`](crate::model::DashboardModel::apply) — the
/// *same* single fold reducer the Reporter transcriptions take, so every model transition
/// stays in one auditable place. They are **never** produced by [`ChannelReporter`] and
/// **never** cross the engine channel; the engine `Reporter` trait is untouched. Routing
/// them through `apply` (rather than a second pure-model method) keeps the model's
/// one-pathway boundary intact.
///
/// `Eq` is **not** derived: [`ServiceEvent::AgentFinished`] carries a
/// `cost: Option<f64>` (the run cost from the provider envelope), and `f64` is not
/// `Eq`. Only `PartialEq` is used (the tests' `assert_eq!`); no `Eq`/`Hash` use of
/// `ServiceEvent` exists.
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
    /// [`Reporter::check_started`] — the beat holds its lane (or needed none) and is about
    /// to ask its vendor for work. Also the close of any [`Queued`](ServiceEvent::Queued)
    /// wait that preceded it.
    Checking {
        /// The service whose beat is looking at its board.
        service: String,
    },
    /// [`Reporter::check_finished`] — the beat is done touching its vendor. It may land
    /// after the run the check started already finished, so the fold is a compare-and-set
    /// on the card still reading [`Checking`](crate::model::Badge::Checking).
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
    /// [`Reporter::run_ok`].
    RunOk {
        /// The service whose run finished cleanly.
        service: String,
        /// The engine-measured run duration (authoritative; the model folds it
        /// rather than subtracting arrival instants).
        elapsed: Duration,
    },
    /// [`Reporter::run_failed`].
    RunFailed {
        /// The service whose run faulted.
        service: String,
        /// The fault's message.
        reason: String,
        /// The engine-measured run duration (authoritative; the model folds it
        /// rather than subtracting arrival instants).
        elapsed: Duration,
    },
    /// [`Reporter::agent_finished`]: one `run_agent` step finished, carrying the
    /// provider-confirmed per-run usage the model folds into the service's running
    /// token/turn/cost totals (and, summed across services, the header total).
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
    /// [`Reporter::service_error`]: afkd's own trigger/service diagnostic — surfaced as a
    /// visible error indicator without counting it as a failed run.
    Errored {
        /// The service whose trigger/service diagnostic fired.
        service: String,
        /// The diagnostic's message.
        reason: String,
    },
    /// [`Reporter::service_crashed`] **and** [`Reporter::service_abandoned`]: the service
    /// is no longer running — either its `init` faulted (a plain, re-armable crash) or it
    /// was force-abandoned mid-stop (a **poisoned**, non-re-armable terminal). Both fold to
    /// the terminal `crashed` badge; `poisoned` carries the abandon so the model suppresses
    /// `[s]` and the re-arm dispatch refuses it (Decision 1/2).
    Crashed {
        /// The service that crashed.
        service: String,
        /// The crash / poison message.
        reason: String,
        /// Whether this is a poisoned force-abandon (non-re-armable) rather than an
        /// init-fault crash (re-armable).
        poisoned: bool,
    },
    /// [`Reporter::service_stopping`]: a graceful drain is transitioning this running
    /// service to stopping. Distinct from the optimistic `Stopping` below: this one is
    /// engine-transcribed (the drain flipped the token), not an app-side guess, and it
    /// folds to the same `Badge::Stopping` / `Paused(true) → Stopped` settle path.
    Draining {
        /// The service being drained to stopping.
        service: String,
    },
    /// [`Reporter::quit_requested`]: the `afkd_quit` step raised
    /// daemon-wide quit intent (ADR-0049 §4). Folds the dashboard into
    /// `Quitting`; the app also raises the drain interrupt on the same path
    /// `q` uses, so the drain then plays out exactly as a quit. The process
    /// manager relaunches the daemon into the new binary.
    QuitRequested {
        /// The service whose body ran `afkd_quit` (carried for the
        /// bound-name idiom; the intent is process-wide).
        service: String,
    },
    // --- optimistic transitional group (ADR-0026): app-synthesized, never
    // Reporter-transcribed, never channel-carried. The dashboard owns the control
    // channel, so when it sends a `Start`/`Stop` it folds one of these to reflect the
    // in-flight transition *immediately*; the engine's later `Armed` / `Paused(true)`
    // confirmation settles the terminal `idle` / `stopped`. Folded app-side via
    // `DashboardModel::apply` so every transition stays in the one reducer. ---
    /// A start is in flight (the dashboard sent a `Start`): show the `starting`
    /// transitional badge until `Armed` confirms `idle` (or `Crashed` overrides it).
    Starting {
        /// The service being started.
        service: String,
    },
    /// A stop is in flight (the dashboard sent a `Stop`): show the `stopping`
    /// transitional badge until `Paused(true)` confirms `stopped`.
    Stopping {
        /// The service being stopped.
        service: String,
    },
    /// The daemon resolved the command that minted one of the two edges above a **no-op**
    /// — it did nothing, and will therefore never send the `Armed` / `Paused(true)` that
    /// would settle the badge. The bet's losing branch: restore the card to the state the
    /// optimistic `enter` overwrote, rather than leave it mid-transition forever. Driven
    /// by the daemon's own outcome (a `control_no_op` frame), never by a client-side
    /// timeout; inert on a card whose badge a real event already moved.
    ControlNoOp {
        /// The service whose command no-op'd.
        service: String,
    },
    /// A **quitting** daemon refused the command that minted one of the two edges above
    /// (ADR-0026's 2026-10-07 amendment): that service's quit stage has begun, so it will
    /// not start again before the restart. Like [`ControlNoOp`](Self::ControlNoOp) no
    /// settle event is coming, so the card's optimistic edge is taken back — and the
    /// daemon's reason is flashed, since the refusal is a decision, not a no-op. Driven by
    /// a `control_refused` frame.
    ControlRefused {
        /// The service whose command was refused.
        service: String,
        /// The daemon's reason, to flash: `The daemon is shutting down`.
        message: String,
    },
    // --- reconcile group (ADR-0028): app-synthesized, never Reporter-transcribed,
    // never channel-carried; folded app-side via `DashboardModel::apply`. ---
    /// A new service from a reload (the reconcile "added" case): append a card seeded
    /// as Stopped (not auto-started), with its trigger label + sandbox indicator.
    Added {
        /// The new service's name.
        service: String,
        /// The trigger·cadence label to seed the card with (the compact list cell).
        trigger_label: String,
        /// The expanded info-view trigger string (ADR-0034), parallel to
        /// `trigger_label` — so a reconcile-added service gets full detail too.
        trigger_detail: String,
        /// The **structured** trigger config as ordered `(key, value)` sub-fields (the
        /// info view lays each on its own row), parallel to `trigger_detail`. Empty for a
        /// kind outside the expansion set → the info view falls back to the flat line.
        trigger_fields: Vec<(String, String)>,
        /// Whether the new service applies an `in_sandbox` scope (the indicator).
        confined: bool,
        /// The dashboard group (ADR-0066) — buckets the new card on first render. Carrying
        /// the real group (not `""`) is what keeps a reload-added service under its true
        /// header instead of hoisting it to the top level (the un-namespaced opt-out, ADR-0066
        /// amendment).
        group: String,
        /// The service icon — paints the service cell (parity with `Changed`; without it the
        /// added card would fall back to the 🔹 default).
        icon: String,
        /// The service's own sentence — the info view's `About` band. Empty for a service
        /// naming no description, which draws no band at all (parity with `Changed`).
        description: String,
        /// The `queue NAME` lane, resolved — the info view's `Queue` row. Empty for a service
        /// naming no lane, which renders no row at all.
        queue: String,
        /// The level the service waits at on that lane, spelled with the config word
        /// (`low`/`normal`/`high`) — the parenthetical the `Queue` row suffixes the lane
        /// with. Empty ⇒ the row shows the bare lane.
        queue_priority: String,
        /// How many runs that lane admits at once — the daemon's **live** width, which the
        /// `Queue` row suffixes with ` · parallelism N`. `None` ⇒ the daemon sent none (wire
        /// skew, or a lane with no live slot), and the row shows the bare lane.
        queue_parallelism: Option<u32>,
        /// Whether the new service's trigger is a poller (ADR-0070 §4b) — carried onto the
        /// card (parity with `group`/`icon`) but **render-unused**: the `~` sigil it once drew
        /// on the `Next` cell was dropped, so a poller renders the bare countdown.
        is_poller: bool,
    },
    /// A surviving service whose wire metadata drifted across a reload (the reconcile
    /// "changed" case): overwrite the existing card's trigger label/detail, sandbox
    /// flag, and group **in place**, leaving its badge/ring/timing untouched — so a
    /// regroup or cadence change updates the row without disturbing its live state.
    Changed {
        /// The changed service's name; a no-op when no card carries it.
        service: String,
        /// The fresh trigger·cadence label (the compact list cell).
        trigger_label: String,
        /// The fresh expanded info-view trigger string (ADR-0034).
        trigger_detail: String,
        /// The fresh **structured** trigger config as ordered `(key, value)` sub-fields,
        /// parallel to `trigger_detail` — a reconfigure re-lays the info view's sub-rows.
        trigger_fields: Vec<(String, String)>,
        /// Whether the service now applies an `in_sandbox` scope (the indicator).
        confined: bool,
        /// The fresh dashboard group (ADR-0066) — moves the card to its new bucket.
        group: String,
        /// The fresh service icon — repaints the service cell in place (a recolour is a
        /// `Changed`, not an orphan+re-add, since the icon is cosmetic, not identity).
        icon: String,
        /// The fresh sentence — re-stamps the info view's `About` band in place, so a
        /// re-worded service reaches an already-attached client (a re-wording is a
        /// `Changed`, not a stale mark, since the description is cosmetic, not identity).
        /// Empty ⇒ the band goes.
        description: String,
        /// The fresh `queue NAME` lane, resolved — re-stamps the info view's `Queue` row in
        /// place, so a lane move reaches an already-attached client. Empty ⇒ the row goes.
        queue: String,
        /// The fresh level on that lane, spelled with the config word — re-stamps the
        /// `Queue` row's parenthetical in place, so a `priority` edit reaches an
        /// already-attached client too. Empty ⇒ the row shows the bare lane.
        queue_priority: String,
        /// The lane's fresh live parallelism — re-stamps the `Queue` row's ` · parallelism N`
        /// suffix in place. `None` ⇒ the daemon sent none, and the row shows the bare lane.
        queue_parallelism: Option<u32>,
        /// Whether the service's trigger is now a poller (ADR-0070 §4b) — a kind change
        /// re-stamps the card's bit in place. **Render-unused**: the `~` sigil it once tracked
        /// was dropped, so the reconfigure leaves the bare `Next` countdown unchanged.
        is_poller: bool,
    },
    /// A removed-but-still-running service (the reconcile "orphaned" case): flag the
    /// card orphan; its running badge is left untouched.
    Orphaned {
        /// The orphaned service's name.
        service: String,
    },
    /// A returning id re-bound to its running orphan (the reconcile "adopted" case):
    /// clear the orphan flag.
    Adopted {
        /// The re-bound service's name.
        service: String,
    },
    /// A changed-but-still-running service (the reconcile "stale" case): flag the card
    /// stale (the 🕸️ marker). A cold reload never bounces a running instance (ADR-0028), so
    /// its badge is left untouched — the new recipe is staged, and the flag is cleared on the
    /// next re-arm ([`Armed`](ServiceEvent::Armed)), not by a reconcile event (there is no
    /// "un-stale" verdict — adoption is a runtime act).
    Staled {
        /// The stale service's name.
        service: String,
    },
    /// A removed-and-not-running service (the reconcile "dropped" case): remove its
    /// card from the dashboard entirely (ADR-0028) — a no-longer-configured service
    /// with dead controls is a lie, not a status.
    Dropped {
        /// The dropped service's name.
        service: String,
    },
    /// A **queue lane's** parallelism changed on the daemon — an operator's `+`/`-` (from any
    /// attached dashboard, including this one) or a reload putting the declared width back.
    ///
    /// Lane-named, not service-named — the only such event here, and for the reason the
    /// datum is the lane's: the fold re-stamps **every** card on that lane, so the number is
    /// the same whichever member service the operator had selected. (`Queued`'s lane-carrying
    /// payload is the precedent for a lane crossing this seam at all.)
    QueueParallelism {
        /// The lane, spelled with the resolved canonical name the cards carry.
        queue: String,
        /// How many runs it now admits at once.
        parallelism: u32,
    },
}

impl ServiceEvent {
    /// The service this event names, or `None` for the one lane-named event
    /// ([`QueueParallelism`](Self::QueueParallelism)). The model reads it to find the
    /// multi-copy family a copy's event lands on.
    pub fn service(&self) -> Option<&str> {
        match self {
            ServiceEvent::Armed { service }
            | ServiceEvent::Paused { service, .. }
            | ServiceEvent::Queued { service, .. }
            | ServiceEvent::Checking { service }
            | ServiceEvent::CheckDone { service }
            | ServiceEvent::RunStarted { service }
            | ServiceEvent::StepEntered { service, .. }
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
            ServiceEvent::QueueParallelism { .. } => None,
        }
    }
}

/// The [`Reporter`] the app attaches: every engine call is transcribed to a
/// [`ServiceEvent`] and sent down the channel. An `mpsc::Sender` is already `Sync`
/// (rustc ≥ 1.96), so the bare sender is shared across every service thread without a
/// `Mutex` (and so without a poison branch). A send that fails — the receiver (the
/// shell) has gone — is dropped: the dashboard is a best-effort observer, never a
/// back-pressure on the run.
pub struct ChannelReporter {
    tx: Sender<ServiceEvent>,
}

impl ChannelReporter {
    /// Build a reporter that sends each event on `tx`.
    pub fn new(tx: Sender<ServiceEvent>) -> Self {
        Self { tx }
    }

    /// Best-effort send: drop the event if the receiver is gone (never
    /// `unwrap`/`expect`, never block the run).
    fn emit(&self, event: ServiceEvent) {
        let _ = self.tx.send(event);
    }
}

impl Reporter for ChannelReporter {
    fn service_armed(&self, service: &str) {
        self.emit(ServiceEvent::Armed {
            service: service.to_string(),
        });
    }

    fn service_paused(&self, service: &str, paused: bool) {
        self.emit(ServiceEvent::Paused {
            service: service.to_string(),
            paused,
        });
    }

    fn service_stopping(&self, service: &str) {
        self.emit(ServiceEvent::Draining {
            service: service.to_string(),
        });
    }

    fn queue_waiting(&self, service: &str, queue: &str) {
        self.emit(ServiceEvent::Queued {
            service: service.to_string(),
            queue: queue.to_string(),
        });
    }

    fn check_started(&self, service: &str) {
        self.emit(ServiceEvent::Checking {
            service: service.to_string(),
        });
    }

    fn check_finished(&self, service: &str) {
        self.emit(ServiceEvent::CheckDone {
            service: service.to_string(),
        });
    }

    fn run_started(&self, service: &str) {
        self.emit(ServiceEvent::RunStarted {
            service: service.to_string(),
        });
    }

    fn step_entered(&self, service: &str, breadcrumb: &str) {
        self.emit(ServiceEvent::StepEntered {
            service: service.to_string(),
            breadcrumb: breadcrumb.to_string(),
        });
    }

    fn run_ok(&self, service: &str, elapsed: Duration) {
        self.emit(ServiceEvent::RunOk {
            service: service.to_string(),
            elapsed,
        });
    }

    fn run_failed(&self, service: &str, reason: &str, elapsed: Duration) {
        self.emit(ServiceEvent::RunFailed {
            service: service.to_string(),
            reason: reason.to_string(),
            elapsed,
        });
    }

    fn agent_finished(
        &self,
        service: &str,
        turns: Option<u32>,
        tokens: Option<u64>,
        cost: Option<f64>,
    ) {
        self.emit(ServiceEvent::AgentFinished {
            service: service.to_string(),
            turns,
            tokens,
            cost,
        });
    }

    fn service_error(&self, service: &str, reason: &str) {
        self.emit(ServiceEvent::Errored {
            service: service.to_string(),
            reason: reason.to_string(),
        });
    }

    fn service_crashed(&self, service: &str, reason: &str) {
        self.emit(ServiceEvent::Crashed {
            service: service.to_string(),
            reason: reason.to_string(),
            poisoned: false,
        });
    }

    fn service_abandoned(&self, service: &str, reason: &str) {
        // A force-abandon folds to the same terminal `Crashed` badge as a plain crash, but
        // poisoned: the card refuses `[s]` and the daemon refuses a re-arm (Decision 1/2).
        self.emit(ServiceEvent::Crashed {
            service: service.to_string(),
            reason: reason.to_string(),
            poisoned: true,
        });
    }

    fn quit_requested(&self, service: &str) {
        self.emit(ServiceEvent::QuitRequested {
            service: service.to_string(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn each_reporter_call_transcribes_to_one_event() {
        let (tx, rx) = mpsc::channel();
        let reporter = ChannelReporter::new(tx);
        reporter.service_armed("svc");
        reporter.run_started("svc");
        reporter.step_entered("svc", "in_worktree");
        reporter.run_ok("svc", Duration::from_millis(29));
        reporter.run_failed("svc", "boom", Duration::from_millis(7));
        reporter.agent_finished("svc", Some(3), Some(20_078), Some(0.05));
        reporter.service_paused("svc", true);
        reporter.service_stopping("svc");
        reporter.queue_waiting("svc", "ops::heavy");
        reporter.check_started("svc");
        reporter.check_finished("svc");
        reporter.service_error("svc", "board unreachable");
        reporter.service_crashed("svc", "init failed: boom");
        reporter.service_abandoned("svc", "force-stopped; thread abandoned");
        let got: Vec<ServiceEvent> = rx.try_iter().collect();
        assert_eq!(
            got,
            vec![
                ServiceEvent::Armed {
                    service: "svc".into()
                },
                ServiceEvent::RunStarted {
                    service: "svc".into()
                },
                ServiceEvent::StepEntered {
                    service: "svc".into(),
                    breadcrumb: "in_worktree".into()
                },
                // The engine-measured `elapsed` lands on the event verbatim.
                ServiceEvent::RunOk {
                    service: "svc".into(),
                    elapsed: Duration::from_millis(29)
                },
                ServiceEvent::RunFailed {
                    service: "svc".into(),
                    reason: "boom".into(),
                    elapsed: Duration::from_millis(7)
                },
                // The per-run usage lands on the event verbatim.
                ServiceEvent::AgentFinished {
                    service: "svc".into(),
                    turns: Some(3),
                    tokens: Some(20_078),
                    cost: Some(0.05)
                },
                ServiceEvent::Paused {
                    service: "svc".into(),
                    paused: true
                },
                ServiceEvent::Draining {
                    service: "svc".into()
                },
                // The wait names its lane; the check pair that closes it and brackets the
                // vendor window names only the service, on both edges.
                ServiceEvent::Queued {
                    service: "svc".into(),
                    queue: "ops::heavy".into()
                },
                ServiceEvent::Checking {
                    service: "svc".into()
                },
                ServiceEvent::CheckDone {
                    service: "svc".into()
                },
                ServiceEvent::Errored {
                    service: "svc".into(),
                    reason: "board unreachable".into()
                },
                ServiceEvent::Crashed {
                    service: "svc".into(),
                    reason: "init failed: boom".into(),
                    poisoned: false,
                },
                ServiceEvent::Crashed {
                    service: "svc".into(),
                    reason: "force-stopped; thread abandoned".into(),
                    poisoned: true,
                },
            ]
        );
    }

    #[test]
    fn a_send_after_the_receiver_drops_is_silently_ignored() {
        let (tx, rx) = mpsc::channel();
        let reporter = ChannelReporter::new(tx);
        drop(rx);
        // No panic, no fault — the dashboard never back-pressures the run.
        reporter.run_ok("svc", Duration::ZERO);
    }
}
