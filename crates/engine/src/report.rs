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
//! ([`fire_ok`](Reporter::fire_ok)/[`fire_failed`](Reporter::fire_failed)) as
//! data — the authoritative fire duration the supervisor brackets with a plain
//! span (ADR-0024). It is carried as a value, not a clock: no method exposes a
//! time *source*, the seam stays OS-free and vendor-blind, and the front-end
//! model stays a deterministic fold that reads no clock. Uptime and
//! arrival-stamped timings remain front-end-owned.

use std::sync::Arc;
use std::time::Duration;

/// A fire-and-forget observer of a service's lifecycle and per-fire boundaries.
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

    /// The service's pause state changed. Defined now for the front-end's
    /// header/badge to reflect; only a future control seam (ADR-0024) will *cause*
    /// it, so the engine itself never calls this today.
    fn service_paused(&self, service: &str, paused: bool);

    /// A graceful-drain interrupt (`q`, not a control `Stop`) is transitioning this
    /// running service to `Stopping`. Emitted once per drained `Running` service at
    /// the token-flip, never for an already-`Stopping` control-`Stop`, never on
    /// init fault / crash / force-quit.
    fn service_stopping(&self, service: &str);

    /// A fire began — the service's `on_trigger` body is about to run.
    fn fire_started(&self, service: &str);

    /// A breadcrumb-worthy step was entered inside a fire (or a lifecycle body):
    /// `breadcrumb` is a short, render-agnostic label (e.g. `"in_worktree"`).
    fn step_entered(&self, service: &str, breadcrumb: &str);

    /// A fire finished without faulting; `elapsed` is the engine-measured fire
    /// duration (the span the supervisor brackets around the fire body).
    fn fire_ok(&self, service: &str, elapsed: Duration);

    /// A fire faulted; `reason` is the fault's message and `elapsed` is the
    /// engine-measured fire duration up to the fault.
    fn fire_failed(&self, service: &str, reason: &str, elapsed: Duration);

    /// One `run_agent` step finished, carrying the provider-confirmed per-run usage
    /// the front-end folds into its per-service + session token/cost counters: the
    /// turn count, the total tokens consumed, and the run cost in USD. Each is `Some`
    /// only when the provider's result envelope confirmed it (the
    /// envelope-verification rule); the front-end adds only the present values. Fired
    /// once per agent run, so a fire that runs several agents accumulates naturally —
    /// orthogonal to `fire_ok`/`fire_failed`, which bound the whole fire.
    fn agent_finished(
        &self,
        service: &str,
        turns: Option<u32>,
        tokens: Option<u64>,
        cost: Option<f64>,
    );

    /// afkd's own trigger/service diagnostic fired (poll/claim/lifecycle/scratch) —
    /// not a fire fault; the front-end surfaces it as a visible error indicator
    /// without counting it as a failed fire.
    fn service_error(&self, service: &str, reason: &str);

    /// The service exited **involuntarily** and is no longer running — its `init`
    /// faulted, so the trigger never armed (ADR-0012 §5). Distinct from a transient
    /// fire fault ([`fire_failed`](Reporter::fire_failed), which leaves the service
    /// armed and idle) and from a voluntary control stop
    /// ([`service_paused(true)`](Reporter::service_paused)): the front-end surfaces a
    /// crashed service as a terminal alarm state that a restart (`s`) recovers from.
    fn service_crashed(&self, service: &str, reason: &str);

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
    /// it — re-read + reconcile + `broadcast_reload_result` — between fires, not
    /// inside the step. `service` is the service whose body ran the step, carried
    /// only for the bound-name idiom; the intent is process-wide, not per-service.
    /// Defaulted to a no-op so every existing `Reporter` (and test-double) keeps
    /// compiling untouched — only the live `HeadlessReporter` overrides it.
    fn reload_requested(&self, service: &str) {
        let _ = service;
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

    /// A unit of **non-fire service-thread work** is about to begin — the in-flight
    /// *start* whose end is [`service_busy`](Reporter::service_busy). A long poll (a
    /// provider claim sits ~10s inside one poll span) otherwise reads as a single
    /// saturated bar at completion, so the sparkline stays flat while the work runs;
    /// this start-marker lets the front-end animate the in-flight remainder every
    /// sample tick, exactly as [`fire_started`](Reporter::fire_started) does for a
    /// fire. It carries no duration (the authoritative span still lands on
    /// `service_busy`) and does **not** touch `Badge::Busy` — it feeds only the
    /// sparkline. Emitted at a poll site paired with the balancing `service_busy`;
    /// the quick lifecycle-body `service_busy` calls stay unpaired (a completion with
    /// no prior start folds fine). Defaulted to a no-op so every existing `Reporter`
    /// (and test-double) keeps compiling untouched — only the interactive
    /// `ChannelReporter` overrides it.
    fn service_busy_started(&self, service: &str) {
        let _ = service;
    }

    /// A unit of **non-fire service-thread work** finished, and `elapsed` is the
    /// engine-measured span it took: a trigger poll/fetch (with the claim and
    /// `on_claim` it bundles), an `init`/`cleanup` body, or a terminal lifecycle
    /// action (`on_done`/`on_fail`: `move_to`, add/remove label, member changes,
    /// comment/attachment posts). The front-end folds it into the activity
    /// sparkline exactly as it folds a fire's [`fire_ok`](Reporter::fire_ok)
    /// duration, so the thread's work outside the `run{}` body reads on the chart
    /// too. When a poll site opened the span with
    /// [`service_busy_started`](Reporter::service_busy_started), this completion
    /// closes it (clearing the in-flight marker and folding the authoritative
    /// `elapsed`); an unpaired completion still folds fine. Orthogonal to `fire_*`
    /// (the fire is timed by its own span) and disjoint in time from it — the trigger
    /// loop is strictly serial — so there is no double-count. This is **not** the
    /// `Badge::Busy` fire state. Defaulted to a no-op so every existing `Reporter`
    /// (and test-double) keeps compiling untouched — only the interactive
    /// `ChannelReporter` overrides it.
    fn service_busy(&self, service: &str, elapsed: Duration) {
        let _ = (service, elapsed);
    }

    /// The service's **next firing/poll instant** moved, carried as the `remaining`
    /// [`Duration`] the front-end counts down (ADR-0070 §1/§2). A scheduler
    /// (`interval`/`daily`/`hourly`/`monthly`) reports the remaining to its next fire;
    /// a poller reports the remaining to its next *check*. `None` clears it — the
    /// service is stopped, crashed, in-flight, or event-driven (`watch`/`webhook`/`none`
    /// never call this, so their cell stays blank by construction). Emitted from the
    /// drive loop each beat, so a late attach reads a live countdown rather than a
    /// boot-time freeze; the value is a **remaining duration**, not an absolute instant,
    /// so `afkd top <ip:port>` never imports a foreign clock's skew (ADR-0070 §2).
    /// Defaulted to a no-op so every existing `Reporter` (and test-double) keeps
    /// compiling untouched — only the daemon host's `BroadcastReporter` overrides it (to
    /// store the deadline the attach snapshot stamps).
    fn service_next_fire(&self, service: &str, remaining: Option<Duration>) {
        let _ = (service, remaining);
    }
}

