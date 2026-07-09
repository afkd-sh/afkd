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
//! supervisor takes an `Option<Receiver<ServiceControl>>`, and with `None` attached the
//! headless `run` path dispatches nothing a front-end sent.
//!
//! A **running step** reaches the same sink through the write-side [`ControlHandle`] the
//! supervisor seeds onto every [`RunContext`](crate::context::RunContext) — the exact
//! mirror of the read-only [`ReportHandle`](crate::report::ReportHandle) (ADR-0052 §5).
//! The supervisor mints *that* channel itself, so a lifecycle step behaves identically
//! under `run` and `run -i`. Outside a supervised service the handle is
//! [detached](ControlHandle::noop) and every send is inert.

use crate::supervisor::SupervisedService;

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
///   fire drains, run its `cleanup`, then park the service. A no-op if it is
///   already stopped.
/// - [`Restart`](ServiceControl::Restart) — stop the named service and re-arm it **on
///   the `Stopped` edge** (ADR-0052 §5): the supervisor flips the stop exactly as
///   `Stop` does and, when the joiner reports the thread (and its `cleanup`) finished,
///   re-arms instead of parking. On an already-stopped target there is nothing to drain,
///   so it simply starts it. A no-op on a `Stopping`/`Restarting`/unknown service. The
///   edge lives **inside** the supervisor precisely so a headless lifecycle step gets a
///   restart the interactive front-end's `pending_restart` tracker cannot provide, and so
///   a naive `Stop`-then-`Start` cannot race the `Start` guard.
/// - [`Fire`](ServiceControl::Fire) — deliver an **operator fire signal** to the named
///   service's trigger (the `[t]` key, which forces one run of any idle service): route
///   it to the running service's retained `Trigger` via
///   [`Trigger::fire`](crate::trigger::Trigger::fire), whatever its kind, so its blocked
///   drive loop runs once. A no-op if the service is not currently running (a
///   parked/again-arming service has no live drive to fire; the UI already gates it to a
///   running, idle service).
/// - [`Insert`](ServiceControl::Insert) — park a brand-new service as **Stopped**
///   carrying its arm-recipe (ADR-0028 reload "added" case); a later `Start` arms it.
///   A no-op if a service of that name already exists.
/// - [`AbortShutdown`](ServiceControl::AbortShutdown) — a **global**, name-less signal:
///   cancel an in-flight graceful drain and return the supervisor to Phase 1 (running)
///   instead of exiting. Rides this same control channel, so no new inbox is invented; it
///   is the only control the drain loop does **not** ignore. A no-op outside a drain
///   (Phase 1 dispatches it to nothing). Headless it is unreachable because no front-end
///   channel is attached and no step writes the seeded [`ControlHandle`], so the
///   byte-for-byte headless `run` path is preserved.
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
    /// Deliver an operator fire signal to the named service's trigger, forcing one run
    /// whatever its kind — only if it is currently running. A no-op otherwise (nothing
    /// to fire).
    Fire {
        /// The service whose trigger to fire.
        name: String,
    },
    /// Park a brand-new service as Stopped carrying its arm-recipe (ADR-0028); a
    /// later `Start` arms it. A no-op if the name already exists.
    Insert(Box<SupervisedService>),
    /// Cancel an in-flight graceful drain and resume Phase 1 (running) — the `a` abort
    /// (return to the dashboard, don't exit). Global (names no service). A no-op unless a
    /// drain is in flight.
    AbortShutdown,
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
            ServiceControl::Fire { name } => f.debug_struct("Fire").field("name", name).finish(),
            ServiceControl::Insert(svc) => f.debug_tuple("Insert").field(&svc.name).finish(),
            ServiceControl::AbortShutdown => f.write_str("AbortShutdown"),
        }
    }
}

/// The sender half a front-end holds to drive per-service start/stop. A best-effort
/// handle: a send after the supervisor has wound down is simply dropped (the front-end
/// never back-pressures or panics on the run).
#[derive(Clone, Debug)]
pub struct ControlSender {
    tx: std::sync::mpsc::Sender<ServiceControl>,
}

