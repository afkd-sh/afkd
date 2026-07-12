//! The headless run-loop: supervise the configured services with **no TTY**
//! attached (the server/daemon path), the console counterpart to
//! [`run_interactive`](crate::run_interactive).
//!
//! This is **thin wiring** in the one composition root, mirroring
//! `run_interactive` minus the dashboard: it builds the supervisor through the
//! shared [`build_first`](crate::build_first) path with a `None` sink (so every
//! service's output streams to the console `StdioSink`), runs it on a background
//! thread, and blocks the main thread on a small wake loop until the supervisor
//! drains. No raw mode, no `ratatui`, no PTY — a bare `afkd` on a server.
//!
//! Three signals reach it (via [`SignalListener`]):
//! - **SIGINT / SIGTERM** → a graceful drain (a second forces), so `Ctrl-C` and
//!   `systemctl stop` both wind the supervisor down cleanly.
//! - **SIGHUP** → a cold config reload (ADR-0028), the signal-driven counterpart
//!   to the TUI's `Ctrl-R`: re-read the config, reconcile against the running
//!   set, and apply — add new services, drop removed ones, and drain-and-re-arm
//!   changed running services onto their new recipe.
//!
//! The `afkd_quit_and_restart` step (ADR-0049) drains and exits with
//! [`RESTART_EXIT_CODE`](crate::RESTART_EXIT_CODE) here rather than re-execing in
//! place: headless has no terminal to hand back to, and leaving the re-launch to
//! the process manager (systemd `Restart=on-failure`) is the more robust story.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use afkd_config::{Config, ConfigError};
use afkd_engine::control::{control_channel, ControlSender, ServiceControl};
use afkd_engine::interrupt::SignalSource;
use afkd_engine::report::Reporter;
use afkd_engine::supervisor::{Shutdown, SupervisedService, Supervisor};
use afkd_system::{ChildProcessGroups, SignalListener};

use crate::factories::BuiltinSchema;
use crate::host::SocketHost;
use crate::interactive::{trigger_detail, trigger_label, InterruptInbox};
use crate::proto::ServiceState;
use crate::status::StatusHandle;
use crate::{
    acquire_instance_lock, behaves_the_same, build_first, build_reload, outcome_of, reconcile,
    sandbox_registry, status_file_path, uses_in_sandbox, ConfigOfRecord, FirstBuild, LogFormat,
    Outcome, ReloadBuild,
};

/// What woke the headless main loop: a config reload (SIGHUP) or the supervisor
/// finishing its drain (a shutdown interrupt ran to completion).
enum Wake {
    /// A SIGHUP arrived — re-read and reconcile the config.
    Reload,
    /// The supervisor thread returned; the run is over.
    Done,
}

