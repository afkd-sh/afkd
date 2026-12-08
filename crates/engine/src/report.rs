//! The observer seam: a fire-and-forget [`Reporter`] the supervisor drives so an attached
//! front-end can watch a run without the engine learning it exists (ADR-0024). Completion
//! events carry the engine-measured `elapsed` as a value, never a clock, so the front-end
//! model stays a deterministic fold.

use std::sync::Arc;
use std::time::Duration;

use crate::daemoncall::{DaemonReply, DaemonRequest, DaemonTarget};
use crate::payload::Item;
use crate::sync::StopToken;

/// A fire-and-forget observer of a service's lifecycle and per-run boundaries. Every
/// method must not block or fault: the engine emits these on its hot path and never
/// inspects a result. [`read_line`](Reporter::read_line) and
/// [`daemon_call`](Reporter::daemon_call) are the two a run asks and waits on, each bounded
/// by its `stop`.
pub trait Reporter: Send + Sync {
    /// The service's `init` succeeded and its trigger is about to arm; never on an init
    /// fault.
    fn service_armed(&self, service: &str);

    /// The service's pause state changed: `true` when it parks `Stopped`, `false` when it
    /// re-arms.
    fn service_paused(&self, service: &str, paused: bool);

    /// A service is transitioning to `Stopping`, announced at its token flip. A program's stop
    /// path has no client to paint an optimistic badge, so the engine announces the edge
    /// itself; never re-emitted for a service already stopping.
    fn service_stopping(&self, service: &str);

    /// A reload changed this running service while a run was in flight: the run ends on its
    /// old recipe, then the service restarts on the new one. Closed by the
    /// [`service_stopping`](Reporter::service_stopping) at the run's end and the re-arm's
    /// [`service_armed`](Reporter::service_armed), or by a park or a crash.
    fn restart_after_run(&self, service: &str) {
        let _ = service;
    }

    /// A run began.
    fn run_started(&self, service: &str);

    /// The run that just began works on `item`, the unit its trigger claimed: fired right after
    /// [`run_started`](Reporter::run_started) for a run whose context carries one, and never for
    /// another.
    fn run_item(&self, service: &str, item: &Item) {
        let _ = (service, item);
    }

    /// The run that is ending wrote its run dir `run`, the id `afk runs` lists and `afk
    /// trace` takes: fired right before [`run_ok`](Reporter::run_ok) or
    /// [`run_failed`](Reporter::run_failed) for a run whose facts name one, and never for
    /// another.
    fn run_named(&self, service: &str, run: &str) {
        let _ = (service, run);
    }

    /// A breadcrumb-worthy step was entered inside a run or a lifecycle body.
    fn step_entered(&self, service: &str, breadcrumb: &str);

    /// A run finished without faulting; `elapsed` is the engine-measured run duration.
    fn run_ok(&self, service: &str, elapsed: Duration);

    /// A run faulted; `elapsed` is the engine-measured run duration up to the fault.
    fn run_failed(&self, service: &str, reason: &str, elapsed: Duration);

    /// A run ended whose trigger parked its unit, in place of [`run_ok`](Reporter::run_ok)
    /// or [`run_failed`](Reporter::run_failed): whatever its signal, the run is no fault.
    /// Its default is `run_ok`, so a reporter that cannot tell a park apart still never
    /// counts it as a failure.
    fn run_parked(&self, service: &str, elapsed: Duration) {
        self.run_ok(service, elapsed);
    }

    /// A run ended that a stop cut while it waited for a lane or a lock, in place of
    /// [`run_ok`](Reporter::run_ok) or [`run_failed`](Reporter::run_failed): the stop is no
    /// fault of the run. Its default is `run_ok`, so a reporter that cannot tell a stop apart
    /// still never counts it as a failure.
    fn run_stopped(&self, service: &str, elapsed: Duration) {
        self.run_ok(service, elapsed);
    }

    /// One agent send finished, with the usage its provider's envelope confirmed; each is
    /// `Some` only when confirmed. Fired once per send, so a run with several accumulates.
    fn agent_finished(
        &self,
        service: &str,
        turns: Option<u32>,
        tokens: Option<u64>,
        cost: Option<f64>,
    );

    /// afkd's own trigger or service diagnostic fired: an error indicator, not a failed run.
    fn service_error(&self, service: &str, reason: &str);