impl ControlSender {
    /// Send a control command to the supervisor. Best-effort: a closed channel (the
    /// supervisor wound down) drops the command rather than faulting.
    pub fn send(&self, control: ServiceControl) {
        let _ = self.tx.send(control);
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
/// the per-fire/per-body context, so `init`, `on_trigger`, and `cleanup` alike can enqueue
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

    /// Enqueue `control` onto the supervisor's channel. A no-op when detached, and
    /// best-effort when attached — the step never back-pressures or panics on the run.
    /// The command is **deferred**, never re-entrant: the supervisor dispatches it on its
    /// next beat, after the fire that enqueued it has returned (ADR-0052 §6).
    pub fn send(&self, control: ServiceControl) {
        if let Some(sender) = &self.sender {
            sender.send(control);
        }
    }

    /// Whether this handle reaches a supervisor — so a step can ask before building a
    /// command it has nowhere to send.
    pub fn is_attached(&self) -> bool {
        self.sender.is_some()
    }
}

/// Build a connected control pair: the [`ControlSender`] a producer holds and the
/// receiver the supervisor owns. A front-end passes its receiver to
/// [`with_control`](crate::supervisor::Supervisor::with_control) as `Some(rx)`; the
/// supervisor mints a second, internal pair for the [`ControlHandle`] it seeds onto every
/// run context (ADR-0052 §5). Both receivers feed the one dispatch.
pub fn control_channel() -> (ControlSender, std::sync::mpsc::Receiver<ServiceControl>) {
    let (tx, rx) = std::sync::mpsc::channel();
    (ControlSender { tx }, rx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{RunContext, RunToken};
    use crate::testutil::{CountingRunner, FakeClock};
    use crate::trigger::IntervalTrigger;
    use std::sync::Arc;

    /// A minimal parked service named `name`, enough to construct the control
    /// variants; the recipe fields are opaque to the seam.
    fn svc(name: &str) -> Box<SupervisedService> {
        let base = RunContext::new("/work", "/scratch/run1", RunToken::new("run1"));
        Box::new(SupervisedService {
            name: name.to_string(),
            autostart: false,
            trigger: Arc::new(IntervalTrigger::with_default_interval(base.clone())),
            runner: Arc::new(CountingRunner::new()),
            clock: Arc::new(FakeClock::new(Vec::new())),
            init: Vec::new(),
            cleanup: Vec::new(),
            lifecycle_base: base,
            host_requirements: Vec::new(),
            sink: SupervisedService::stdio_sink(),
        })
    }

    #[test]
    fn debug_names_the_variant_and_service_and_elides_the_recipe() {
        // The hand-written `Debug` prints the variant + service name and renders the
        // opaque recipe as the literal `"<recipe>"` (never dumping the trait objects).
        let stop = format!("{:?}", ServiceControl::Stop("web".into()));
        assert_eq!(stop, r#"Stop("web")"#);

        let fire = format!("{:?}", ServiceControl::Fire { name: "web".into() });
        assert_eq!(fire, r#"Fire { name: "web" }"#);

        let restart = format!("{:?}", ServiceControl::Restart { name: "web".into() });
        assert_eq!(restart, r#"Restart { name: "web" }"#);

        let insert = format!("{:?}", ServiceControl::Insert(svc("db")));
        assert_eq!(insert, r#"Insert("db")"#);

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

        // The global, name-less abort renders as the bare variant (no service, no recipe).
        let abort = format!("{:?}", ServiceControl::AbortShutdown);
        assert_eq!(abort, "AbortShutdown");
    }

    #[test]
    fn a_sent_command_arrives_on_the_receiver() {
        // `ServiceControl` is no longer `PartialEq` (a recipe carries trait objects),
        // so the round-trip is asserted via `matches!` on the variant + name rather
        // than an `assert_eq!` by value (ADR-0028).
        let (sender, rx) = control_channel();
        sender.send(ServiceControl::Stop("svc".into()));
        sender.send(ServiceControl::Fire { name: "svc".into() });
        sender.send(ServiceControl::Restart { name: "svc".into() });
        sender.send(ServiceControl::Start {
            name: "svc".into(),
            recipe: None,
        });
        assert!(matches!(rx.recv().unwrap(), ServiceControl::Stop(name) if name == "svc"));
        assert!(matches!(rx.recv().unwrap(), ServiceControl::Fire { name } if name == "svc"));
        assert!(matches!(rx.recv().unwrap(), ServiceControl::Restart { name } if name == "svc"));
        assert!(matches!(
            rx.recv().unwrap(),
            ServiceControl::Start { name, recipe: None } if name == "svc"
        ));
    }

    #[test]
    fn a_send_after_the_receiver_drops_is_silently_ignored() {
        let (sender, rx) = control_channel();
        drop(rx);
        // No panic, no fault — the front-end never back-pressures the run.
        sender.send(ServiceControl::Stop("svc".into()));
    }

    #[test]
    fn a_detached_handle_reports_it_and_swallows_every_send() {
        // The `RunContext` default (ADR-0052 §5): a step outside a supervised service
        // holds a handle it can always call, which reaches nothing.
        let handle = ControlHandle::noop();
        assert!(!handle.is_attached());
        handle.send(ServiceControl::Restart { name: "svc".into() });
    }

    #[test]
    fn an_attached_handle_delivers_onto_the_supervisors_channel() {
        // The write-side seam end-to-end: what a step enqueues is exactly what the
        // supervisor's `dispatch_control` reads off the receiver.
        let (sender, rx) = control_channel();
        let handle = ControlHandle::new(sender);
        assert!(handle.is_attached());
        handle.send(ServiceControl::Restart { name: "svc".into() });
        assert!(matches!(rx.recv().unwrap(), ServiceControl::Restart { name } if name == "svc"));
    }

    #[test]
    fn an_attached_handle_outliving_the_supervisor_is_inert_not_fatal() {
        // A handle on a context still alive after the run wound down: best-effort at
        // every layer, so the send is dropped rather than faulting the step.
        let (sender, rx) = control_channel();
        let handle = ControlHandle::new(sender);
        drop(rx);
        handle.send(ServiceControl::Stop("svc".into()));
        assert!(
            handle.is_attached(),
            "attachment is about the sender, not the receiver"
        );
    }
}