/// Run the configured services headlessly (no dashboard), returning the exit
/// intent (ADR-0024's console counterpart, restored for the server path).
///
/// Builds the supervisor once through the shared [`build_first`] path (a `None`
/// sink → the console `StdioSink`), runs it on a background thread, and blocks on
/// the wake loop until it drains. A first SIGINT/SIGTERM drains gracefully
/// (`Outcome::Success`); a second forces (`Outcome::Interrupted`, exit 130); the
/// `afkd_quit_and_restart` step exits [`RESTART_EXIT_CODE`](crate::RESTART_EXIT_CODE).
pub fn run_headless(
    config: Config,
    config_path: &Path,
    format: LogFormat,
) -> Result<Outcome, ConfigError> {
    // coverage: Category-A effectful exclusion — this body needs a live supervisor
    // thread (`build_first` + `Supervisor::new` + `thread::spawn`/`join`) and real
    // process signals, so it is not hermetically testable. The liftable logic is in
    // the shared `build_first`/`reconcile`/`outcome_of` seams (unit-tested); the
    // `cli` e2e suite covers the headless run path end-to-end.

    // Single-instance guard (headless daemon hardening, ADR-0058/0059): refuse to
    // start a second supervisor in this afkd home — unattended on a server there is no
    // TUI to reveal the first, two would double-fire every trigger and race the same
    // forge claim, and the per-home status snapshot + claim journal assume one writer.
    // Held for the whole run (the `flock` releases on return, or on a crash).
    let _lock = match acquire_instance_lock() {
        Ok(lock) => lock,
        Err(err) => {
            eprintln!("afkd: {err}");
            return Ok(Outcome::Failure);
        }
    };

    // Install the shutdown (SIGINT/SIGTERM) + reload (SIGHUP) handlers. Without them
    // the run cannot be supervised safely, so refuse rather than run unstoppable.
    let listener = match SignalListener::install() {
        Ok(listener) => Arc::new(listener),
        Err(err) => {
            eprintln!("afkd: cannot install signal handlers ({err}); refusing to run unstoppable");
            return Ok(Outcome::Failure);
        }
    };

    // The interrupt inbox is the supervisor's `SignalSource` (the SAME device the TUI
    // uses): a real SIGINT/SIGTERM forwards into it, and `restart_requested` raises it
    // too — one shutdown mechanism, not several. Forward interrupts on a detached
    // thread (the process outlives it only on exit).
    let inbox = Arc::new(InterruptInbox::new());
    {
        let inbox = Arc::clone(&inbox);
        let listener = Arc::clone(&listener);
        thread::spawn(move || loop {
            listener.next_interrupt();
            inbox.raise();
        });
    }

    // Install the per-home claim journal (ADR-0059) BEFORE building services: the forge
    // trigger factories read it (via `current_claim_journal`) and wire each trigger's
    // claim/release/reap. It snapshots the previous run's leftover claims as crash
    // victims, which each forge trigger releases on the remote at its first poll
    // (release-and-retry). A home-path fault degrades to no journal (no reaping).
    if let Some(path) = crate::claims::journal_path() {
        crate::set_claim_journal(Arc::new(crate::FileClaimJournal::load(path)));
    }

    // The headless reporter tracks the running set (for reload reconciliation) and
    // latches the `afkd_quit_and_restart` request, raising the inbox to drain.
    let reporter = Arc::new(HeadlessReporter::new(Arc::clone(&inbox)));

    // The control seam (ADR-0026): the supervisor owns the receiver; the app (and the
    // reporter, for deferred reload re-arms) holds the sender. Minted **before** the
    // services are built so the control socket — which multiplexes client commands into
    // this same sender — can start first and wrap the reporter passed to `build_first`.
    let (control_sender, control_rx) = control_channel();
    reporter.set_control(control_sender.clone());

    // Start the per-home control socket (ADR-0060 §4): a running daemon always hosts a
    // UDS at `~/.afkd/afkd.sock` that `afkd top` attaches to. Best-effort — a missing
    // home or a failed bind degrades to no socket (observability, not run state), exactly
    // like the status file below. When it starts, `observer` is a broadcasting reporter
    // that fans every engine event out to attached clients while still forwarding to the
    // `HeadlessReporter` (status file + running set + restart latch); it is the one Arc
    // handed to BOTH `build_first` (trigger-origin diagnostics) and `Supervisor` (the
    // fire/lifecycle events), so neither seam bypasses clients. `_socket_host` is kept in
    // scope for the whole run; its `Drop` unlinks the socket after a clean drain.
    // Compute the attach seed app-side from the same helpers `seed_dashboard` uses
    // (ADR-0060 §3): one entry per service in config order carrying its trigger
    // label/detail, sandbox flag, and autostart-aware initial state, so a late
    // client renders a full dashboard without reading the daemon config. The host
    // stays a pure relay — it folds live state onto these entries but never derives
    // any of the config-shaped fields itself.
    let registry = sandbox_registry(&config.sandboxes);
    let seed: Vec<ServiceState> = config
        .services
        .iter()
        .map(|svc| ServiceState {
            name: svc.name.clone(),
            // Mirror `seed_dashboard`: an autostart service seeds `starting` (the
            // coarse label for `Badge::Starting`), a non-autostart one `stopped`.
            state: if svc.autostart { "starting" } else { "stopped" }.to_string(),
            trigger_label: trigger_label(svc),
            trigger_detail: trigger_detail(svc),
            confined: uses_in_sandbox(&config, svc, &registry),
        })
        .collect();
    let base: Arc<dyn Reporter> = Arc::clone(&reporter) as Arc<dyn Reporter>;
    // The reload seam (ADR-0060 §2): a client's `reload` command feeds the SAME
    // coalescing reload channel a SIGHUP does, so a wire reload is indistinguishable
    // downstream from a signal one — it lands on `headless_reload` unchanged. The
    // listener is already installed (above), so the closure just forwards to it.
    let reload_trigger: crate::host::ReloadTrigger = {
        let listener = Arc::clone(&listener);
        Arc::new(move || listener.request_reload())
    };
    // Resolve the optional TCP endpoint from the `bind { … }` block (ADR-0060 §5/§6). A bad
    // `listen` / missing password is `path:line`-stamped and degrades to UDS-only with a
    // warning — the socket is observability plumbing, so a config fault here never aborts the
    // run, and the fail-closed parse means no unauthenticated TCP endpoint is ever exposed.
    let tcp = config.bind.as_ref().and_then(|bind| {
        match crate::host::parse_tcp_endpoint(bind, config_path) {
            Ok(endpoint) => Some(endpoint),
            Err(msg) => {
                eprintln!("afkd: {msg}; afkd top TCP endpoint disabled");
                None
            }
        }
    });
    let (observer, _socket_host) =
        match crate::socket_path()
            .map_err(io::Error::other)
            .and_then(|path| {
                SocketHost::start(&path, control_sender.clone(), reload_trigger, &seed, tcp)
            }) {
            Ok(host) => {
                // Publish the registry as the log-broadcast target BEFORE building services,
                // so the per-service console sinks minted in the build path fan their child
                // lines out to attached clients as `log` frames (ADR-0063). Best-effort: on
                // the `Err` arm below nothing is installed and the tap is a no-op.
                host.install_log_broadcast();
                let observer = host.reporter(Arc::clone(&base));
                (observer, Some(host))
            }
            Err(err) => {
                eprintln!("afkd: control socket unavailable ({err}); afkd top cannot attach");
                (base, None)
            }
        };

    // Build the supervisor once (ADR-0028 keeps both the chokepoint and the services so
    // a reload can reconcile against a recipe map). `None` sink → the console
    // `StdioSink`; the broadcasting reporter is attached so trigger diagnostics and
    // running-set tracking flow (and fan out to clients). Its `?` is defensive: `run_mode`
    // validated + constructed this same config up front, so a construct fault is caught
    // before this is reached.
    let (process_groups, services) =
        match build_first(&config, None, Some(Arc::clone(&observer)), format)? {
            FirstBuild::Ready {
                process_groups,
                services,
            } => (process_groups, services),
            // A declared sandbox cannot be honored on this host: refuse to start rather
            // than run unconfined (ADR-0011 §5 fail-closed).
            FirstBuild::Refused(why) => {
                eprintln!("{why}");
                return Ok(Outcome::Failure);
            }
        };

    // Retain one arm-recipe per service before the services move into the supervisor —
    // the cold-reload config-of-record (ADR-0028).
    let recipes: HashMap<String, SupervisedService> = services
        .iter()
        .map(|svc| (svc.name.clone(), svc.clone()))
        .collect();

    // Attach the per-home status snapshot (ADR-0059), seeded with the service list so
    // `afkd status` can report per-service state from the first event. A home-path fault
    // degrades to no status file rather than failing the run (it is observability, not
    // run state).
    if let Ok(status_path) = status_file_path() {
        let names: Vec<String> = recipes.keys().cloned().collect();
        reporter.set_status(Arc::new(StatusHandle::new(
            status_path,
            config_path,
            &names,
        )));
    }

    let supervisor = Supervisor::new(services)
        .with_reporter(Arc::clone(&observer))
        .with_control(Some(control_rx));
    let signals: Arc<dyn SignalSource + Send + Sync> =
        Arc::clone(&inbox) as Arc<dyn SignalSource + Send + Sync>;
    let groups = Arc::clone(&process_groups);

    // The wake channel: the supervisor thread signals `Done` when it drains, and the
    // reload forwarder signals `Reload` on each SIGHUP. The main thread blocks on it —
    // no polling.
    let (wake_tx, wake_rx) = mpsc::channel::<Wake>();

    // The supervisor blocks on its own thread; its console diagnostics (init/cleanup
    // faults, the graceful-shutdown notice) go straight to stderr — there is no
    // alternate screen to protect headless.
    let handle = {
        let wake = wake_tx.clone();
        thread::spawn(move || {
            let shutdown = supervisor.run(signals, groups.as_ref(), &|message: &str| {
                eprintln!("{message}");
            });
            let _ = wake.send(Wake::Done);
            shutdown
        })
    };

    // The reload forwarder: each SIGHUP wakes the main loop to reconcile. Detached; it
    // parks in `next_reload` and dies with the process.
    {
        let listener = Arc::clone(&listener);
        let wake = wake_tx.clone();
        thread::spawn(move || loop {
            listener.next_reload();
            if wake.send(Wake::Reload).is_err() {
                break; // main loop gone: nothing to wake.
            }
        });
    }

    eprintln!(
        "afkd: supervising {} service(s) - Ctrl-C to stop",
        recipes.len()
    );

    // The last-good config-of-record a reload reconciles against.
    let mut cor = ConfigOfRecord {
        config,
        recipes,
        ..Default::default()
    };

    // Block until the supervisor drains, servicing reloads as they arrive. The loop
    // ends on `Wake::Done` (the drain ran to completion) or a closed channel — anything
    // that is not a reload request.
    while let Ok(Wake::Reload) = wake_rx.recv() {
        headless_reload(
            config_path,
            &process_groups,
            &control_sender,
            &reporter,
            &mut cor,
            format,
        );
    }

    let shutdown = handle.join().unwrap_or(Shutdown::Graceful);

    // The `afkd_quit_and_restart` step (ADR-0049) drained the supervisor and asked to
    // restart. Headless does NOT re-exec in place (no TTY to reattach); it exits with a
    // dedicated code the process manager re-launches on. Otherwise map the drain to its
    // normal graceful/forced outcome.
    if reporter.restart_requested() {
        Ok(Outcome::RestartExit)
    } else {
        Ok(outcome_of(shutdown, None))
    }
}