    /// The service's `init` or its trigger loop faulted (a drive that returned
    /// [`DriveOutcome::Faulted`](crate::trigger::DriveOutcome::Faulted)): a terminal alarm a
    /// restart recovers from, distinct from a transient run fault and a voluntary stop. An
    /// `init` fault comes with no `service_armed`; a loop fault comes after it.
    fn service_crashed(&self, service: &str, reason: &str);

    /// The service was force-abandoned and its thread leaked; `reason` is the poison message.
    /// Unlike a crash it is not re-armable until that thread finally joins, when the
    /// [`service_paused(true)`](Reporter::service_paused) reclaim lifts the poison.
    fn service_abandoned(&self, service: &str, reason: &str) {
        let _ = (service, reason);
    }

    /// A body asked for a daemon-wide quit; the daemon drains and exits 0 for the process
    /// manager to relaunch it. `service` names the body that asked.
    ///
    /// # Errors
    ///
    /// `Err(reason)` means no daemon took it; the body sees `reason` as an `afkd.Daemon_Error`.
    fn quit_requested(&self, service: &str) -> Result<(), String> {
        let _ = service;
        Ok(())
    }

    /// A body asked for a daemon-wide reload, applied by the main loop between runs, not
    /// inside the step.
    ///
    /// # Errors
    ///
    /// `Err(reason)` means it was not queued because the daemon is quitting; the body sees `reason`
    /// as an `afkd.Daemon_Error`.
    fn reload_requested(&self, service: &str) -> Result<(), String> {
        let _ = service;
        Ok(())
    }

    /// A body asked to set `queue` to admit `capacity` runs, in memory only. Applied before
    /// returning, unlike quit and reload, so a body can narrow a lane, work and widen it
    /// back within one run; the interpreter holds no registry handle.
    fn queue_capacity_requested(&self, service: &str, queue: &str, capacity: usize) {
        let _ = (service, queue, capacity);
    }

    /// A body asked its user for a line, showing `prompt` (§14.11): the line without its
    /// ending, or `None` at end of input or once `stop` flips. A service run has no user,
    /// so it is `None` at once, with no prompt written and no stdin read; only a script's
    /// reporter answers, reading the terminal.
    fn read_line(&self, service: &str, prompt: &str, stop: &StopToken) -> Option<String> {
        let _ = (service, prompt, stop);
        None
    }

    /// A body's daemon call its process cannot serve, `request` of the daemon `target`
    /// names: a script's, which has no supervisor and reaches its daemon over the control
    /// endpoint. It blocks the run until the daemon answers, the call's own wait ends, or
    /// `stop` flips. A daemon's run serves its calls in process and never comes here.
    ///
    /// # Errors
    ///
    /// `Err(message)` is the `message` of the call's `afkd.Daemon_Error`, `afkd.<call>: …`.
    /// With no daemon to reach it is `afkd.<call>: this run reaches no daemon`.
    fn daemon_call(
        &self,
        service: &str,
        target: DaemonTarget<'_>,
        request: &DaemonRequest,
        stop: &StopToken,
    ) -> DaemonReply {
        let _ = (service, target, stop);
        Err(format!(
            "{}: this run reaches no daemon",
            request.call_name()
        ))
    }

    /// The name of the machine `service` runs on in the organization it has joined, which a
    /// run reads as its `run.machine`; `None` while it has joined none, and the run reads its
    /// hostname.
    fn machine(&self, service: &str) -> Option<String> {
        let _ = service;
        None
    }

    /// The run crossed the drain edge: an interrupt arrived. Fired once, daemon-wide, at the
    /// boundary every drain crosses, so a front-end can announce the shutdown.
    fn draining(&self) {}

    /// The remaining time to the service's next run, or a poller's next check, for the
    /// front-end to count down; `None` clears it. A duration rather than an instant, so a
    /// remote `top` never imports a foreign clock's skew. Emitted each beat.
    fn service_next_run(&self, service: &str, remaining: Option<Duration>) {
        let _ = (service, remaining);
    }

    /// This service's run is due and waiting in the line for `queue`; emitted only when the
    /// acquire actually waits. Closed by [`run_started`](Reporter::run_started); a wait the
    /// stop cuts short is closed by neither. A beat that takes the lane before it polls
    /// announces [`queue_waiting_to_poll`](Reporter::queue_waiting_to_poll) instead.
    fn queue_waiting(&self, service: &str, queue: &str) {
        let _ = (service, queue);
    }