/// The default no-op observer: every method is empty, so attaching it costs
/// nothing and a run with no front-end behaves exactly as before.
pub struct NoopReporter;

impl Reporter for NoopReporter {
    fn service_armed(&self, _service: &str) {}
    fn service_paused(&self, _service: &str, _paused: bool) {}
    fn service_stopping(&self, _service: &str) {}
    fn fire_started(&self, _service: &str) {}
    fn step_entered(&self, _service: &str, _breadcrumb: &str) {}
    fn fire_ok(&self, _service: &str, _elapsed: Duration) {}
    fn fire_failed(&self, _service: &str, _reason: &str, _elapsed: Duration) {}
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
    fn quit_requested(&self, _service: &str) {}
    fn reload_requested(&self, _service: &str) {}
    fn draining(&self) {}
    fn service_busy_started(&self, _service: &str) {}
    fn service_busy(&self, _service: &str, _elapsed: Duration) {}
    fn service_next_fire(&self, _service: &str, _remaining: Option<Duration>) {}
}

/// The value carried in the [`RunContext`](crate::context::RunContext): a shared
/// [`Reporter`] bound to one service's name, with thin forwarders that stamp the
/// name so a step need only say *what* happened, not *which* service.
///
/// Cloned freely (an `Arc` + a `String`) so the context's `..self.clone()`
/// builders propagate it for free, and stamped onto the per-fire/per-body context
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

    /// Forward [`Reporter::fire_started`] for the bound service.
    pub fn fire_started(&self) {
        self.reporter.fire_started(&self.service);
    }

    /// Forward [`Reporter::step_entered`] for the bound service.
    pub fn step_entered(&self, breadcrumb: &str) {
        self.reporter.step_entered(&self.service, breadcrumb);
    }

    /// Forward [`Reporter::fire_ok`] for the bound service.
    pub fn fire_ok(&self, elapsed: Duration) {
        self.reporter.fire_ok(&self.service, elapsed);
    }

    /// Forward [`Reporter::fire_failed`] for the bound service.
    pub fn fire_failed(&self, reason: &str, elapsed: Duration) {
        self.reporter.fire_failed(&self.service, reason, elapsed);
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

    /// Forward [`Reporter::quit_requested`] for the bound service.
    pub fn quit_requested(&self) {
        self.reporter.quit_requested(&self.service);
    }

    /// Forward [`Reporter::reload_requested`] for the bound service.
    pub fn reload_requested(&self) {
        self.reporter.reload_requested(&self.service);
    }

    /// Forward [`Reporter::service_busy_started`] for the bound service.
    pub fn service_busy_started(&self) {
        self.reporter.service_busy_started(&self.service);
    }

    /// Forward [`Reporter::service_busy`] for the bound service.
    pub fn service_busy(&self, elapsed: Duration) {
        self.reporter.service_busy(&self.service, elapsed);
    }

    /// Forward [`Reporter::service_next_fire`] for the bound service.
    pub fn next_fire(&self, remaining: Option<Duration>) {
        self.reporter.service_next_fire(&self.service, remaining);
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

    /// A test double recording every forwarded event as a tagged string.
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
        fn fire_started(&self, service: &str) {
            self.0.lock().unwrap().push(format!("started:{service}"));
        }
        fn step_entered(&self, service: &str, breadcrumb: &str) {
            self.0
                .lock()
                .unwrap()
                .push(format!("step:{service}:{breadcrumb}"));
        }
        fn fire_ok(&self, service: &str, elapsed: Duration) {
            self.0
                .lock()
                .unwrap()
                .push(format!("ok:{service}:{}", elapsed.as_millis()));
        }
        fn fire_failed(&self, service: &str, reason: &str, elapsed: Duration) {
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
        fn draining(&self) {
            self.0.lock().unwrap().push("draining".to_string());
        }
        fn service_busy_started(&self, service: &str) {
            self.0
                .lock()
                .unwrap()
                .push(format!("busy_started:{service}"));
        }
        fn service_busy(&self, service: &str, elapsed: Duration) {
            self.0
                .lock()
                .unwrap()
                .push(format!("busy:{service}:{}", elapsed.as_millis()));
        }
        fn service_next_fire(&self, service: &str, remaining: Option<Duration>) {
            self.0.lock().unwrap().push(format!(
                "next_fire:{service}:{:?}",
                remaining.map(|d| d.as_millis())
            ));
        }
    }

    #[test]
    fn handle_binds_the_service_name_onto_every_forwarder() {
        let rec = Arc::new(Recorder(Mutex::new(Vec::new())));
        let handle = ReportHandle::new(rec.clone(), "svc");
        handle.service_armed();
        handle.service_stopping();
        handle.fire_started();
        handle.step_entered("in_worktree");
        handle.fire_ok(Duration::from_millis(29));
        handle.fire_failed("boom", Duration::from_millis(7));
        handle.agent_finished(Some(3), Some(20_078), Some(0.05));
        handle.service_error("board unreachable");
        handle.service_busy_started();
        handle.service_busy(Duration::from_millis(13));
        handle.next_fire(Some(Duration::from_millis(1800)));
        handle.next_fire(None);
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
                // The non-fire busy span's start/end pair forwards through the handle.
                "busy_started:svc",
                "busy:svc:13",
                // The next-fire countdown forwards through the handle, `Some` and `None`.
                "next_fire:svc:Some(1800)",
                "next_fire:svc:None",
            ],
        );
    }

    #[test]
    fn noop_reporter_every_method_is_an_inert_no_op() {
        // Drive every method through `&dyn Reporter` so each empty body is hit,
        // including `service_paused` (the engine never calls it today).
        let reporter: &dyn Reporter = &NoopReporter;
        reporter.service_armed("svc");
        reporter.service_paused("svc", true);
        reporter.service_stopping("svc");
        reporter.fire_started("svc");
        reporter.step_entered("svc", "in_worktree");
        reporter.fire_ok("svc", Duration::from_millis(29));
        reporter.fire_failed("svc", "boom", Duration::from_millis(7));
        reporter.agent_finished("svc", Some(1), Some(100), Some(0.01));
        reporter.service_error("svc", "board unreachable");
        reporter.draining();
        reporter.service_busy_started("svc");
        reporter.service_busy("svc", Duration::from_millis(13));
        reporter.service_next_fire("svc", Some(Duration::from_millis(1800)));
        reporter.service_next_fire("svc", None);
    }

    #[test]
    fn default_handle_is_the_noop_handle() {
        // `ReportHandle::default()` is the zero-cost no-op handle: every forwarder
        // is inert and the Debug carries an empty bound service.
        let handle = ReportHandle::default();
        handle.service_armed();
        handle.fire_ok(Duration::ZERO);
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
        handle.fire_ok(Duration::ZERO);
        // The hand Debug impl prints the bound service and a reporter placeholder.
        let shown = format!("{handle:?}");
        assert!(shown.contains("service"));
        assert!(shown.contains("<reporter>"));
    }
}