/// Apply a SIGHUP config reload (ADR-0028), the headless counterpart to the TUI's
/// `Ctrl-R` [`reload_now`](crate::interactive) path — rebuild against the retained
/// chokepoint, reconcile against the running set, and apply. The single
/// keep-last-good path: a parse failure, an unhonorable sandbox, or the
/// confiner-presence refusal all log a notice and touch nothing running.
///
/// On a real change it: inserts each added service (starting it when its resolved
/// `autostart` is true), drains-and-re-arms each changed **running** service onto
/// its new recipe (so the reload actually applies to it — headless has no
/// interactive per-service `r`), reports removed services, and swaps the
/// config-of-record. Every action is narrated to stderr for the operator.
fn headless_reload(
    config_path: &Path,
    process_groups: &Arc<ChildProcessGroups>,
    control: &ControlSender,
    reporter: &Arc<HeadlessReporter>,
    cor: &mut ConfigOfRecord,
    format: LogFormat,
) {
    let build = build_reload(
        config_path,
        process_groups,
        None,
        Some(Arc::clone(reporter) as Arc<dyn Reporter>),
        format,
    );
    match build {
        // A malformed reload: keep last-good, surface the structured fault.
        Err(err) => eprintln!("afkd: reload failed: {err} - previous config still active"),
        // An unhonorable sandbox / confiner-presence refusal: keep last-good.
        Ok(ReloadBuild::Refused(why)) => {
            eprintln!("afkd: {why} - previous config still active")
        }
        Ok(ReloadBuild::Ready {
            config: new,
            services,
        }) => {
            // No-op: the freshly built config *behaves* the same as the config-of-record
            // (a comment, a reflow, or `every 1m` rewritten `every 60s` is not a change),
            // compared span-blind and duration-blind through the same `BuiltinSchema`.
            if behaves_the_same(&new, &cor.config, &BuiltinSchema) {
                eprintln!("afkd: config reloaded - no changes");
                return;
            }
            let recipes: HashMap<String, SupervisedService> = services
                .iter()
                .map(|svc| (svc.name.clone(), svc.clone()))
                .collect();
            let running = reporter.running_snapshot();
            let result = reconcile(cor, &new, &running, &BuiltinSchema);

            // Added: park the new service and, when its resolved `autostart` is true
            // (incl. the default), arm it — matching boot, where `arm_all` honors it.
            for name in &result.added {
                if let Some(recipe) = recipes.get(name) {
                    control.send(ServiceControl::Insert(Box::new(recipe.clone())));
                    if recipe.autostart {
                        control.send(ServiceControl::Start {
                            name: name.clone(),
                            recipe: None,
                        });
                        eprintln!("afkd: reload: added and started service `{name}`");
                    } else {
                        eprintln!("afkd: reload: added service `{name}` (parked; autostart off)");
                    }
                }
            }

            // Changed **running** services (the running subset that drifted, autostart-
            // blind): drain the in-flight fire and re-arm onto the NEW recipe so the
            // reload applies. The re-arm is deferred to the `service_paused(true)` edge the
            // stop emits (the reporter fires the `Start { recipe: Some(new) }` then), the
            // headless analogue of the TUI's stop-edge re-arm.
            for name in &result.stale {
                if let Some(recipe) = recipes.get(name) {
                    reporter.arm_on_stop(name, Box::new(recipe.clone()));
                    control.send(ServiceControl::Stop(name.clone()));
                    eprintln!(
                        "afkd: reload: reloading service `{name}` \
                         (draining in-flight work to adopt changes)"
                    );
                }
            }

            // Removed services: an orphan (removed but still running) keeps running until
            // it stops on its own — afkd will not restart it. A dropped (removed + not
            // running) service's parked entry stays inert (Phase-1 limitation, ADR-0028).
            for name in &result.orphaned {
                eprintln!(
                    "afkd: reload: service `{name}` removed from config; \
                     leaving its running instance (orphan - will not re-arm)"
                );
            }
            for name in &result.dropped {
                eprintln!("afkd: reload: service `{name}` removed from config");
            }

            let changes = result.added.len()
                + result.stale.len()
                + result.orphaned.len()
                + result.dropped.len();
            *cor = ConfigOfRecord {
                config: *new,
                recipes,
                orphan_defs: result.orphan_defs,
            };
            eprintln!("afkd: config reloaded ({changes} change(s) applied)");
        }
    }
}