    /// This service's poller waits in the line for `queue` before its beat polls: it has
    /// claimed nothing, so a stop that cuts the wait loses no work. Closed by
    /// [`check_started`](Reporter::check_started); a wait the stop cuts short is closed by
    /// neither. Every front-end draws it as a [`queue_waiting`](Reporter::queue_waiting),
    /// which is the default; only the pool controller tells the two apart.
    fn queue_waiting_to_poll(&self, service: &str, queue: &str) {
        self.queue_waiting(service, queue);
    }

    /// A run in flight has a `with queue(…)` block waiting in the line for `queue`; emitted
    /// only when the block's acquire actually waits. Always closed by
    /// [`run_queue_entered`](Reporter::run_queue_entered), whether the block took its place or
    /// a cancel cut the wait.
    fn run_queue_waiting(&self, service: &str, queue: &str) {
        let _ = (service, queue);
    }

    /// The wait [`run_queue_waiting`](Reporter::run_queue_waiting) announced has ended: the
    /// block took its place, or a cancel cut the wait. The run is still in flight.
    fn run_queue_entered(&self, service: &str) {
        let _ = service;
    }

    /// A poller's beat is about to touch its vendor (identity, reap, poll and claim are all
    /// network), so this is a check, not a run. Also closes any preceding
    /// [`queue_waiting_to_poll`](Reporter::queue_waiting_to_poll); always followed by
    /// [`check_finished`](Reporter::check_finished).
    fn check_started(&self, service: &str) {
        let _ = service;
    }

    /// The check window is closed, whatever its outcome. It may arrive after the run the
    /// check started has finished, so every consumer must fold it as a compare-and-set on
    /// "still checking".
    fn check_finished(&self, service: &str) {
        let _ = service;
    }
}

/// The default no-op observer.
#[derive(Debug)]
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
}

/// A shared [`Reporter`] bound to one service's name, carried in the
/// [`RunContext`](crate::context::RunContext), so a step need only say what happened.
#[derive(Clone)]
pub struct ReportHandle {
    reporter: Arc<dyn Reporter>,
    service: String,
}

impl std::fmt::Debug for ReportHandle {
    /// Prints the bound service name and a placeholder for the trait object.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReportHandle")
            .field("service", &self.service)
            .field("reporter", &"<reporter>")
            .finish()
    }
}

impl ReportHandle {
    /// A handle bound to no service over [`NoopReporter`], the context default.
    #[must_use]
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

    /// Forwards [`Reporter::service_armed`] for the bound service.
    pub fn service_armed(&self) {
        self.reporter.service_armed(&self.service);
    }

    /// Forwards [`Reporter::service_paused`] for the bound service.
    pub fn service_paused(&self, paused: bool) {
        self.reporter.service_paused(&self.service, paused);
    }

    /// Forwards [`Reporter::service_stopping`] for the bound service.
    pub fn service_stopping(&self) {
        self.reporter.service_stopping(&self.service);
    }

    /// Forwards [`Reporter::restart_after_run`] for the bound service.
    pub fn restart_after_run(&self) {
        self.reporter.restart_after_run(&self.service);
    }

    /// Forwards [`Reporter::queue_waiting`] for the bound service.
    pub fn queue_waiting(&self, queue: &str) {
        self.reporter.queue_waiting(&self.service, queue);
    }

    /// Forwards [`Reporter::queue_waiting_to_poll`] for the bound service.
    pub fn queue_waiting_to_poll(&self, queue: &str) {
        self.reporter.queue_waiting_to_poll(&self.service, queue);
    }

    /// Forwards [`Reporter::run_queue_waiting`] for the bound service.
    pub fn run_queue_waiting(&self, queue: &str) {
        self.reporter.run_queue_waiting(&self.service, queue);
    }

    /// Forwards [`Reporter::run_queue_entered`] for the bound service.
    pub fn run_queue_entered(&self) {
        self.reporter.run_queue_entered(&self.service);
    }

    /// Forwards [`Reporter::check_started`] for the bound service.
    pub fn check_started(&self) {
        self.reporter.check_started(&self.service);
    }

    /// Forwards [`Reporter::check_finished`] for the bound service.
    pub fn check_finished(&self) {
        self.reporter.check_finished(&self.service);
    }

    /// Forwards [`Reporter::run_started`] for the bound service.
    pub fn run_started(&self) {
        self.reporter.run_started(&self.service);
    }

    /// Forwards [`Reporter::run_item`] for the bound service.
    pub fn run_item(&self, item: &Item) {
        self.reporter.run_item(&self.service, item);
    }

    /// Forwards [`Reporter::run_named`] for the bound service.
    pub fn run_named(&self, run: &str) {
        self.reporter.run_named(&self.service, run);
    }