/// The headless [`Reporter`]: it does not render anything (service output flows to
/// the console `StdioSink`, not through the reporter), but it keeps two pieces of
/// state the run loop needs:
///
/// - the **running set** — updated from arm / pause / crash events — so a SIGHUP
///   reload can reconcile the new config against what is actually running; and
/// - the **restart latch** — set by `afkd_quit_and_restart` (ADR-0049), which also
///   raises the interrupt inbox so the supervisor drains, after which the run loop
///   maps the latch to [`Outcome::RestartExit`].
///
/// It also owns the deferred **re-arm on stop** map: a reload registers a service's
/// new recipe here and stops it; when the stop completes (`service_paused(true)`)
/// the reporter arms it onto that recipe — the headless analogue of the TUI's
/// stop-edge re-arm.
struct HeadlessReporter {
    /// The names of services believed to be running (armed, not since crashed/paused).
    running: Mutex<HashSet<String>>,
    /// Services a reload asked to re-arm onto a new recipe once their stop completes.
    pending_rearm: Mutex<HashMap<String, Box<SupervisedService>>>,
    /// Whether `afkd_quit_and_restart` ran (ADR-0049) — the run loop reads it after drain.
    restart: AtomicBool,
    /// The interrupt inbox the restart request raises to begin the drain.
    inbox: Arc<InterruptInbox>,
    /// The control sender, set once the supervisor is built, so a deferred re-arm can
    /// reach it. `OnceLock` because the reporter is constructed before the sender exists.
    control: OnceLock<ControlSender>,
    /// The per-home status snapshot (ADR-0059), set once the service list is known (so
    /// it can be seeded). `None`-equivalent (unset) if the home could not be resolved —
    /// the run proceeds without a status file rather than faulting.
    status: OnceLock<Arc<StatusHandle>>,
}