    /// Forwards [`Reporter::step_entered`] for the bound service.
    pub fn step_entered(&self, breadcrumb: &str) {
        self.reporter.step_entered(&self.service, breadcrumb);
    }

    /// Forwards [`Reporter::run_ok`] for the bound service.
    pub fn run_ok(&self, elapsed: Duration) {
        self.reporter.run_ok(&self.service, elapsed);
    }

    /// Forwards [`Reporter::run_failed`] for the bound service.
    pub fn run_failed(&self, reason: &str, elapsed: Duration) {
        self.reporter.run_failed(&self.service, reason, elapsed);
    }

    /// Forwards [`Reporter::run_parked`] for the bound service.
    pub fn run_parked(&self, elapsed: Duration) {
        self.reporter.run_parked(&self.service, elapsed);
    }

    /// Forwards [`Reporter::run_stopped`] for the bound service.
    pub fn run_stopped(&self, elapsed: Duration) {
        self.reporter.run_stopped(&self.service, elapsed);
    }

    /// Forwards [`Reporter::agent_finished`] for the bound service.
    pub fn agent_finished(&self, turns: Option<u32>, tokens: Option<u64>, cost: Option<f64>) {
        self.reporter
            .agent_finished(&self.service, turns, tokens, cost);
    }

    /// Forwards [`Reporter::service_error`] for the bound service.
    pub fn service_error(&self, reason: &str) {
        self.reporter.service_error(&self.service, reason);
    }

    /// Forwards [`Reporter::service_crashed`] for the bound service.
    pub fn service_crashed(&self, reason: &str) {
        self.reporter.service_crashed(&self.service, reason);
    }

    /// Forwards [`Reporter::service_abandoned`] for the bound service.
    pub fn service_abandoned(&self, reason: &str) {
        self.reporter.service_abandoned(&self.service, reason);
    }

    /// Forwards [`Reporter::quit_requested`] for the bound service, and its answer.
    ///
    /// # Errors
    ///
    /// Returns what [`Reporter::quit_requested`] returns.
    pub fn quit_requested(&self) -> Result<(), String> {
        self.reporter.quit_requested(&self.service)
    }

    /// Forwards [`Reporter::reload_requested`] for the bound service, and its answer.
    ///
    /// # Errors
    ///
    /// Returns what [`Reporter::reload_requested`] returns.
    pub fn reload_requested(&self) -> Result<(), String> {
        self.reporter.reload_requested(&self.service)
    }

    /// Forwards [`Reporter::queue_capacity_requested`] for the bound service.
    pub fn queue_capacity_requested(&self, queue: &str, capacity: usize) {
        self.reporter
            .queue_capacity_requested(&self.service, queue, capacity);
    }

    /// Forwards [`Reporter::read_line`] for the bound service, and its answer.
    #[must_use]
    pub fn read_line(&self, prompt: &str, stop: &StopToken) -> Option<String> {
        self.reporter.read_line(&self.service, prompt, stop)
    }

    /// Forwards [`Reporter::daemon_call`] for the bound service, and its answer.
    ///
    /// # Errors
    ///
    /// Returns what [`Reporter::daemon_call`] returns.
    pub fn daemon_call(
        &self,
        target: DaemonTarget<'_>,
        request: &DaemonRequest,
        stop: &StopToken,
    ) -> DaemonReply {
        self.reporter
            .daemon_call(&self.service, target, request, stop)
    }

    /// Forwards [`Reporter::machine`] for the bound service, and its answer.
    #[must_use]
    pub fn machine(&self) -> Option<String> {
        self.reporter.machine(&self.service)
    }

    /// Forwards [`Reporter::service_next_run`] for the bound service.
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
        fn restart_after_run(&self, service: &str) {
            self.0
                .lock()
                .unwrap()
                .push(format!("restart_after_run:{service}"));
        }
        fn run_started(&self, service: &str) {
            self.0.lock().unwrap().push(format!("started:{service}"));
        }
        fn run_item(&self, service: &str, item: &Item) {
            self.0
                .lock()
                .unwrap()
                .push(format!("item:{service}:{}:{}", item.id, item.key));
        }
        fn run_named(&self, service: &str, run: &str) {
            self.0
                .lock()
                .unwrap()
                .push(format!("named:{service}:{run}"));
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
        fn run_parked(&self, service: &str, elapsed: Duration) {
            self.0
                .lock()
                .unwrap()
                .push(format!("parked:{service}:{}", elapsed.as_millis()));
        }
        fn run_stopped(&self, service: &str, _elapsed: Duration) {
            self.0
                .lock()
                .unwrap()
                .push(format!("run_stopped:{service}"));
        }
        fn agent_finished(
            &self,
            service: &str,
            turns: Option<u32>,
            tokens: Option<u64>,
            cost: Option<f64>,
        ) {
            self.0.lock().unwrap().push(format!(
                "agent_finished:{service}:{turns:?}:{tokens:?}:{cost:?}"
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
        fn machine(&self, service: &str) -> Option<String> {
            self.0.lock().unwrap().push(format!("machine:{service}"));
            Some("orbit".to_owned())
        }
        fn draining(&self) {
            self.0.lock().unwrap().push("draining".to_owned());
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
        fn run_queue_waiting(&self, service: &str, queue: &str) {
            self.0
                .lock()
                .unwrap()
                .push(format!("run_queued:{service}:{queue}"));
        }
        fn run_queue_entered(&self, service: &str) {
            self.0
                .lock()
                .unwrap()
                .push(format!("run_queue_entered:{service}"));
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
        let handle = ReportHandle::new(Arc::<Recorder>::clone(&rec), "svc");
        handle.service_armed();
        handle.service_paused(true);
        handle.service_stopping();
        handle.restart_after_run();
        handle.run_started();
        handle.run_item(&Item::new("ENG-1718", "linear:ENG-1718"));
        handle.step_entered("in_worktree");
        handle.run_named("260722-141802-card-IZBI0GeQ-1");
        handle.run_ok(Duration::from_millis(29));
        handle.run_failed("boom", Duration::from_millis(7));
        handle.run_parked(Duration::from_millis(11));
        handle.run_stopped(Duration::from_millis(13));
        handle.agent_finished(Some(3), Some(20_078), Some(0.05));
        handle.service_error("board unreachable");
        handle.service_abandoned("force-stopped; thread abandoned");
        handle.next_run(Some(Duration::from_millis(1800)));
        handle.next_run(None);
        handle.queue_waiting("ops.heavy");
        handle.queue_waiting_to_poll("ops.heavy");
        handle.run_queue_waiting("ops.重い");
        handle.run_queue_entered();
        handle.check_started();
        handle.check_finished();
        assert_eq!(
            *rec.0.lock().unwrap(),
            vec![
                "armed:svc",
                "paused:svc:true",
                "stopping:svc",
                "restart_after_run:svc",
                "started:svc",
                // The claimed item forwards whole, its id and its key.
                "item:svc:ENG-1718:linear:ENG-1718",
                "step:svc:in_worktree",
                // The run's id forwards whole, the run dir's name.
                "named:svc:260722-141802-card-IZBI0GeQ-1",
                // The engine-measured `elapsed` forwards verbatim through the handle.
                "ok:svc:29",
                "failed:svc:boom:7",
                // A parked run forwards its own event and span.
                "parked:svc:11",
                // A stopped run forwards its own event.
                "run_stopped:svc",
                // The per-run usage forwards verbatim through the handle.
                "agent_finished:svc:Some(3):Some(20078):Some(0.05)",
                "service_error:svc:board unreachable",
                "abandoned:svc:force-stopped; thread abandoned",
                // The next-run countdown forwards through the handle, `Some` and `None`.
                "next_run:svc:Some(1800)",
                "next_run:svc:None",
                // The lane forwards verbatim, with the bound service stamped onto it.
                "queued:svc:ops.heavy",
                // The pre-poll wait forwards too, and `Recorder` takes the default, which
                // draws it as the plain wait.
                "queued:svc:ops.heavy",
                // A mid-run block's wait forwards its lane, and its close carries none.
                "run_queued:svc:ops.重い",
                "run_queue_entered:svc",
                // The check pair carries no lane — only the bound service, on both edges.
                "checking:svc",
                "check_done:svc",
            ],
        );
    }

    #[test]
    fn handle_asks_for_the_machine_of_the_bound_service_and_a_noop_one_has_none() {
        let rec = Arc::new(Recorder(Mutex::new(Vec::new())));
        let handle = ReportHandle::new(Arc::<Recorder>::clone(&rec), "develop/builder.1");
        assert_eq!(
            handle.machine().as_deref(),
            Some("orbit"),
            "the reporter's answer comes back through the handle"
        );
        assert_eq!(*rec.0.lock().unwrap(), vec!["machine:develop/builder.1"]);
        assert_eq!(
            ReportHandle::noop().machine(),
            None,
            "a run that reaches no daemon has joined no organization"
        );
    }
}