impl HeadlessReporter {
    fn new(inbox: Arc<InterruptInbox>) -> Self {
        Self {
            running: Mutex::new(HashSet::new()),
            pending_rearm: Mutex::new(HashMap::new()),
            restart: AtomicBool::new(false),
            inbox,
            control: OnceLock::new(),
            status: OnceLock::new(),
        }
    }

    /// Hand the reporter the control sender once it exists (idempotent; a second set
    /// is ignored).
    fn set_control(&self, control: ControlSender) {
        let _ = self.control.set(control);
    }

    /// Attach the status snapshot once the service list is known (idempotent).
    fn set_status(&self, status: Arc<StatusHandle>) {
        let _ = self.status.set(status);
    }

    /// The status handle, if attached (folds are no-ops before it is set / when absent).
    fn status(&self) -> Option<&Arc<StatusHandle>> {
        self.status.get()
    }

    /// A snapshot of the currently-running service names, for reload reconciliation.
    fn running_snapshot(&self) -> HashSet<String> {
        self.running
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Register a service to be re-armed onto `recipe` when its next stop completes.
    fn arm_on_stop(&self, name: &str, recipe: Box<SupervisedService>) {
        self.pending_rearm
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(name.to_string(), recipe);
    }

    /// Whether `afkd_quit_and_restart` ran during this run.
    fn restart_requested(&self) -> bool {
        self.restart.load(Ordering::Acquire)
    }
}

impl Reporter for HeadlessReporter {
    fn service_armed(&self, service: &str) {
        self.running
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(service.to_string());
        if let Some(status) = self.status() {
            status.armed(service);
        }
    }

    fn service_paused(&self, service: &str, paused: bool) {
        if paused {
            self.running
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(service);
            // A reload that stopped this service to adopt a new recipe re-arms it now, on
            // the stop edge (the headless counterpart of the TUI's stop-edge re-arm).
            let pending = self
                .pending_rearm
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(service);
            if let Some(recipe) = pending {
                if let Some(control) = self.control.get() {
                    control.send(ServiceControl::Start {
                        name: service.to_string(),
                        recipe: Some(recipe),
                    });
                }
            }
        } else {
            self.running
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(service.to_string());
        }
        if let Some(status) = self.status() {
            status.paused(service, paused);
        }
    }

    fn service_stopping(&self, service: &str) {
        if let Some(status) = self.status() {
            status.stopping(service);
        }
    }

    fn fire_started(&self, service: &str) {
        if let Some(status) = self.status() {
            status.fire_started(service);
        }
    }

    fn step_entered(&self, service: &str, breadcrumb: &str) {
        if let Some(status) = self.status() {
            status.step_entered(service, breadcrumb);
        }
    }

    fn fire_ok(&self, service: &str, elapsed: Duration) {
        if let Some(status) = self.status() {
            status.fire_ok(service, elapsed.as_millis() as u64);
        }
    }

    fn fire_failed(&self, service: &str, reason: &str, elapsed: Duration) {
        if let Some(status) = self.status() {
            status.fire_failed(service, reason, elapsed.as_millis() as u64);
        }
    }

    fn agent_finished(
        &self,
        service: &str,
        turns: Option<u32>,
        tokens: Option<u64>,
        cost: Option<f64>,
    ) {
        if let Some(status) = self.status() {
            status.agent_finished(service, turns, tokens, cost);
        }
    }

    fn service_error(&self, service: &str, reason: &str) {
        if let Some(status) = self.status() {
            status.service_error(service, reason);
        }
    }

    fn service_crashed(&self, service: &str, reason: &str) {
        self.running
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(service);
        if let Some(status) = self.status() {
            status.crashed(service, reason);
        }
    }

    fn restart_requested(&self, _service: &str) {
        // Latch the request and raise the inbox so the supervisor drains; the run loop
        // maps the latch to `Outcome::RestartExit` after the drain (ADR-0049, headless).
        self.restart.store(true, Ordering::Release);
        self.inbox.raise();
    }
}
