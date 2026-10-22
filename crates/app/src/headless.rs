//! The headless run-loop: supervise the configured services with **no TTY**
//! attached (the server/daemon path) — the **only** supervised-run backend
//! (ADR-0060 [D3] retired the in-process TUI; the live dashboard is now the
//! separate `afkd top` client).
//!
//! This is **thin wiring** in the one composition root: it builds the supervisor
//! through the shared [`build_first`](crate::build_first) path with a `None` sink
//! (so every service's output streams to the console `StdioSink`), runs it on a
//! background thread, and blocks the main thread on a small wake loop until the
//! supervisor drains. No raw mode, no `ratatui`, no PTY — a bare `afkd` on a server.
//!
//! Three signals reach it (via [`SignalListener`]):
//! - **SIGINT / SIGTERM** → a graceful drain (a second forces), so `Ctrl-C` and
//!   `systemctl stop` both wind the supervisor down cleanly.
//! - **SIGHUP** → a cold config reload (ADR-0028), the signal-driven counterpart
//!   to the dashboard client's `Ctrl+R`: re-read the config, reconcile against the running
//!   set, and apply — add new services, drop removed ones, and **stage** changed
//!   ones: a *running* service is marked stale so the operator adopts the new
//!   recipe with `r` rather than a reload bouncing in-flight work, while a
//!   *non-running* one has nothing to protect and arms from the staged recipe on
//!   its next start.
//!
//! The `afkd_quit` step (ADR-0049) drains the supervisor and exits 0 here — the
//! same clean-shutdown path a `systemctl stop` takes. The re-launch is left to the
//! process manager (systemd `Restart=always`), which relaunches on a clean exit
//! into the freshly-installed binary but leaves an explicit `systemctl stop`
//! stopped.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use afkd_engine::active_runs::ActiveRuns;
use afkd_engine::clock::{Clock, WaitOutcome};
use afkd_engine::control::{control_channel, ControlSender, ServiceControl, QUIT_REFUSAL};
use afkd_engine::interrupt::{Interrupt, SignalSource};
use afkd_engine::queue::QueueRegistry;
use afkd_engine::report::Reporter;
use afkd_engine::sandbox::SandboxPolicy;
use afkd_engine::supervisor::{Shutdown, SupervisedService, Supervisor};
use afkd_engine::sync::{lock, StopToken};
use afkd_lang::{Config, ConfigError, Service, StripSpans};
use afkd_system::hostload::HostLoadSampler;
use afkd_system::{
    ChildProcessGroups, SignalListener, SignalObserver, SystemClock, SystemLogClock,
};

use crate::autoscale::{Autoscale, IDLE_COOL_DOWN};
use crate::companion::{Companions, Limits};
use crate::factories::{companion_specs, BuiltinSchema, ProviderRegistry};
use crate::host::SocketHost;
use crate::plugincall::ProviderSettings;
use crate::proto::{ReloadOutcome, ServiceState};
use crate::reconcile::{behaves_the_same, reconcile, ConfigOfRecord};
use crate::runtimes::DaemonRunTimes;
use crate::status::{StatusHandle, PARKED_STATE};
use crate::{
    build_first, build_reload, sandbox_registry, status_file_path, uses_in_sandbox, DaemonLog,
    FirstBuild, InstanceLock, LogFormat, Outcome, ReloadBuild, DAILY_KIND, FSWATCH_KIND,
    HOURLY_KIND, INTERVAL_KIND, MANUAL_KIND, MONTHLY_KIND, WEBHOOK_KIND,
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
/// `afkd_quit` step drains and exits 0 (`Outcome::Success`) — the process manager
/// owns relaunch.
pub fn run_headless(
    config: Config,
    config_path: &Path,
    format: LogFormat,
    _lock: InstanceLock,
    managed: bool,
) -> Result<Outcome, ConfigError> {
    // coverage: Category-A effectful exclusion — this body needs a live supervisor
    // thread (`build_first` + `Supervisor::new` + `thread::spawn`/`join`) and real
    // process signals, so it is not hermetically testable. The liftable logic is in
    // the shared `build_first`/`reconcile` seams (unit-tested); the
    // `cli` e2e suite covers the headless run path end-to-end.

    // Open the daemon log (ADR-0065): rotate `<state dir>/daemon.log` to `daemon.log.old`
    // and begin a fresh one, honoring `--log-format`. This is afkd's own transcript — start,
    // exit (always), signals, reloads, daemon-level lifecycle, client attach/detach — so a
    // daemon that dies overnight leaves evidence of why. Best-effort: an anchor/file fault
    // degrades to a no-op log (like the status file and socket), never faulting the run.
    // The caller holds the state dir's lock, so this run is the single writer.
    let daemon: Arc<DaemonLog> = Arc::new(
        crate::paths::state_dir().map_or_else(DaemonLog::disabled, |state| {
            DaemonLog::start(&state, format, Arc::new(SystemLogClock::new()))
        }),
    );

    // A panicking daemon must not die silently (ADR-0065): chain the previous hook so the
    // default stderr backtrace is preserved, then record the panic in the daemon log —
    // even a panicking supervisor thread leaves a line. Installed once (single-process
    // daemon), inside this Category-A body.
    {
        let daemon = Arc::clone(&daemon);
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            previous(info);
            daemon.panic(&info.to_string());
        }));
    }

    // Single-instance guard (headless daemon hardening, ADR-0058/0059): the caller
    // acquired the instance lock — refusing a second supervisor in this afkd home —
    // *before* printing the service plan, and handed us the held `_lock`. Two daemons
    // would double-run every trigger and race the same forge claim, and the per-home
    // status snapshot + claim journal assume one writer. The bound `_lock` holds the
    // `flock` for the whole run (it releases on return, or on a crash).

    // Install the shutdown (SIGINT/SIGTERM) + reload (SIGHUP) handlers. Without them
    // the run cannot be supervised safely, so refuse rather than run unstoppable.
    let signal_observer: SignalObserver = {
        let daemon = Arc::clone(&daemon);
        Arc::new(move |name: &'static str| daemon.signal(name))
    };
    let listener = match SignalListener::install_with_observer(signal_observer) {
        Ok(listener) => Arc::new(listener),
        Err(err) => {
            eprintln!("afkd: cannot install signal handlers ({err}); refusing to run unstoppable");
            // Exit, always (ADR-0065): even this early refusal names its reason + code.
            daemon.exit("signal-install-failed", Outcome::Failure.exit_code());
            return Ok(Outcome::Failure);
        }
    };

    // The interrupt inbox is the supervisor's one `SignalSource`: a real SIGINT/SIGTERM
    // forwards into it, and `quit_requested` raises it too — one shutdown mechanism, not
    // several, each interrupt keeping its kind. Forward interrupts on a detached thread
    // (the process outlives it only on exit).
    let inbox = Arc::new(InterruptInbox::new());
    {
        let inbox = Arc::clone(&inbox);
        let listener = Arc::clone(&listener);
        thread::spawn(move || loop {
            inbox.raise(listener.next_interrupt());
        });
    }

    // Install the per-home claim journal (ADR-0059) BEFORE building services: the forge
    // trigger factories read it (via `current_claim_journal`) and wire each trigger's
    // claim/release/reap. It snapshots the previous run's leftover claims as crash
    // victims, which each forge trigger releases on the remote at its first poll
    // (release-and-retry). A home-path fault degrades to no journal (no reaping).
    if let Ok(path) = crate::state_path(crate::paths::CLAIM_JOURNAL_FILENAME) {
        crate::set_claim_journal(Arc::new(crate::FileClaimJournal::load(path)));
    }

    // Install the per-home due journal (`catch_up`) beside it, and for the same reason:
    // the four time-trigger factories read it (via `current_due_journal`) and bind a
    // tracker per opted-in service, so it must exist before the services are built. Load
    // it against the configured service names, which prunes a renamed service's or a
    // retired pool copy's record. A home-path fault degrades to no journal (today's
    // behaviour: nothing restored, nothing recorded).
    if let Ok(path) = crate::state_path(crate::paths::DUE_JOURNAL_FILENAME) {
        let owners: Vec<String> = config.services.iter().map(|s| s.name.clone()).collect();
        crate::set_due_journal(Arc::new(crate::FileDueJournal::load(path, &owners)));
    }

    // The headless reporter tracks the running set (for reload reconciliation) and
    // raises the inbox to drain on an `afkd_quit` request.
    let reporter = Arc::new(HeadlessReporter::new(
        Arc::clone(&inbox),
        Arc::clone(&listener),
        Arc::clone(&daemon),
    ));

    // The control seam (ADR-0026): the supervisor owns the receiver; the app holds the
    // sender. Minted **before** the services are built so the control socket — which
    // multiplexes client commands into this same sender — can start first and wrap the
    // reporter passed to `build_first`.
    let (control_sender, control_rx) = control_channel();

    // Start the per-home control socket (ADR-0060 §4): a running daemon always hosts a
    // UDS at `~/.local/state/afkd/sock` that `afkd top` attaches to. Best-effort — a missing
    // home or a failed bind degrades to no socket (observability, not run state), exactly
    // like the status file below. When it starts, `observer` is a broadcasting reporter
    // that fans every engine event out to attached clients while still forwarding to the
    // `HeadlessReporter` (status file + running set + daemon log); it is the one Arc
    // handed to `build_first` (trigger-origin diagnostics), to `Supervisor` (the
    // run/lifecycle events), and to every `headless_reload` build below, so no seam —
    // and no reload-added service — bypasses clients. `socket_host` is kept in
    // scope for the whole run — a reload broadcasts its outcome through it, and its `Drop`
    // unlinks the socket after a clean drain.
    // Compute the attach seed app-side from `service_state`'s config helpers
    // (ADR-0060 §3): one entry per service in config order carrying its trigger
    // label/detail, sandbox flag, and autostart-aware initial state, so a late
    // client renders a full dashboard without reading the daemon config. The host
    // stays a pure relay — it folds live state onto these entries but never derives
    // any of the config-shaped fields itself.
    //
    // The daemon's one discovery point (ADR-0082): the installed-plugin tier is read
    // **here**, at the process entry — before the seed, which renders a plugin kind's
    // `display_name` and `info_keys` off it — and the resulting registry is carried into
    // the build and into the autoscale mint path below (each reload discovers again,
    // once). Discovery reads manifests and runs nothing, so hoisting it above the socket
    // changes no side effect.
    let providers = ProviderRegistry::installed_strict()?;
    let registry = sandbox_registry(&config.sandboxes);
    let seed: Vec<ServiceState> = config
        .services
        .iter()
        .map(|svc| service_state(&config, svc, &registry, &providers))
        .collect();
    let base: Arc<dyn Reporter> = Arc::clone(&reporter) as Arc<dyn Reporter>;
    // The run's orphan stash (ADR-0028), minted here because it is shared by the two halves
    // that write it: the config-of-record a reload reconciles into, and the broadcasting
    // reporter, which releases a stopped orphan's entry and drops its card on that edge.
    let orphans = Arc::new(crate::reconcile::OrphanStash::default());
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
                daemon.socket_unavailable(&format!("TCP endpoint: {msg}"));
                None
            }
        }
    });
    // The bound socket's path, hoisted out of the match below: it is what every companion
    // is told, and the `None` arm is what makes "no socket, no companions" decidable.
    let mut bound_socket: Option<PathBuf> = None;
    // The default `<state dir>/runs` base, read here so the host stays env-free: the disk a
    // TCP client's on-attach run-tree backfill is served from (ADR-0068 decision 5's remote
    // amendment), the corpus a `Command::Runs` query is answered off (ADR-0079 §2d), and the
    // run times a graceful quit orders the services by (ADR-0026's 2026-10-07 amendment).
    // Deliberately the *same* base the local client's own backfill and `afkd runs` read — a
    // `runs_dir "…"` relocation degrades every one of those paths to "no runs found"
    // identically, rather than making a remote tree richer than a local one.
    let runs_base = crate::paths::state_dir().map(|state| state.join(crate::paths::RUNS_LEAF));
    let (observer, socket_host) =
        match crate::socket_path()
            .map_err(io::Error::other)
            .and_then(|path| {
                SocketHost::start(
                    &path,
                    control_sender.clone(),
                    reload_trigger,
                    &seed,
                    tcp,
                    runs_base.clone(),
                    Some(Arc::clone(&daemon)),
                )
                .map(|host| (host, path))
            }) {
            Ok((host, path)) => {
                // Publish the registry as the log-broadcast target BEFORE building services,
                // so the per-service console sinks minted in the build path fan their child
                // lines out to attached clients as `log` frames (ADR-0063). Best-effort: on
                // the `Err` arm below nothing is installed and the tap is a no-op.
                host.install_log_broadcast();
                daemon.socket_bound(&path);
                bound_socket = Some(path.clone());
                let observer = host.reporter(Arc::clone(&base), Arc::clone(&orphans));
                // An `Arc` because the pool controller holds the host too, for the two card
                // frames a mint and a retire push. It marginally delays the host's `Drop`
                // (the socket unlink) if a reporter `Arc` outlives this local — but the
                // supervisor releases its reporter at `handle.join()`, and the tick thread
                // is joined right after, so the timing is unchanged in practice.
                (observer, Some(Arc::new(host)))
            }
            Err(err) => {
                eprintln!("afkd: control socket unavailable ({err}); afkd top cannot attach");
                daemon.socket_unavailable(&err.to_string());
                (base, None)
            }
        };

    // The `instances auto` pool controller (ADR-0047's `auto` amendment), installed
    // **between** the broadcast host and `build_first`: it decorates `observer`, so it sees
    // every engine event, forwards each untouched, and folds the ones its pools care about.
    // Every seam below — `build_first`, the `Supervisor`, each `headless_reload` build —
    // therefore reports through it, which is what lets a minted copy's own events reach the
    // fold. Installed whether or not this config declares a pool: a reload may add one.
    let autoscale = Autoscale::install(
        Arc::clone(&observer),
        Arc::clone(&reporter),
        control_sender.clone(),
        Arc::clone(&daemon),
        socket_host.clone(),
        Arc::new(SystemClock),
        IDLE_COOL_DOWN,
        Arc::new(config.clone()),
    );
    let observer: Arc<dyn Reporter> = Arc::clone(&autoscale) as Arc<dyn Reporter>;

    // Build the supervisor once (ADR-0028 keeps both the chokepoint and the services so
    // a reload can reconcile against a recipe map). `None` sink → the console
    // `StdioSink`; the broadcasting reporter is attached so trigger diagnostics and
    // running-set tracking flow (and fan out to clients). Its `?` is defensive: `run_mode`
    // validated + constructed this same config up front, so a construct fault is caught
    // before this is reached. `providers` is the one discovery made above the seed.
    let (process_groups, active_runs, queues, provider_settings, services) = match build_first(
        &providers,
        &config,
        None,
        Some(Arc::clone(&observer)),
        format,
    )? {
        FirstBuild::Ready {
            process_groups,
            active_runs,
            queues,
            provider_settings,
            services,
        } => (
            process_groups,
            active_runs,
            queues,
            provider_settings,
            services,
        ),
        // A declared sandbox cannot be honored on this host: refuse to start rather
        // than run unconfined (ADR-0011 §5 fail-closed).
        FirstBuild::Refused(why) => {
            eprintln!("{why}");
            // Exit, always (ADR-0065): a fail-closed refusal names its reason + code.
            daemon.exit("sandbox-refused", Outcome::Failure.exit_code());
            return Ok(Outcome::Failure);
        }
    };

    // The service names, in config order, taken before the services move into the
    // supervisor: the status seed below and the count printed at boot both want them.
    let names: Vec<String> = services.iter().map(|svc| svc.name.clone()).collect();

    // Attach the per-home status snapshot (ADR-0059), seeded with the service list so
    // `afkd status` can report per-service state from the first event. A home-path fault
    // degrades to no status file rather than failing the run (it is observability, not
    // run state).
    //
    // One handle, two receivers — the `set_status` calls below take different types and
    // serve different surfaces: the **reporter** folds every event into the model and writes
    // the file, while the **socket host** answers a remote `afkd @host status` off that same
    // live model over the wire (ADR-0079 §2b). A daemon whose socket never came up simply
    // does not answer the query.
    if let Ok(status_path) = status_file_path() {
        let status = Arc::new(StatusHandle::new(status_path, config_path, &names));
        if let Some(host) = &socket_host {
            host.set_status(Arc::clone(&status));
        }
        reporter.set_status(status);
    }

    // Hand the socket host the same retained lane registry, so an operator's `+`/`-` moves
    // the lane the runs actually wait on and the attach snapshot reads each card's
    // capacity off the live slot rather than off the config (ADR-0060 §2's relay posture:
    // the host is handed the collaborator, it does not go looking for one).
    //
    // …and, beside it, the config file this daemon loaded, so a remote `afkd @host doctor`
    // has something to run its readiness pass against (ADR-0079 §2f). The path, not the built
    // config: the pass re-reads the file, which is what makes it answer for the host and the
    // config as they are *now* rather than as they were at boot.
    if let Some(host) = &socket_host {
        host.set_lanes(Arc::clone(&queues));
        host.set_config_path(config_path);
    }
    // …and the reporter the same registry, so an `afkd_queue` step applies a body-set capacity
    // whether or not a socket ever bound (ADR-0052 §11). Deliberately **outside** the block
    // above: inside it, the step would silently no-op on the UDS-bind failure path, which is
    // exactly the daemon this apply must survive. `set_status` sits unconditionally beside
    // its own host-gated twin for the same reason.
    reporter.set_lanes(Arc::clone(&queues));

    // The companion set (ADR-0082 §1/§7): one child per installed companion (lang-v2
    // §16.1), started **after** the socket is
    // bound — a companion's whole purpose is that socket — and before the supervisor runs.
    // It sits here rather than lower because `attach_build` below moves `providers` into an
    // `Arc`, and this is the last point it is borrowable.
    //
    // **No socket, no companions**: a child told nothing would spin against a path that does
    // not exist, so the degraded daemon says so in its log, by name, and starts none.
    let specs = companion_specs(&providers, &config);
    let companions = match &bound_socket {
        Some(socket) => {
            let companions = Companions::new(socket, &process_groups, &daemon, Limits::from_env());
            for spec in specs.iter().cloned() {
                companions.start(spec);
            }
            Some(Arc::new(companions))
        }
        None => {
            for spec in &specs {
                daemon.companion(
                    &spec.name,
                    "not started",
                    Some("the control socket is unavailable"),
                );
            }
            None
        }
    };

    // Hand the controller the retained build handles: a mint builds its copy against the
    // same chokepoint, active-run registry, queue lanes and provider settings every
    // configured service holds.
    autoscale.attach_build(
        // The registry the boot build discovered, shared with the mint path so a scale-up
        // does no filesystem work (ADR-0082).
        Arc::new(providers),
        Arc::clone(&process_groups),
        Arc::clone(&active_runs),
        Arc::clone(&queues),
        Arc::clone(&provider_settings),
        format,
    );

    let supervisor = Supervisor::new(services)
        .with_reporter(Arc::clone(&observer))
        .with_control(Some(control_rx))
        // Hand the Supervisor the SAME active-run registry every built service writes
        // (minted by `build_first`), so its Force arm resolves a wedged service's in-flight
        // run token and SIGKILLs the child group through the shared chokepoint (ADR-0026).
        .with_active_runs(Arc::clone(&active_runs))
        // …and the SAME due journal the trigger factories bound their trackers to, so the
        // stop edge forgets the record of a service afkd parked itself (`catch_up`).
        .with_due_journal(crate::current_due_journal())
        // …and the run times a graceful quit orders the services by (ADR-0026's
        // 2026-10-07 amendment): the run corpus `afkd runs` reads, under the same default
        // `<state dir>/runs` base the socket host serves from, and the last run time the
        // status model holds.
        .with_run_times(Arc::new(DaemonRunTimes::new(
            runs_base,
            Arc::clone(&reporter),
        )));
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

    // The pool controller's tick (ADR-0047): one decision per pool per second. It owns a
    // `StopToken` this function flips right after the supervisor drains, so no tick can
    // outlive the run or race the status file's exit stamp.
    let autoscale_stop = StopToken::new();
    let autoscale_tick = {
        let autoscale = Arc::clone(&autoscale);
        let stop = autoscale_stop.clone();
        thread::spawn(move || autoscale.run_ticks(&stop))
    };

    // The host-load sampler (ADR-0080): one `/proc` reading per second, broadcast to every
    // attached `afkd top`. Owned exactly like the pool tick — a `StopToken` this function
    // flips right after the supervisor drains, joined beside it — and spawned **only** when
    // the socket host bound, since with no wire there is nobody to tell. It broadcasts
    // unconditionally, so every attached client (including the scripted `afkd stop` /
    // `afkd status` ones, which skip unknown frames through their own catch-alls) sees load
    // frames interleaved with its own traffic.
    let hostload_stop = StopToken::new();
    let hostload_tick = socket_host.as_ref().map(|host| {
        let host = Arc::clone(host);
        let stop = hostload_stop.clone();
        thread::spawn(move || sample_host_load_until(&host, &SystemClock, &stop))
    });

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

    // The companion count joins the banner only when there is one, so a daemon running none
    // prints the byte-identical line `docs/cli.md` and `docs/getting-started.md` reproduce.
    match specs.len() {
        0 => eprintln!(
            "afkd: supervising {} service(s) - Ctrl-C to stop",
            names.len()
        ),
        companions => eprintln!(
            "afkd: supervising {} service(s), {companions} companion(s) - Ctrl-C to stop",
            names.len()
        ),
    }

    // Record the start in the daemon log (ADR-0065): version, pid, config path, then what
    // loaded — which services armed at boot (autostart on) and which stayed parked. The
    // armed/parked split reads the same `autostart` seed the attach snapshot's
    // `service_state` does, so the log names exactly what `afkd top` would show.
    daemon.started(env!("CARGO_PKG_VERSION"), std::process::id(), config_path);
    let armed: Vec<&str> = config
        .services
        .iter()
        .filter(|s| s.autostart)
        .map(|s| s.name.as_str())
        .collect();
    let parked: Vec<&str> = config
        .services
        .iter()
        .filter(|s| !s.autostart)
        .map(|s| s.name.as_str())
        .collect();
    daemon.loaded(&armed, &parked);

    // The last-good config-of-record a reload reconciles against.
    let mut cor = ConfigOfRecord {
        config,
        orphan_defs: orphans,
    };

    // Block until the supervisor drains, servicing reloads as they arrive. The loop
    // ends on `Wake::Done` (the drain ran to completion) or a closed channel — anything
    // that is not a reload request.
    while matches!(wake_rx.recv(), Ok(Wake::Reload)) {
        headless_reload(
            config_path,
            &process_groups,
            &active_runs,
            &queues,
            &provider_settings,
            &control_sender,
            &reporter,
            &observer,
            &mut cor,
            format,
            socket_host.as_deref(),
            &daemon,
            &autoscale,
            companions.as_deref(),
        );
    }

    let shutdown = handle.join().unwrap_or(Shutdown::Graceful);

    // Every companion goes down with the daemon, on every path out of this function from the
    // start above onward — a clean drain, a signal, a fault. The two early
    // `return Ok(Outcome::Failure)` arms are both *above* the start, and `Drop` covers an
    // unwind, so nothing reaches process exit still running a child.
    if let Some(companions) = &companions {
        companions.stop_all();
    }

    // Wind the pool controller down before anything else touches the run's state: the
    // supervisor has drained, so a tick from here could only ever send a control into a
    // closed channel.
    autoscale_stop.stop();
    let _ = autoscale_tick.join();
    // …and the host-load sampler with it: it holds an `Arc<SocketHost>`, and a tick from
    // here could only broadcast to clients the host is about to drop.
    hostload_stop.stop();
    if let Some(handle) = hostload_tick {
        let _ = handle.join();
    }

    // Stamp the exit into the status snapshot before the handle drops (ADR-0059). The
    // file outlives the daemon by design (`afkd status` crosses it against the run-lock
    // to report "not running"), so a raw read of a dead daemon's file otherwise lies —
    // services frozen mid-state with a live-looking pid. A clean shutdown records
    // `exited_ms` + reason so the file is self-describing; a crash (SIGKILL/panic) never
    // reaches this line and writes nothing, and the lock cross-check stays the backstop.
    //
    // Whether the drain was raised by `afkd_quit` (ADR-0049), a SIGINT/SIGTERM, or a
    // `systemctl stop`, it maps through the same graceful/forced outcome: `afkd_quit`
    // exits 0 (Graceful → Success), and the process manager (`Restart=always`) owns
    // the relaunch into the freshly-installed binary.
    let (reason, outcome) = match shutdown {
        Shutdown::Graceful => ("graceful", Outcome::Success),
        Shutdown::Forced => ("forced", Outcome::Interrupted),
    };
    reporter.mark_exited(reason);

    // Empty-cgroup guarantee (ADR-0058): strictly AFTER `handle.join()` — every drain
    // is complete and every run's process group already reaped — a `--managed` daemon
    // SIGKILLs any straggler pinned in its own cgroup (a leaked e2e test daemon, a tool
    // orphaned by a watchdog) so systemd relaunches the self-update within `RestartSec`
    // instead of stalling `TimeoutStopSec` waiting for the cgroup to empty. The sweep is
    // inert unless the systemd unit launched us with `--managed`, so a dev / test /
    // manual run never touches a sibling process; it is the daemon's final act, once,
    // and can never race in-flight work. Swept pids are logged so a leak is visible.
    for pid in afkd_system::cgroup::sweep_own_cgroup(managed) {
        daemon.swept(pid);
    }

    // The exit, always and above all (ADR-0065): the last line names the reason and the
    // exit code, so a daemon that wound down never leaves nothing behind. (A SIGKILL /
    // panic-abort never reaches here — the panic hook covers the latter, the lock/status
    // cross-check the former.)
    daemon.exit(reason, outcome.exit_code());
    Ok(outcome)
}

/// How often the daemon samples its host's load (ADR-0080), and therefore how often the
/// `afkd top` load strip advances. One second — deliberately the shell's own
/// `HEARTBEAT_CADENCE`, and the same tick the pool controller runs at: every `now`-fed cell
/// on the board (elapsed, ages, countdowns) already moves on that beat, so a load number
/// ticking on some other clock would be the one thing on screen out of step.
const SAMPLE_TICK: Duration = Duration::from_secs(1);

/// Sample the daemon's host once per [`SAMPLE_TICK`] and broadcast each reading, until
/// `stop` is flipped (ADR-0080).
///
/// Primes the sampler's counters before the first wait, so the first *broadcast* reading is
/// a real one-second delta rather than an average over the daemon's whole uptime. It samples
/// on **every** tick regardless of who is attached — the delta after a quiet stretch must
/// still be "now", not a multi-hour average — and the broadcast itself is a no-op when no
/// client is watching. A read or parse fault yields no sample and therefore no frame, which
/// the client renders as the same blank strip it shows before the first tick.
///
/// The `clock` is the interruptible [`Clock::wait`] seam the pool controller waits on, so the
/// thread returns promptly on the stop edge instead of sleeping out its second. Named (not an
/// inline closure) so a test can drive the loop with a flipped token and no thread, exactly as
/// `Autoscale::run_ticks` is.
fn sample_host_load_until(host: &SocketHost, clock: &dyn Clock, stop: &StopToken) {
    let mut sampler = HostLoadSampler::default();
    let _ = sampler.sample(); // prime the counters; the priming pass has no delta to report
    while clock.wait(SAMPLE_TICK, stop) == WaitOutcome::Elapsed {
        if let Some(load) = sampler.sample() {
            host.broadcast_host_load(load);
        }
    }
}

/// Apply a config reload (ADR-0028) — the run-path reconcile a SIGHUP or an `afkd top`
/// wire `reload` both land on (the counterpart to the dashboard's `Ctrl+R`): rebuild
/// against the retained chokepoint, reconcile against the running set, and apply. The single
/// keep-last-good path: a parse failure, an unhonorable sandbox, or the
/// confiner-presence refusal all log a notice and touch nothing running.
///
/// On a real change it: inserts each added service **parked** (never armed — `autostart` is
/// boot's to read), stages the new recipe onto each changed service — a **running** one
/// keeps running on its old recipe until an `r`/restart re-arms from the staged spec, a
/// **non-running** one is armed from it by its next `Start` — reports removed services, and
/// swaps the config-of-record. Every action is narrated to stderr for the operator.
// One collaborator per concern (chokepoint, control, reporter, observer, config-of-record,
// format, client host, daemon log, pool controller, companion set, provider settings) — a
// wiring seam, not a data clump worth a struct.
#[allow(clippy::too_many_arguments)]
fn headless_reload(
    config_path: &Path,
    process_groups: &Arc<ChildProcessGroups>,
    active_runs: &Arc<ActiveRuns>,
    queues: &Arc<QueueRegistry>,
    provider_settings: &Arc<ProviderSettings>,
    control: &ControlSender,
    reporter: &Arc<HeadlessReporter>,
    observer: &Arc<dyn Reporter>,
    cor: &mut ConfigOfRecord,
    format: LogFormat,
    host: Option<&SocketHost>,
    daemon: &Arc<DaemonLog>,
    autoscale: &Arc<Autoscale>,
    companions: Option<&Companions>,
) {
    // Bind the SAME Arc `build_first` was handed at boot, not the bare `HeadlessReporter`:
    // the reporter passed here becomes each built service's `ReportHandle`, and that is what
    // its trigger reports the countdown and its own diagnostics through. Handing the bare
    // reporter would fan those out to nobody, leaving a reload-added service's `Next Run`
    // permanently blank on an attached client while its supervisor-origin events arrive.
    // Narrate one outcome to stderr (the operator's log), record it in the daemon log
    // (ADR-0065 — every reload outcome lands there), and, when a client is attached, flash
    // the same finished text in its footer (ADR-0060): the `afkd: ` prefix is a stderr log
    // convention, so the wire message drops it. The `outcome` rides along the wire beside
    // the prose: it is the only thing a scripted `afkd reload` can read, and each arm below
    // knows its own — the two failures keep the previous config, the no-op fast path is as
    // live as an apply. So do the config's warnings: the no-op fast path carries them for
    // `afkd reload` to print, the failures none.
    let narrate = |outcome: ReloadOutcome, msg: String, warnings: Vec<String>| {
        eprintln!("afkd: {msg}");
        daemon.reload(&msg);
        if let Some(host) = host {
            host.broadcast_reload(outcome, msg, warnings);
        }
    };
    // A per-service reconcile detail line: to stderr for the operator and to the daemon
    // log (so "what changed / what reconciled" is recoverable), but never to a client
    // footer — the applied arm broadcasts the rich verdict result instead.
    let log_detail = |msg: &str| {
        eprintln!("afkd: reload: {msg}");
        daemon.reload(msg);
    };
    // A quitting daemon reconciles nothing: the restart reads the config anyway, and a
    // service a reload added or restaged mid-quit would belong to no quit stage (ADR-0026's
    // 2026-10-07 amendment). The wire `reload` is refused at the host and `daemon.reload()`
    // at the reporter, each to its caller; what reaches here is a SIGHUP or a reload
    // queued just before the drain edge, which has no caller to answer — the operator's
    // log, the daemon log and the client broadcast carry it.
    if reporter.is_quitting() {
        return narrate(
            ReloadOutcome::Failed,
            format!("reload refused: {QUIT_REFUSAL}"),
            Vec::new(),
        );
    }
    // The reload's own plugin discovery (ADR-0082 §9: at load and at reload only), walked
    // **once** and shared with the build and the drift check below, so a reload does not
    // stat the plugins root more than once. A manifest fault takes the
    // exact branch a `ConfigError` from the config file takes — refused, last-good kept —
    // so a mistyped manifest cannot tear down a healthy graph.
    let providers = match ProviderRegistry::installed_strict() {
        Ok(providers) => providers,
        Err(err) => {
            return narrate(
                ReloadOutcome::Failed,
                format!("Reload failed · {err} · previous config still active"),
                Vec::new(),
            );
        }
    };
    // The duration keys the two `behaves_the_same`/`reconcile` reads canonicalize by: the
    // compiled-in kinds'. A plugin kind's settings are typed by the checker, so a
    // respelled duration lowers identically and needs no table.
    let schema = BuiltinSchema;
    let build = build_reload(
        &providers,
        config_path,
        process_groups,
        active_runs,
        queues,
        provider_settings,
        None,
        Some(Arc::clone(observer)),
        format,
    );
    match build {
        // A malformed reload: keep last-good, surface the structured fault.
        Err(err) => narrate(
            ReloadOutcome::Failed,
            format!("Reload failed · {err} · previous config still active"),
            Vec::new(),
        ),
        // An unhonorable sandbox / confiner-presence refusal: keep last-good.
        Ok(ReloadBuild::Refused(why)) => narrate(
            ReloadOutcome::Failed,
            format!("{why} · previous config still active"),
            Vec::new(),
        ),
        Ok(ReloadBuild::Ready {
            config: new,
            services,
            warnings,
        }) => {
            // The warnings cross the wire as their finished Display lines: the config layer
            // carries no serde, and that line is already the canonical one-line form.
            let warnings: Vec<String> = warnings.iter().map(ToString::to_string).collect();
            // Put every declared lane back to its declared capacity — **above** the
            // no-op fast path below, so a reload that produced a config re-asserts the
            // capacities whether or not any service changed. That is the whole invariant:
            // only the two keep-last-good arms (a build fault, a confiner refusal) leave
            // the live lanes alone.
            //
            // It has to sit here rather than inside the fast-path `if`, because the two
            // predicates compare two *config documents* and know nothing about the live
            // registry: an operator's runtime `+` leaves the file untouched, so the
            // reload that is meant to undo it is exactly the one that behaves and renders
            // identically. It stays out of `build_reload` for the original reason — a
            // build may be refused, or fail to load, and neither may move a live lane.
            let lanes = reassert_lanes(queues, &new.queues, host, log_detail);

            // No-op: this reload changes nothing *for anyone*, which is two questions, not
            // one. Does the config still **behave** the same — a comment or a reflow, judged
            // span-blind and duration-blind through the built-in schema — **and** does
            // every card still **render** the same? The two come apart precisely where the
            // behavioural projection is blind: `StripSpans` zeroes `icon`, and the schema
            // canonicalizes `every 1m` written `every 60s`. Both are the same instruction to
            // the engine and a different cell on the dashboard, so they fall through to the
            // applied arm — where reconcile still finds no drift, nothing is restaged and
            // nothing is marked stale, but the config-of-record swaps and the fresh cards
            // reach the clients. `&&` short-circuits, so the second pass only runs on a
            // config that already behaves the same, on a path a human just triggered.
            if behaves_the_same(&new, &cor.config, &schema)
                && wire_drift(&cor.config, &new, &[], &providers).is_empty()
            {
                // All-zero verdicts *is* the honest summary of a reload nobody can see;
                // route it through `reload_summary` so the no-op wording is owned in one
                // place and can't drift from the applied arm's. `Applied`, for all that
                // nothing was swapped: the operator asked whether the config on disk is
                // what the daemon runs, and here it demonstrably is — this arm is reached
                // precisely because the two behave and render identically.
                narrate(
                    ReloadOutcome::Applied,
                    reload_summary(0, 0, 0, 0, 0, lanes, false),
                    warnings,
                );
                return;
            }
            let recipes: HashMap<String, SupervisedService> = services
                .iter()
                .map(|svc| (svc.name.clone(), svc.clone()))
                .collect();
            let running = reporter.running_snapshot();
            let result = reconcile(cor, &new, &running, &schema);

            // The one process-global a reload cannot apply: the socket host bound its
            // endpoint at startup and owns the accept loop plus every attached session, so
            // re-binding it under live clients is a lifecycle change, not a field update
            // (ADR-0028 amendment). Say so rather than change nothing silently — before the
            // per-service details, because it is about the daemon, not about a service.
            //
            // The drift is read **span-blind** — a block that only moved down a line is not
            // a change, exactly as an `EffectiveDef` compares — and over the whole block, not
            // its keys: `BindSetting.settings` is a vendor-blind `SettingsTree` the core
            // interprets no key of (ADR-0060), so reading `listen`/`password` here would
            // duplicate `host::parse_tcp_endpoint`'s schema in a second place for a strictly
            // narrower notice. A changed `listen`, a changed, removed or `none`-flipped
            // `password`, and the block appearing or disappearing all read the same.
            if cor.config.bind.clone().stripped() != new.bind.clone().stripped() {
                log_detail(BIND_RESTART_NOTICE);
            }

            // The companion set, reconciled to the new config: an install that arrived
            // starts a child, one that left stops its child, and one whose settings changed
            // **by value** restarts it. Deliberately not ADR-0028's restart-to-adopt
            // exception — that rule protects a running service's in-flight work, and a
            // companion has none.
            if let Some(companions) = companions {
                let moved = companions.reconcile(companion_specs(&providers, &new));
                for name in &moved.started {
                    log_detail(&format!("companion `{name}` started"));
                }
                for name in &moved.stopped {
                    log_detail(&format!(
                        "companion `{name}` stopped (no longer configured)"
                    ));
                }
                for name in &moved.restarted {
                    log_detail(&format!("companion `{name}` restarted (settings changed)"));
                }
            }
            // The providers' settings files, swapped into the one table every per-call
            // child reads, outside the companion block: a socket-less daemon still makes
            // calls. Nothing is restaged or marked stale — a call's child holds no state,
            // so the next call simply reads the new file, whichever service makes it.
            let table = crate::factories::provider_settings(&providers, &new);
            for name in provider_settings.apply(table) {
                log_detail(&format!(
                    "provider `{name}` settings changed (its next call reads them)"
                ));
            }

            // Added: insert the new service and park it — the `Insert` alone is the add,
            // never a `Start`. A hot reload is not boot: `autostart` is initial-state-only
            // (ADR-0043), read once by `arm_all`, and the `added` verdict's own doc states
            // the outcome as "inserted as Stopped". Arming here made a rename — a remove
            // plus an add, all reconcile can see — run the service twice: the orphan on its
            // stashed recipe beside a fresh instance under a name the config no longer
            // mentions. The operator arms the add with the same gesture a stale service
            // takes.
            for name in &result.added {
                if let Some(recipe) = recipes.get(name) {
                    control.send(ServiceControl::Insert(Box::new(recipe.clone())));
                    // Seed the status snapshot parked, so `afkd status` lists the add at
                    // once — the parked `Insert` emits no reporter event to seed it lazily.
                    reporter.seed_status(name);
                    log_detail(&format!("added service `{name}` (parked; start to arm)"));
                }
            }

            // Changed **running** services (the running subset that drifted, autostart-
            // blind): a cold reload never bounces a running instance (ADR-0028). Stage the
            // NEW recipe onto the running service and mark it stale — it keeps running on its
            // old recipe until the operator's next `r`/restart re-arms from the staged spec.
            // No `Stop`, no auto-`Start`; adoption is the operator's call.
            for name in &result.stale {
                if let Some(recipe) = recipes.get(name) {
                    control.send(ServiceControl::Restage {
                        name: name.clone(),
                        recipe: Box::new(recipe.clone()),
                    });
                    // A **force-abandoned** service is running in the only sense reconcile
                    // can see (its leaked thread is alive), but `restart to adopt` is advice
                    // it cannot take: a poisoned entry refuses every re-arm until that thread
                    // finishes. Say what actually adopts the staged recipe instead — the
                    // staging itself is unchanged either way.
                    log_detail(&if reporter.is_poisoned(name) {
                        format!(
                            "Service `{name}` config changed; staged, but the service is \
                             force-abandoned — it adopts the new config once its thread finishes"
                        )
                    } else {
                        format!("Service `{name}` config changed; staged (restart to adopt)")
                    });
                }
            }

            // Changed **non-running** services — the other half of `changed`. Nothing is
            // live to protect here, so staging *is* adoption: the next `Start` arms from
            // the spec `Restage` just wrote, and the service runs its new recipe without
            // an operator gesture. Without this arm the parked entry keeps its boot-time
            // spec until the daemon restarts, however many reloads pass.
            //
            // Keyed on the run state, not on `changed - stale`: an autostart-only flip on
            // a **running** service is `changed` but never `stale`, and it must stay on the
            // running path. And a parked `autostart true` service is *not* started here —
            // a reload is not a start trigger; boot's `arm_all` is a different moment.
            // Nothing on this path starts: an `added` service is inserted parked too.
            for name in &result.changed {
                if running.contains(name) {
                    continue;
                }
                if let Some(recipe) = recipes.get(name) {
                    control.send(ServiceControl::Restage {
                        name: name.clone(),
                        recipe: Box::new(recipe.clone()),
                    });
                    log_detail(&format!(
                        "Service `{name}` config changed; applied (takes effect on next start)"
                    ));
                }
            }

            // The surviving services whose **card** drifted, read while `cor.config` is
            // still the OLD config (it moves into the config-of-record below). Hoisted here
            // rather than beside the broadcast because the ones the reconcile verdict does
            // *not* name earn a detail line of their own, and it belongs with the other
            // per-service details.
            let wire_changed = wire_drift(&cor.config, &new, &result.added, &providers);
            for svc in &wire_changed {
                if result.changed.contains(&svc.name) {
                    continue;
                }
                // No `Restage`: nothing about the running or parked recipe is wrong. The
                // engine's `SupervisedService` carries no icon and no rendered cadence at
                // all, so the new card is the whole of what changed — hence "applied", with
                // no restart to ask for and no 🕸️ to raise.
                log_detail(&format!(
                    "Service `{}` display changed; applied (no restart needed)",
                    svc.name
                ));
            }

            // Removed services: an orphan (removed but still running) keeps running until
            // it stops on its own — afkd will not restart it. A dropped (removed + not
            // running) service's parked entry stays inert (Phase-1 limitation, ADR-0028).
            for name in &result.orphaned {
                log_detail(&format!(
                    "service `{name}` removed from config; \
                     leaving its running instance (orphan - will not re-arm)"
                ));
            }
            for name in &result.dropped {
                reporter.drop_status(name);
                log_detail(&format!("service `{name}` removed from config"));
            }

            // Built *before* `*new` moves into the config-of-record.
            let added_registry = sandbox_registry(&new.sandboxes);
            let added = added_service_states(&new, &result.added, &added_registry, &providers);
            let orphaned = result.orphaned.clone();
            let adopted = result.adopted.clone();
            let dropped = result.dropped.clone();
            let stale = result.stale.clone();
            // What the operator can *see* changed: the definition drifts the reconcile
            // named, unioned with the ones only the card shows (a recolour, a respelled
            // cadence). A name in both is counted once; `stale ⊆ result.changed`, so it
            // stays a subset of this.
            let changed_count = result
                .changed
                .iter()
                .map(String::as_str)
                .chain(wire_changed.iter().map(|svc| svc.name.as_str()))
                .collect::<HashSet<_>>()
                .len();
            let msg = reload_summary(
                result.added.len(),
                changed_count,
                result.dropped.len(),
                result.orphaned.len(),
                result.adopted.len(),
                lanes,
                true,
            );
            // Hand the pool controller the new config and the verdict **before** the
            // config-of-record moves: it keeps a pool whose base survived unchanged,
            // drains one whose base changed or left the config, and forgets one whose
            // service stopped being `auto`.
            autoscale.on_reload(&new, &result, &running);
            // The post-reload config order, read off `new.services` (the same *before the
            // move* constraint the `added` build above respects), so a reload-added service
            // lands at its config position on the client instead of appended (ADR-0066).
            // The daemon is the one place that knows this order; the client applies it.
            // A live `instances auto` copy appears in no config, so an order read off
            // `new.services` alone ranks it last (`config_order_rank` scores an unnamed
            // service `usize::MAX`) — and one unrelated reload would sweep the whole pool
            // to the bottom of every dashboard and of the daemon's own attach registry.
            // Splice each ephemeral in directly after its base instead, through the same
            // helper the mint's card frame uses — read **after** the hand-off, so a pool
            // the reload just forgot (`auto` → `instances N`) splices nothing and its
            // copies are named once, by the config that now declares them.
            let order: Vec<String> = autoscale.live_order(&new);
            // Field-wise, never a whole-struct swap: the stash is the `Arc` half the
            // reporter also holds, so replacing it would detach the stop-edge drop from the
            // map a reload writes.
            cor.config = *new;
            cor.orphan_defs.install(result.orphan_defs);
            // The applied arm broadcasts the rich reload result (verdicts carried) rather
            // than the message-only `narrate`, so the client renders the reconcile outcome —
            // 🪦 for an orphan, a full card for an added service — not just a footer flash.
            // (A double flash is avoided: this arm does not call `narrate`.)
            eprintln!("afkd: {msg}");
            daemon.reload(&msg);
            if let Some(host) = host {
                host.broadcast_reload_result(
                    msg,
                    added,
                    wire_changed,
                    orphaned,
                    adopted,
                    dropped,
                    stale,
                    order,
                    warnings,
                );
            }
        }
    }
}

/// Write every declared lane's `capacity` back onto the live registry, and tell the
/// operator (and every attached client) about each lane that actually moved.
///
/// This is what makes "a reload puts the declared capacity back" true of a lane an
/// operator widened at runtime with `+`: the change lives only in the daemon's memory, so the
/// config file it is reloaded from is unchanged and *no* config-vs-config predicate can see
/// the divergence. The write itself stays in the engine ([`QueueRegistry::apply_capacity`],
/// which owns the widen/narrow semantics); this only brackets it with a before/after read.
///
/// **Only the lanes that moved** are narrated and broadcast. Every client flashes on receipt
/// of a lane frame, so stamping every declared lane would flash N lines beside the verdict on
/// each routine reload; and a lane no service has minted a slot for yet counts as *not*
/// moved — nothing was diverging, and a card for a slot-less lane reads `0` either way.
///
/// Returns how many lanes moved. They are deliberately **not** folded into
/// [`reload_summary`]'s counters — those five are *service* verdicts, and a lane is not a
/// service — but the count rides the verdict as its own trailing clause (`· 1 queue restored
/// to declared capacity`). It has to: the verdict is broadcast in the same millisecond as
/// the lane frames and every client's footer holds one line, so the lane flash is overwritten
/// before anyone reads it, and only the verdict survives. The per-lane `log_detail` lines
/// (stderr + daemon log, where [`BIND_RESTART_NOTICE`] already puts "the reload did a thing
/// the verdicts do not count") still name each lane and its capacities.
fn reassert_lanes(
    queues: &QueueRegistry,
    declared: &[afkd_lang::Queue],
    host: Option<&SocketHost>,
    log_detail: impl Fn(&str),
) -> usize {
    // Read the live capacities *before* the apply: "did this lane move" is then a fact about the
    // registry, not a comparison against the number it is being set to.
    let before: Vec<(&str, usize)> = declared
        .iter()
        .filter_map(|q| Some((q.name.as_str(), queues.existing(&q.name)?.capacity())))
        .collect();
    queues.apply_capacity(declared);
    let mut moved = 0;
    for (name, was) in before {
        let Some(now) = queues.existing(name).map(|slot| slot.capacity()) else {
            continue;
        };
        if now == was {
            continue;
        }
        moved += 1;
        log_detail(&format!(
            "queue `{name}` capacity back to the declared {now} (was {was})"
        ));
        if let Some(host) = host {
            host.broadcast_queue_capacity(name, now as u32);
        }
    }
    moved
}

/// The reload detail line a drifted `bind { … }` block earns: the honest minimum for the
/// one process-global a reload cannot apply. Named once so the daemon log, the operator's
/// stderr and the tests all read the same sentence.
const BIND_RESTART_NOTICE: &str = "`bind` endpoint changed; the daemon keeps the endpoint \
                                   it bound at startup (restart afkd to apply)";

/// Render the one-line reload verdict summary that lands in the daemon log and the
/// `afkd top` footer flash. Names the non-zero verdicts instead of one opaque total, so
/// a pure metadata edit reads `Config reloaded · 1 changed` rather than one opaque count.
/// It speaks the status line's grammar (`docs/tui-style.md` §1, `afkd_tui::Notice`): a
/// subject-first report, `·` as the one separator, no parenthetical and no period.
///
/// The counts fold the reconcile verdicts into operator-legible words: `stale` is the
/// *running* subset of `changed` (`stale ⊆ changed`), so it is not named separately —
/// `changed` is the full drift set already. `changed` counts what the operator can see
/// changed: a **definition** drift (the reconcile verdict) *or* a **card** drift (the
/// reload's [`wire_drift`], which is what a recolour or a respelled cadence rides).
/// `removed` is `dropped` (a removed, not-running service); `orphaned` (removed but still
/// running) stays its own verdict. Verdicts are listed in a fixed order and zero ones are
/// dropped.
///
/// `lanes` is how many declared lanes the reload put back to their declared capacity
/// ([`reassert_lanes`]). It is not a service verdict, so it follows the verdicts as its own
/// clause — `Config reloaded · 2 changed · 1 queue restored to declared capacity` — and
/// stands alone when no service moved: `Config reloaded · 2 queues restored to declared
/// capacity`.
///
/// All-zero splits on `applied`, because "nothing happened" and "nothing happened *to a
/// service*" are different facts. The fast path (`applied: false`) reads `Config reloaded ·
/// no changes`: nothing was even swapped. The applied arm (`applied: true`) reads `Config
/// reloaded · no service changes`: the config-of-record *did* swap — a top-level edit no
/// service's effective definition reaches, a `bind` block, a `top` block — and saying "no
/// changes" there would deny an edit that is now live. This is the single owner of both
/// texts.
fn reload_summary(
    added: usize,
    changed: usize,
    removed: usize,
    orphaned: usize,
    adopted: usize,
    lanes: usize,
    applied: bool,
) -> String {
    let parts: Vec<String> = [
        (added, "added"),
        (changed, "changed"),
        (removed, "removed"),
        (orphaned, "orphaned"),
        (adopted, "adopted"),
    ]
    .into_iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, word)| format!("{n} {word}"))
    .collect();
    let lanes = match lanes {
        0 => None,
        1 => Some("1 queue restored to declared capacity".to_string()),
        n => Some(format!("{n} queues restored to declared capacity")),
    };
    match (parts.is_empty(), lanes) {
        (false, Some(lanes)) => format!("Config reloaded · {} · {lanes}", parts.join(", ")),
        (false, None) => format!("Config reloaded · {}", parts.join(", ")),
        (true, Some(lanes)) => format!("Config reloaded · {lanes}"),
        (true, None) if applied => "Config reloaded · no service changes".to_string(),
        (true, None) => "Config reloaded · no changes".to_string(),
    }
}

/// Build the `afkd top` wire seeds for a reload's `added` services, in reconcile order —
/// each one's full metadata via the SAME [`service_state`] path the attach snapshot uses,
/// so a reload-added service crosses to the client with its real trigger label/detail +
/// sandbox flag rather than the blank husk `BroadcastReporter::emit` appends.
///
/// `state` is the one field overridden: it is [`PARKED_STATE`] whatever the service's
/// `autostart`, because a hot reload inserts and never arms. No `Start` follows the
/// `Insert` and no reporter edge will move it, so an autostart service seeded `starting`
/// here would sit on `Starting` forever for a client that attaches *later* and reads this
/// entry out of the host's snapshot registry. The same parked state `afkd status` is
/// seeded with ([`StatusHandle::seed_service`]) — one datum, two surfaces.
fn added_service_states(
    new: &Config,
    added: &[String],
    registry: &[(String, SandboxPolicy)],
    providers: &ProviderRegistry,
) -> Vec<ServiceState> {
    added
        .iter()
        .filter_map(|name| new.services.iter().find(|s| &s.name == name))
        .map(|svc| ServiceState {
            state: PARKED_STATE.to_string(),
            ..service_state(new, svc, registry, providers)
        })
        .collect()
}

/// Build one service's [`ServiceState`] seed for the `afkd top` wire (ADR-0060 §3):
/// its name, autostart-aware initial coarse state, trigger label/detail, and sandbox
/// flag, all read from config — never probed. The **single** path that computes a
/// service's seed metadata, shared by the attach snapshot and a reload-added service,
/// so an added service crosses with the *identical* **metadata** a boot-time one does
/// (never the blank husk the broadcast reporter would otherwise append). `state` is the
/// one field a reload-added service overrides — [`added_service_states`] parks it,
/// because a hot reload never arms.
///
/// `providers` is the registry the daemon built its triggers from: a plugin trigger kind
/// names its own dashboard noun and info-view rows in its manifest.
pub(crate) fn service_state(
    config: &Config,
    svc: &Service,
    registry: &[(String, SandboxPolicy)],
    providers: &ProviderRegistry,
) -> ServiceState {
    ServiceState {
        name: svc.name.clone(),
        // An autostart service seeds `starting` (the coarse label for
        // `Badge::Starting`), a non-autostart one parked.
        state: if svc.autostart {
            "starting"
        } else {
            PARKED_STATE
        }
        .to_string(),
        trigger_label: trigger_label(svc),
        trigger_detail: trigger_detail(svc),
        trigger_fields: trigger_fields(svc),
        confined: uses_in_sandbox(config, svc, registry),
        group: svc.group.clone(),
        icon: svc.icon.clone(),
        // The service's own sentence, `""` when it names none — the info view's "no
        // `About` band" key, exactly as an empty `queue` is its "no `Queue` row" key.
        description: svc.description.clone(),
        // `validate` stores the lane **resolved** (the namespace walk's canonical name), so
        // the seed is a plain unwrap of its name: a service naming no lane crosses as `""`,
        // which is the info view's "no `Queue` row" key. No resolution is repeated
        // client-side.
        queue: svc
            .queue
            .as_ref()
            .map(|q| q.name.clone())
            .unwrap_or_default(),
        // The **level** crosses beside the lane, because a place on a lane is the pair and
        // the info view's `Queue` row names both (`ops.heavy (high)`). Spelled with the
        // config word, the one vocabulary `QueuePriority` owns; a lane-less service crosses
        // `""` here as it does for the lane.
        queue_priority: svc
            .queue
            .as_ref()
            .map(|q| q.priority.word().to_string())
            .unwrap_or_default(),
        // Poller-ness is a static property of the trigger kind (ADR-0070 §4b), so it is
        // decided here at the seed and rides the wire — the tui never learns a kind exists.
        is_poller: is_poller(&svc.trigger.kind, providers),
        // Every other field is live or disk state, not a config seed, so the seed carries its
        // zero and the daemon folds the truth in later:
        // - the lane's **capacity** deliberately does *not* cross here: this builder reads
        //   the config, and the wire field must carry the daemon's **live** lane capacity so a
        //   client attaching after a runtime `+`/`-` reads what the lane actually admits. The
        //   host stamps it off its registry on the way out (`host::stamp_capacity`), which
        //   is why the config-derived number can never leak into it;
        // - the `orphan`/`stale` bits by `broadcast_reload_result` (ADR-0028), and `poisoned`
        //   by the host's `service_abandoned` reporter;
        // - the next-run countdown, idle-since and state age by the host's maps, stamped
        //   fresh into the snapshot (ADR-0070);
        // - cumulative usage by the host's `emit` as agent runs finish;
        // - the run history by `SocketHost::start` from the service's own run dirs
        //   (`backfill::run_history_seed`), extended by the live run fold.
        ..ServiceState::default()
    }
}

/// Whether a trigger `kind` is a **poller** — a loop that *checks* an upstream on a
/// cadence and reports the countdown to its next check, as opposed to a scheduler that
/// runs at a promised time. Exactly the kinds driven by the engine's `drive_poll_loop`,
/// which today is every plugin trigger kind, whatever its plugin polls; no compiled-in
/// kind is one. Feeds [`ServiceState::is_poller`], which crosses the wire and lands on the
/// card but is now **render-unused** — the `~` sigil it once drove on the `Next` cell was
/// dropped (ADR-0070 §4b). The built-in schedulers (interval/daily/hourly/monthly) and the
/// run-on-event kinds (fswatch/webhook/none) are **not** pollers.
fn is_poller(kind: &str, providers: &ProviderRegistry) -> bool {
    providers.plugins.trigger(kind).is_some()
}

/// A service's **wire metadata** — the [`ServiceState`] fields a card renders that are
/// derived from config and not from the live run: the trigger label/detail, the sandbox
/// flag, the dashboard group, the icon, the service's own sentence, and the `queue` lane
/// with the level it waits at.
/// The reload's changed-set keys on these differing (not on `state`, which an autostart flip
/// moves, nor `busy_ms`, which is per-run), so a cosmetic-only drift — an icon recolour
/// included — still pushes a `Changed`, and a state-only flip does not. A lane move is in
/// the set because the info view's `Queue` row would otherwise freeze on an attached
/// client's boot seed; the level is in for the same reason, since a `priority` edit changes
/// that row's parenthetical and nothing else. Borrows to avoid a clone in the diff hot path.
fn wire_meta(ss: &ServiceState) -> (&str, &str, bool, &str, &str, &str, &str, &str) {
    (
        &ss.trigger_label,
        &ss.trigger_detail,
        ss.confined,
        &ss.group,
        &ss.icon,
        &ss.description,
        &ss.queue,
        &ss.queue_priority,
    )
}

/// The surviving services whose **wire metadata** ([`wire_meta`]) drifted between two
/// configs, each carried as its fresh [`ServiceState`] — the cards a reload has to push.
///
/// Keyed on the eight wire fields differing, not on the reconcile's `stale`/`changed`
/// verdict, so an icon or a cadence change updates the client's card while an
/// autostart-only flip — which moves `state` but no wire field — does not spuriously push.
/// Each side builds its own sandbox registry from its own config, so `old` yields the old
/// `confined`; call it while `old` is still the config-of-record.
///
/// A name `new` has that `old` does not yields nothing: it is an *add*, not a drift, and
/// the reload seeds it through [`added_service_states`] instead. `exclude` skips the names
/// the reload already counted as added, which are the same set on the applied path and
/// empty on the fast path — where the question is only "does any card change?".
///
/// The drift the reconcile verdict *cannot* see lives exactly here: `StripSpans` zeroes
/// `icon` and `description` and the schema canonicalizes a declared duration, so a
/// recolour, a re-wording and a respelled cadence are all `behaves_the_same` and all change
/// the card (ADR-0028 amendment).
///
/// Both sides render against the one `providers` the reload discovered, so a plugin update
/// that only renames its `display_name` pushes no card until the config itself changes.
fn wire_drift(
    old: &Config,
    new: &Config,
    exclude: &[String],
    providers: &ProviderRegistry,
) -> Vec<ServiceState> {
    let new_registry = sandbox_registry(&new.sandboxes);
    let old_registry = sandbox_registry(&old.sandboxes);
    new.services
        .iter()
        .filter(|svc| !exclude.contains(&svc.name))
        .filter_map(|svc| {
            let new_ss = service_state(new, svc, &new_registry, providers);
            let old_svc = old.services.iter().find(|s| s.name == svc.name)?;
            let old_ss = service_state(old, old_svc, &old_registry, providers);
            (wire_meta(&old_ss) != wire_meta(&new_ss)).then_some(new_ss)
        })
        .collect()
}

/// The Title-Cased display noun for a compiled-in trigger `kind`, or `None` for a kind with
/// no name of its own — a plugin kind among them. The noun is what the operator reads, not
/// the config word: `fswatch` is a grammar token, so its cell names what the service
/// watches; `interval` reads `Every {every}` once it has a cadence ([`trigger_label`]); and
/// `manual` is run by hand, with `t`.
fn trigger_display_name(kind: &str) -> Option<&'static str> {
    match kind {
        INTERVAL_KIND => Some("Interval"),
        DAILY_KIND => Some("Daily"),
        HOURLY_KIND => Some("Hourly"),
        MONTHLY_KIND => Some("Monthly"),
        FSWATCH_KIND => Some("Filesystem"),
        WEBHOOK_KIND => Some("Webhook"),
        MANUAL_KIND => Some("Manual"),
        _ => None,
    }
}

/// `s` with its first character upper-cased — [`infoview::pretty_key`]'s leading-capital
/// rule, deliberately **without** its `_`→space substitution. This is the fallback for a
/// kind [`trigger_display_name`] has no name for, and the missing `_` is the point: an
/// unnamed kind reads visibly wrong (`Acme_pr_review`) rather than plausibly right.
///
/// [`infoview::pretty_key`]: https://docs.rs/afkd-tui
fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// The `afkd top` list's **described cadence** (ADR-0060 §3): the trigger kind's
/// Title-Cased display noun ([`trigger_display_name`]) plus, where the kind has one, the
/// single facet that identifies its schedule — `Every 10m`, `Daily at 02:00`,
/// `Monthly at 09:15`, bare `Webhook`. Seeded from config, never probed.
///
/// Times and durations are echoed **exactly as written** (`02:00`, `:15`, `1m..3m`), the
/// same verbatim rule [`trigger_detail`] follows (ADR-0034), so the list cell and the info
/// view can never disagree about a cadence. A scheduler with two or more `at` entries
/// compresses to `{Name} ×{n}` — the count of non-empty [`trigger_fields`] `at` entries —
/// and one with none degrades to the bare noun; the dropped facets (`days`, `between`,
/// `day`, `timezone`) lie one-per-row in the info view, which is where the full config
/// belongs. Pollers stay bare: `poll_interval` is how often afkd *checks* an upstream, not
/// a promised run time.
///
/// This vocabulary diverges from [`trigger_detail`]'s on purpose — the info view's `Kind`
/// row still reads the config word `daily`. The detail page is where the operator reads the
/// *configuration*; this cell is where they read the *cadence*.
fn trigger_label(service: &Service) -> String {
    let kind = &service.trigger.kind;
    let settings = &service.trigger.settings;
    let Some(name) = trigger_display_name(kind) else {
        return capitalize_first(kind);
    };
    if kind == INTERVAL_KIND {
        if let Some(every) = settings.opt_scalar("every") {
            if !every.is_empty() {
                return format!("Every {every}");
            }
        }
    } else if kind == DAILY_KIND || kind == HOURLY_KIND || kind == MONTHLY_KIND {
        // Read the same datum `trigger_fields` reads, so the cell and the info view's `at`
        // row can never count a different schedule; an empty entry is treated as absent, so
        // a `daily { at "" }` reads `Daily`, never `Daily at `.
        let at: Vec<String> = settings
            .list("at")
            .into_iter()
            .filter(|v| !v.is_empty())
            .collect();
        match at.as_slice() {
            [] => {}
            [one] => return format!("{name} at {one}"),
            many => return format!("{name} ×{}", many.len()),
        }
    }
    name.to_string()
}

/// The per-kind ordered `(key, is_list)` settings table both trigger projections read —
/// the flat [`trigger_detail`] line and the structured [`trigger_fields`] list — so the two
/// can never name a different key set. In display order per kind; an empty table ⇒ the
/// bare-kind fallback (a plugin kind, `manual`, unknown): no expandable settings, so
/// `trigger_detail` degrades to the bare kind and `trigger_fields` yields nothing (the
/// client's flat-line fallback).
fn trigger_keys(kind: &str) -> &'static [(&'static str, bool)] {
    match kind {
        INTERVAL_KIND => &[("every", false), ("catch_up", false)],
        DAILY_KIND => &[
            ("at", true),
            ("days", true),
            ("timezone", false),
            ("catch_up", false),
        ],
        HOURLY_KIND => &[
            ("at", true),
            ("between", true),
            ("days", true),
            ("timezone", false),
            ("catch_up", false),
        ],
        MONTHLY_KIND => &[
            ("day", true),
            ("at", true),
            ("timezone", false),
            ("catch_up", false),
        ],
        FSWATCH_KIND => &[
            ("paths", true),
            ("events", true),
            ("glob", true),
            ("debounce", false),
        ],
        _ => &[],
    }
}

/// The **structured** info-view trigger config (ADR-0034 §5, ADR-0060 §3): each present
/// setting as an ordered `(key, value)` sub-field, raw values echoed from the settings tree
/// (durations/times read exactly as written — `30s`, `09:00`). Keys are spelled as v2 writes
/// them ([`afkd_lang::v2_trigger_key`]: fswatch's `match`, not its lowered `glob`), though
/// the settings are read by the lowered key. List-valued keys are
/// space-joined; scalar keys are echoed verbatim. Only keys actually set appear, in
/// [`trigger_keys`] display order; a kind outside the expansion set yields an empty vec (the
/// client falls back to the flat [`trigger_detail`] line). Formatted app-side so the settings
/// tree never enters the pure core (the ADR-0030/ADR-0024 boundary).
fn trigger_fields(service: &Service) -> Vec<(String, String)> {
    let settings = &service.trigger.settings;
    let mut fields = Vec::new();
    for &(key, is_list) in trigger_keys(&service.trigger.kind) {
        let value = if is_list {
            let items = settings.list(key);
            if items.is_empty() {
                continue;
            }
            items.join(" ")
        } else {
            match settings.opt_scalar(key) {
                Some(v) if !v.is_empty() => v.to_string(),
                _ => continue,
            }
        };
        let key = afkd_lang::v2_trigger_key(&service.trigger.kind, key);
        fields.push((key.to_string(), value));
    }
    fields
}

/// The attach seed's **expanded** info-view trigger string (ADR-0034 §5, ADR-0060 §3): the
/// kind plus each present setting as ` · <key> <value>` — the flat projection of the same
/// [`trigger_keys`] table [`trigger_fields`] structures, so the flat line and the structured
/// sub-fields can never disagree (the flat line is the older-daemon fallback for free). A
/// kind outside the expansion set degrades to the bare kind.
fn trigger_detail(service: &Service) -> String {
    let mut detail = service.trigger.kind.clone();
    for (key, value) in trigger_fields(service) {
        detail.push_str(&format!(" · {key} {value}"));
    }
    detail
}

/// A queued interrupt inbox the headless run raises and the supervisor drains on:
/// it is a [`SignalSource`] (so the supervisor's existing shutdown machine reads it
/// unchanged) whose interrupts arrive from a forwarded real SIGINT/SIGTERM
/// ([`Interrupt::Signal`]) and from an `afkd_quit` request ([`Interrupt::Request`])
/// alike, in arrival order and each with its kind — a second request during the quit
/// changes nothing, a second signal forces it. One shutdown mechanism, not several.
pub(crate) struct InterruptInbox {
    pending: Mutex<VecDeque<Interrupt>>,
    woken: Condvar,
}

impl InterruptInbox {
    /// A fresh inbox with no pending interrupts.
    pub(crate) fn new() -> Self {
        Self {
            pending: Mutex::new(VecDeque::new()),
            woken: Condvar::new(),
        }
    }

    /// Raise one interrupt of `kind`, waking a supervisor blocked in `next_interrupt`.
    pub(crate) fn raise(&self, kind: Interrupt) {
        let mut pending = lock(&self.pending);
        pending.push_back(kind);
        self.woken.notify_one();
    }
}

impl SignalSource for InterruptInbox {
    fn next_interrupt(&self) -> Interrupt {
        let mut pending = lock(&self.pending);
        loop {
            if let Some(kind) = pending.pop_front() {
                return kind;
            }
            pending = self.woken.wait(pending).unwrap_or_else(|p| p.into_inner());
        }
    }
}

/// The headless [`Reporter`]: it does not render anything (service output flows to
/// the console `StdioSink`, not through the reporter), but it keeps the one piece of
/// state the run loop needs — the **running set**, updated from arm / pause / crash
/// events, so a SIGHUP reload can reconcile the new config against what is actually
/// running. Its other fields are handles it only *feeds* (the inbox, the reload
/// listener, the status snapshot, the daemon log), not state it reasons over.
///
/// The `afkd_quit` step (ADR-0049) simply raises the interrupt inbox so the
/// supervisor drains; the run loop then maps the graceful drain to
/// [`Outcome::Success`] like any clean shutdown, and the process manager owns the
/// relaunch. No dedicated latch or exit code.
pub(crate) struct HeadlessReporter {
    /// The names of services believed to be running (armed, not since crashed/paused).
    running: Mutex<HashSet<String>>,
    /// The names of services **force-abandoned** into a poisoned terminal: their thread is
    /// leaked and still running, so they stay in [`running`](Self::running) (a config-removed
    /// one is honestly `orphaned`, not `dropped`) while being unable to adopt a staged
    /// recipe. The reload wording reads this to tell a poisoned service from a plainly
    /// running one. Cleared by the `service_paused(true)` reclaim, i.e. when that thread
    /// finally joins.
    poisoned: Mutex<HashSet<String>>,
    /// The interrupt inbox an `afkd_quit` request raises to begin the drain.
    inbox: Arc<InterruptInbox>,
    /// The signal listener an `afkd_reload` request feeds — the SAME coalescing
    /// reload channel a SIGHUP / the wire `reload` uses, so the reload lands on
    /// `headless_reload` (reconcile + `broadcast_reload_result`) unchanged.
    listener: Arc<SignalListener>,
    /// The per-home status snapshot (ADR-0059), set once the service list is known (so
    /// it can be seeded). `None`-equivalent (unset) if the home could not be resolved —
    /// the run proceeds without a status file rather than faulting.
    status: OnceLock<Arc<StatusHandle>>,
    /// The daemon's live queue lanes, set once the boot build has minted them — what an
    /// `afkd_queue` step retunes (ADR-0052 §11). Held here rather than only on the socket
    /// host because the step must apply on a daemon whose socket never bound;
    /// [`crate::host::set_lane_capacity`] owns the `0..=MAX_QUEUE_CAPACITY` clamp, so
    /// this reporter re-derives no bound of its own. An `afkd_queue` step is a no-op before
    /// it is set — no body can run that early, since the build that mints the lanes
    /// precedes the supervisor that runs one.
    lanes: OnceLock<Arc<QueueRegistry>>,
    /// The daemon log (ADR-0065): daemon-level service lifecycle (armed/stopped/crashed/
    /// error) is recorded here as the reporter sees each event. Best-effort / possibly a
    /// no-op log, so this is a plain field, not gated on anything.
    daemon: Arc<DaemonLog>,
    /// Set at the drain edge ([`Reporter::draining`]): the daemon is quitting, so a
    /// reload is refused rather than queued — the restart reads the config anyway
    /// (ADR-0026's 2026-10-07 amendment).
    quitting: AtomicBool,
}

impl HeadlessReporter {
    pub(crate) fn new(
        inbox: Arc<InterruptInbox>,
        listener: Arc<SignalListener>,
        daemon: Arc<DaemonLog>,
    ) -> Self {
        Self {
            running: Mutex::new(HashSet::new()),
            poisoned: Mutex::new(HashSet::new()),
            inbox,
            listener,
            status: OnceLock::new(),
            lanes: OnceLock::new(),
            daemon,
            quitting: AtomicBool::new(false),
        }
    }

    /// Whether the daemon has crossed its drain edge and is quitting.
    pub(crate) fn is_quitting(&self) -> bool {
        self.quitting.load(Ordering::SeqCst)
    }

    /// How long `service`'s last completed run took, as the status model holds it — the
    /// in-memory half of a quit's run-time lookup ([`crate::runtimes::DaemonRunTimes`]).
    /// `None` before the status model is attached or before the service has run.
    pub(crate) fn last_run(&self, service: &str) -> Option<Duration> {
        self.status
            .get()?
            .last_run_ms(service)
            .map(Duration::from_millis)
    }

    /// Attach the status snapshot once the service list is known (idempotent).
    pub(crate) fn set_status(&self, status: Arc<StatusHandle>) {
        let _ = self.status.set(status);
    }

    /// Attach the daemon's queue lanes once the boot build has minted them (idempotent).
    pub(crate) fn set_lanes(&self, lanes: Arc<QueueRegistry>) {
        let _ = self.lanes.set(lanes);
    }

    /// A snapshot of the currently-running service names, for reload reconciliation.
    fn running_snapshot(&self) -> HashSet<String> {
        lock(&self.running).clone()
    }

    /// Whether `name` is currently force-abandoned (poisoned): its thread is leaked, so it
    /// cannot adopt a staged recipe until that thread finishes. Read by the reload wording.
    fn is_poisoned(&self, name: &str) -> bool {
        lock(&self.poisoned).contains(name)
    }

    /// Stamp a clean exit into the status snapshot (ADR-0059) — no-op when the run has
    /// no status handle. Forwarded from `run_headless` after the supervisor drains.
    fn mark_exited(&self, reason: &str) {
        if let Some(status) = self.status.get() {
            status.mark_exited(reason);
        }
    }

    /// Seed a reload-added service **parked** into the status snapshot (ADR-0059) so
    /// `afkd status` lists it immediately — no-op when the run has no status handle.
    /// Also the pool controller's mint half ([`crate::autoscale`]), which adds a service
    /// the config never named.
    pub(crate) fn seed_status(&self, name: &str) {
        if let Some(status) = self.status.get() {
            status.seed_service(name);
        }
    }

    /// Remove a reload-dropped service from the status snapshot — no-op when the run has
    /// no status handle. Also the pool controller's retire half.
    pub(crate) fn drop_status(&self, name: &str) {
        if let Some(status) = self.status.get() {
            status.remove_service(name);
        }
    }
}

impl Reporter for HeadlessReporter {
    fn service_armed(&self, service: &str) {
        lock(&self.running).insert(service.to_string());
        self.daemon.service(service, "armed", None);
        if let Some(status) = self.status.get() {
            status.armed(service);
        }
    }

    fn service_paused(&self, service: &str, paused: bool) {
        if paused {
            lock(&self.running).remove(service);
            // The force-abandon reclaim, and the one place the poison lifts: a poisoned
            // service reaches this terminal-stop edge only when its abandoned thread finally
            // joins and `finish_stop` parks it `Stopped`. Un-poisoning here is what moves the
            // reload wording back to the ordinary line.
            lock(&self.poisoned).remove(service);
            // A `paused(true)` edge is a daemon-level stop of the service.
            self.daemon.service(service, "stopped", None);
        } else {
            lock(&self.running).insert(service.to_string());
        }
        if let Some(status) = self.status.get() {
            status.paused(service, paused);
        }
    }

    fn service_stopping(&self, service: &str) {
        if let Some(status) = self.status.get() {
            status.stopping(service);
        }
    }

    fn queue_waiting(&self, service: &str, queue: &str) {
        if let Some(status) = self.status.get() {
            status.queued(service, queue);
        }
        // The one per-run verb in the transcript, taken deliberately — see the
        // `DaemonLog::service` doc for why it earns its place there.
        self.daemon.service(service, "queued", Some(queue));
    }

    fn check_started(&self, service: &str) {
        if let Some(status) = self.status.get() {
            status.checking(service);
        }
        // No transcript line, deliberately — and unlike `queued`, which earns one because
        // only a genuinely contended lane ever emits it. A check runs on **every** beat of
        // **every** poller, forever, so a line here would bury the transcript. The state's
        // surfaces are the badge, `status.json` and the wire.
    }

    fn check_finished(&self, service: &str) {
        if let Some(status) = self.status.get() {
            status.check_done(service);
        }
        // No transcript line, for the same reason as the open above.
    }

    fn run_started(&self, service: &str) {
        if let Some(status) = self.status.get() {
            status.run_started(service);
        }
    }

    fn step_entered(&self, service: &str, breadcrumb: &str) {
        if let Some(status) = self.status.get() {
            status.step_entered(service, breadcrumb);
        }
    }

    fn run_ok(&self, service: &str, elapsed: Duration) {
        if let Some(status) = self.status.get() {
            status.run_ok(service, elapsed.as_millis() as u64);
        }
    }

    fn run_failed(&self, service: &str, reason: &str, elapsed: Duration) {
        if let Some(status) = self.status.get() {
            status.run_failed(service, reason, elapsed.as_millis() as u64);
        }
    }

    fn agent_finished(
        &self,
        service: &str,
        turns: Option<u32>,
        tokens: Option<u64>,
        cost: Option<f64>,
    ) {
        if let Some(status) = self.status.get() {
            status.agent_finished(service, turns, tokens, cost);
        }
    }

    fn service_error(&self, service: &str, reason: &str) {
        self.daemon.service(service, "error", Some(reason));
        if let Some(status) = self.status.get() {
            status.service_error(service, reason);
        }
    }

    fn service_crashed(&self, service: &str, reason: &str) {
        lock(&self.running).remove(service);
        self.daemon.service(service, "crashed", Some(reason));
        if let Some(status) = self.status.get() {
            status.crashed(service, reason);
        }
    }

    fn service_abandoned(&self, service: &str, reason: &str) {
        // A **distinct** daemon.log verb from `crashed`, so the transcript tells a re-armable
        // init fault from a poisoned force-abandon — the two read identically on the wire
        // (both fold to the coarse `crashed` status state, matching `BroadcastReporter`), and
        // the log is where an operator reconstructs what happened after the fact.
        self.daemon.service(service, "abandoned", Some(reason));
        lock(&self.poisoned).insert(service.to_string());
        // Deliberately NOT removed from `running`, unlike `service_crashed`: the abandoned
        // thread really is still alive, so dropping the name would reclassify a
        // config-removed poisoned service from `orphaned` to `dropped` and hide a zombie
        // that may still be polling. The `poisoned` set carries the difference instead.
        if let Some(status) = self.status.get() {
            status.crashed(service, reason);
        }
    }

    fn quit_requested(&self, _service: &str) {
        // Raise the inbox so the supervisor drains; the run loop maps the graceful drain
        // to `Outcome::Success` (exit 0) and the process manager relaunches us (ADR-0049,
        // headless). A request, not a signal: one arriving while the quit is already
        // under way changes nothing (ADR-0026's 2026-10-07 amendment).
        self.inbox.raise(Interrupt::Request);
    }

    fn reload_requested(&self, _service: &str) -> Result<(), String> {
        // A quitting daemon queues no reload — the restart reads the config anyway — and
        // says so to the body that asked, rather than answering a reload that will never
        // happen (ADR-0026's 2026-10-07 amendment).
        if self.is_quitting() {
            return Err(QUIT_REFUSAL.to_string());
        }
        // Feed the coalescing reload channel — the SAME call the wire `reload_trigger`
        // closure makes (a SIGHUP raises it too). The main loop parks on `next_reload`,
        // wakes with `Wake::Reload`, and runs `headless_reload` (reconcile +
        // `broadcast_reload_result`) between runs (ADR-0028). Non-blocking: the in-flight
        // step that ran `afkd_reload` finishes against its original config.
        self.listener.request_reload();
        Ok(())
    }

    fn draining(&self) {
        self.quitting.store(true, Ordering::SeqCst);
    }

    fn queue_capacity_requested(&self, service: &str, queue: &str, capacity: usize) {
        // Retune the live lane, in memory and at once — the innermost reporter is where
        // the apply lives, so it happens on a socket-less daemon too (the UDS-bind failure
        // path builds one). `set_lane_capacity` owns the `0..=MAX_QUEUE_CAPACITY`
        // clamp and reads the capacity back off the slot, so what is logged is what the lane
        // *holds*, not what the body asked for.
        let Some(lanes) = self.lanes.get() else {
            return;
        };
        match crate::host::set_lane_capacity(lanes, queue, capacity as u32) {
            Some(effective) => self.daemon.control_from_service(
                service,
                &crate::host::queue_capacity_label(queue, effective),
            ),
            // Unreachable in a daemon: `apply_capacity` mints a slot for every declared
            // lane at boot, and `validate` rejects a step naming an undeclared one. Logged
            // rather than dropped, so a lane that somehow went missing leaves a trace
            // instead of a body that silently did nothing.
            None => self
                .daemon
                .control_from_service(service, &format!("queue {queue}: no such lane")),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use afkd_engine::sync::StopToken;
    use afkd_engine::testutil::RecordingReporter;

    use crate::testconfig::{load_src, load_tree, load_tree_with, write_tree};

    /// A config as the files of its package tree, each a `(path under the config dir,
    /// text)`; its entry is `daemon.afkd`.
    type Tree = Vec<(&'static str, String)>;

    /// The one-file tree whose `daemon.afkd` is `src`.
    fn main_file(src: &str) -> Tree {
        vec![("daemon.afkd", src.to_string())]
    }

    /// The config-of-record a daemon holds for `files`: loaded under the installed
    /// providers, as boot loads it and as every `headless_reload` below loads the next
    /// generation — a v2 load reads the installed plugins' settings files, so a config
    /// loaded under the built-in registry alone would differ from the reload's on a host
    /// with a companion installed.
    fn load_installed(files: &Tree) -> Config {
        let providers = ProviderRegistry::installed_strict().expect("the installed plugins load");
        load_tree_with(files, &providers)
    }

    /// `tree` with its `daemon.afkd` rewritten by `edit`.
    fn edit_main(tree: &Tree, edit: impl Fn(&str) -> String) -> Tree {
        tree.iter()
            .map(|(rel, text)| match *rel {
                "daemon.afkd" => (*rel, edit(text)),
                _ => (*rel, text.clone()),
            })
            .collect()
    }

    /// The poison reason the supervisor's `Force` arm actually passes to
    /// `service_abandoned` (engine `FORCE_ABANDON_REASON`, which is crate-private there):
    /// long, em-dashed and parenthesised, so the daemon.log rendering is driven with the
    /// string production hands it rather than a short placeholder.
    const FORCE_ABANDON_REASON: &str = "force-stopped; thread abandoned — it reclaims once \
         the thread finishes (the fix is bounding the trigger I/O)";

    #[test]
    fn reload_requested_after_draining_is_refused_and_not_queued() {
        // A body's `daemon.reload()` enqueues onto the SAME coalescing reload channel a
        // SIGHUP / the wire `reload` feed. Once the daemon crosses its drain edge (ADR-0026,
        // 2026-10-07) it is answered with the refusal instead of queued — the restart reads
        // the config anyway, and the body that asked must not hear "queued". Each reader
        // reports back over a channel, so a missing enqueue fails on the timeout instead of
        // hanging the test.
        let listener = Arc::new(SignalListener::install().expect("install"));
        let reporter = HeadlessReporter::new(
            Arc::new(InterruptInbox::new()),
            Arc::clone(&listener),
            Arc::new(DaemonLog::disabled()),
        );
        let reader = || {
            let (tx, rx) = std::sync::mpsc::channel();
            let listener = Arc::clone(&listener);
            let handle = thread::spawn(move || {
                listener.next_reload();
                let _ = tx.send(());
            });
            (handle, rx)
        };

        assert_eq!(reporter.reload_requested("selfdev.develop"), Ok(()));
        let (handle, rx) = reader();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("reload_requested did not enqueue a reload on the listener's channel");
        handle.join().expect("next_reload thread");

        assert!(!reporter.is_quitting());
        reporter.draining();
        assert!(reporter.is_quitting());
        assert_eq!(
            reporter.reload_requested("selfdev.develop"),
            Err("the daemon is shutting down".to_string()),
        );
        // Nothing reached the reload channel: a reader stays parked until the test feeds
        // it one itself.
        let (handle, rx) = reader();
        assert!(
            rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "a refused reload must not be queued",
        );
        listener.request_reload();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("the reader wakes on the test's own reload");
        handle.join().expect("next_reload thread");
    }

    #[test]
    fn a_quit_request_after_a_signal_is_not_a_second_interrupt() {
        // The inbox keeps each interrupt's kind, in arrival order: a `daemon.quit()` landing
        // after a SIGTERM is a request — which a draining supervisor ignores — not the
        // second signal that would force the quit.
        let inbox = Arc::new(InterruptInbox::new());
        let reporter = HeadlessReporter::new(
            Arc::clone(&inbox),
            Arc::new(SignalListener::install().expect("install")),
            Arc::new(DaemonLog::disabled()),
        );
        inbox.raise(Interrupt::Signal);
        reporter.quit_requested("selfdev.update");
        assert_eq!(inbox.next_interrupt(), Interrupt::Signal);
        assert_eq!(inbox.next_interrupt(), Interrupt::Request);
    }

    /// A reporter over `queues` in the shape a **socket-less** daemon builds: the lanes
    /// are attached, and there is no `SocketHost` at all — the UDS-bind failure path
    /// (`run_headless`'s `Err` arm) reaches exactly this, and the step must still apply
    /// there. The daemon log rides along so the transcript half can be read off it.
    fn lane_reporter(queues: &Arc<QueueRegistry>, daemon: Arc<DaemonLog>) -> HeadlessReporter {
        let reporter = HeadlessReporter::new(
            Arc::new(InterruptInbox::new()),
            Arc::new(SignalListener::install().expect("install")),
            daemon,
        );
        reporter.set_lanes(Arc::clone(queues));
        reporter
    }

    /// A one-service config, `s :: service(<kind>)` with `settings`.
    fn trigger_src(kind: &str, settings: &str) -> String {
        let imports = crate::testconfig::kind_imports(kind);
        let on_run = on_run_head(kind);
        format!(
            "{imports}\n\ns :: service({kind}) {{\n  {settings}\n  work_dir \"/repo\"\n  \
             {on_run} {{\n    $ true\n  }}\n}}\n"
        )
    }

    /// The whole `on_run` signature a `service(<kind>)` writes (lang-v2 §12.6).
    fn on_run_head(kind: &str) -> &'static str {
        match kind {
            "fswatch" => "on_run(run: core.Run, changes: list[string])",
            "webhook" => "on_run(run: core.Run, request: webhook.Request)",
            _ => "on_run(run: core.Run)",
        }
    }

    /// Build a one-service config of `kind` with `settings` and return that service's
    /// compact dashboard-row trigger label.
    fn label_of(kind: &str, settings: &str) -> String {
        let config = load_src(&trigger_src(kind, settings));
        let svc = config.services.iter().find(|s| s.name == "s").unwrap();
        trigger_label(svc)
    }

    #[test]
    fn every_trigger_kind_reads_one_label_and_one_detail() {
        // The compact list cell and the expanded info-view detail (ADR-0034), one row per
        // schedule shape. Both echo the config verbatim — `every 1h`, never `3600s`; `:15`,
        // never `00:15` — and the label names the cadence only: no timezone, `days` or
        // `catch_up` facet, and two or more `at`s compress to the count `trigger_fields`
        // reads. The detail shows only the keys the config set, `catch_up` last on every
        // time kind and echoed as written, `false` included.
        let rows: &[(&str, &str, &str, &str)] = &[
            ("interval", "every 30s", "Every 30s", "interval · every 30s"),
            ("interval", "every 1h", "Every 1h", "interval · every 1h"),
            ("interval", "every 2m", "Every 2m", "interval · every 2m"),
            (
                "interval",
                "every 1m~3m",
                "Every 1m..3m",
                "interval · every 1m..3m",
            ),
            (
                "interval",
                "every 24h; catch_up true",
                "Every 24h",
                "interval · every 24h · catch_up true",
            ),
            (
                "daily",
                r#"at [ "09:00" ]; days [ mon, tue ]; timezone "Asia/Tokyo""#,
                "Daily at 09:00",
                "daily · at 09:00 · days mon tue · timezone Asia/Tokyo",
            ),
            (
                "daily",
                r#"at [ "02:00" ]"#,
                "Daily at 02:00",
                "daily · at 02:00",
            ),
            (
                "daily",
                r#"at [ "01:00" ]"#,
                "Daily at 01:00",
                "daily · at 01:00",
            ),
            (
                "daily",
                r#"at [ "02:00" ]; timezone "America/Vancouver"; catch_up true"#,
                "Daily at 02:00",
                "daily · at 02:00 · timezone America/Vancouver · catch_up true",
            ),
            (
                "daily",
                r#"at [ "02:00" ]; catch_up false"#,
                "Daily at 02:00",
                "daily · at 02:00 · catch_up false",
            ),
            (
                "daily",
                r#"at [ "02:00", "17:30" ]; days [ mon, tue, wed, thu, fri ]
                   timezone "Africa/Nairobi"; catch_up true"#,
                "Daily ×2",
                "daily · at 02:00 17:30 · days mon tue wed thu fri · timezone Africa/Nairobi \
                 · catch_up true",
            ),
            // An empty `at` is absent, not a facet: never `Daily at `.
            ("daily", r#"at [ "" ]"#, "Daily", "daily · at "),
            (
                "hourly",
                r#"at [ ":15" ]; between [ "08:00", "20:00" ]"#,
                "Hourly at :15",
                "hourly · at :15 · between 08:00 20:00",
            ),
            (
                "hourly",
                r#"at [ ":15" ]; catch_up true"#,
                "Hourly at :15",
                "hourly · at :15 · catch_up true",
            ),
            (
                "hourly",
                r#"at [ ":00", ":30" ]"#,
                "Hourly ×2",
                "hourly · at :00 :30",
            ),
            (
                "monthly",
                r#"day [ 1, 15, last ]; at [ "09:00" ]; timezone "Asia/Kolkata""#,
                "Monthly at 09:00",
                "monthly · day 1 15 last · at 09:00 · timezone Asia/Kolkata",
            ),
            (
                "monthly",
                r#"day [ 1 ]; at [ "06:00" ]; catch_up true"#,
                "Monthly at 06:00",
                "monthly · day 1 · at 06:00 · catch_up true",
            ),
            (
                "monthly",
                r#"day [ first_mon ]; at [ "09:15" ]"#,
                "Monthly at 09:15",
                "monthly · day first-mon · at 09:15",
            ),
            (
                "monthly",
                r#"day [ first_mon ]; at [ "17:15" ]"#,
                "Monthly at 17:15",
                "monthly · day first-mon · at 17:15",
            ),
            (
                "monthly",
                r#"day [ first_mon ]; at [ "09:15", "13:15", "17:15" ]"#,
                "Monthly ×3",
                "monthly · day first-mon · at 09:15 13:15 17:15",
            ),
            // A list item with a space in it and wide glyphs, so a list item and the list's
            // own separator read alike, and a glob full of the separator's neighbours —
            // `match`, spelled as the config wrote it, not as it lowered (`glob`).
            (
                "fswatch",
                r#"paths [ "src/", "docs/設計 ノート/" ]; events [ create, modify ]
                   match [ "**/*.{md,rs}" ]; debounce 2s"#,
                "Filesystem",
                "fswatch · paths src/ docs/設計 ノート/ · events create modify · \
                 match **/*.{md,rs} · debounce 2s",
            ),
            // No settings: the bare kind, the language's own word, and the `t` key's noun.
            ("manual", "", "Manual", "manual"),
        ];
        for (kind, settings, label, detail) in rows {
            let config = load_src(&trigger_src(kind, settings));
            let svc = config.services.iter().find(|s| s.name == "s").unwrap();
            assert_eq!(trigger_label(svc), *label, "{kind} {settings}: the label");
            assert_eq!(
                trigger_detail(svc),
                *detail,
                "{kind} {settings}: the detail"
            );
            // The duplicated-surface parity rule (`crates/app/src/parity.rs`): the
            // structured `trigger_fields` and the flat `trigger_detail` are two projections
            // of one per-kind key table, so folding the fields back onto the bare kind
            // reproduces the flat line — the two can never name a different key set.
            let fields = trigger_fields(svc);
            assert!(
                fields.iter().all(|(_, value)| !value.contains(" · ")),
                "{kind} {settings}: each key is its own field: {fields:?}"
            );
            let folded = fields.iter().fold(kind.to_string(), |line, (key, value)| {
                format!("{line} · {key} {value}")
            });
            assert_eq!(
                folded, *detail,
                "{kind} {settings}: the fields fold to the detail"
            );
        }
    }

    /// The bare display noun for `kind`: a facet-free `manual` template with its kind
    /// overwritten, so every registered kind lands on its no-facet arm without having to
    /// satisfy each vendor's settings validator. The template carries no `every` and no
    /// `at` deliberately — an `every 1h` template would feed `Every 1h` back for the
    /// `interval` row and quietly stop testing the noun.
    fn noun_of_kind(kind: &str) -> String {
        let mut config = load_src(&trigger_src("manual", ""));
        let svc = config.services.iter_mut().find(|s| s.name == "s").unwrap();
        svc.trigger.kind = kind.to_string();
        trigger_label(svc)
    }

    #[test]
    fn trigger_label_names_every_registered_kind() {
        use crate::factories::ProviderRegistry;
        use unicode_width::UnicodeWidthStr;

        // Every registered trigger kind carries a display noun of its own: a kind added to
        // the registry without one falls through to `capitalize_first` and would leave a row
        // reading its raw config word in the dashboard's `Trigger` column.
        let table: &[(&str, &str)] = &[
            (INTERVAL_KIND, "Interval"),
            (DAILY_KIND, "Daily"),
            (HOURLY_KIND, "Hourly"),
            (MONTHLY_KIND, "Monthly"),
            (FSWATCH_KIND, "Filesystem"),
            (WEBHOOK_KIND, "Webhook"),
            (MANUAL_KIND, "Manual"),
        ];

        // Registry ⊆ table, table ⊆ registry — the same both-directions shape
        // `docs_triggers_section_covers_every_registered_kind` uses on the reference doc.
        let providers = ProviderRegistry::builtin();
        let kinds = providers.trigger_kinds();
        for kind in &kinds {
            assert!(
                table.iter().any(|(k, _)| k == kind),
                "trigger kind `{kind}` has no display noun; the list's Trigger cell would \
                 render its raw config word",
            );
        }
        for (kind, _) in table {
            assert!(
                kinds.contains(kind),
                "the label table names `{kind}`, which the registry does not know",
            );
        }

        // ...and each kind actually renders its noun, through the real label function.
        let mut widest = 0usize;
        for (kind, want) in table {
            assert_eq!(&noun_of_kind(kind), want, "the display noun for `{kind}`");
            widest = widest.max(UnicodeWidthStr::width(*want));
        }

        // The app builds the label with no knowledge of the column, so this is where "every
        // emitted label fits" is proved: the bare nouns above *and* every faceted shape the
        // vocabulary can build from real config. `Monthly at 09:15` is the widest of them and
        // saturates the reserve exactly — a future label one cell wider fails here rather
        // than eliding in the dashboard.
        let faceted = [
            label_of("interval", "every 10m"),
            label_of("interval", "every 1m~3m"),
            label_of("daily", r#"at [ "02:00" ]"#),
            label_of("daily", r#"at [ "09:00", "17:00" ]"#),
            label_of("hourly", r#"at [ ":15" ]"#),
            label_of("hourly", r#"at [ ":00", ":30" ]"#),
            label_of("monthly", r#"day [ first_mon ]; at [ "09:15" ]"#),
            label_of("monthly", r#"day [ first_mon ]; at [ "09:15", "17:15" ]"#),
        ];
        for label in &faceted {
            widest = widest.max(UnicodeWidthStr::width(label.as_str()));
        }
        assert_eq!(
            widest as u16,
            afkd_tui::shell::TRIGGER_COL_WIDTH,
            "the widest trigger label ({faceted:?}) must saturate TRIGGER_COL_WIDTH exactly",
        );
    }

    /// A registry holding two installed trigger kinds under `root`: `helpdesk`'s main kind
    /// and `ops_feed`'s, registered as `@local/helpdesk.helpdesk` and
    /// `@local/ops_feed.ops_feed`.
    fn presenting_registry(root: &std::path::Path) -> ProviderRegistry {
        for name in ["helpdesk", "ops_feed"] {
            let dir = root.join(name);
            std::fs::create_dir_all(&dir).expect("mk the plugin dir");
            std::fs::write(
                dir.join(crate::plugins::MANIFEST_FILENAME),
                format!(
                    "name = \"{name}\"\nversion = \"0.1.0\"\nproto = 2\nshape = \"provider\"\n\
                     source = \"https://example.com/{name}\"\nexec = \"bot\"\n\n\
                     [[kind]]\nname = \"{name}\"\nrole = \"trigger\"\nmain = true\n\
                     [[kind.setting]]\nname = \"board\"\ntype = \"string\"\n\
                     [[kind.setting]]\nname = \"label\"\ntype = \"list[string]\"\n\
                     [[kind.setting]]\nname = \"poll_interval\"\ntype = \"duration\"\n\
                     [[kind.slot]]\nname = \"on_run\"\n\
                     param = [ {{ name = \"run\", type = \"afkd.Run\" }} ]\n"
                ),
            )
            .expect("manifest");
        }
        let (plugins, faults) = crate::plugins::Plugins::load_from(root);
        assert!(
            faults.is_empty(),
            "fixture manifests are broken: {faults:?}"
        );
        ProviderRegistry::with_plugins(plugins)
    }

    #[test]
    fn is_poller_is_true_for_exactly_the_plugin_kinds() {
        // ADR-0070 §4b: a `drive_poll_loop`-driven kind is a poller, and that is every
        // plugin trigger kind; the built-in schedulers and run-on-event kinds are not.
        // Pins the classification set (still carried on the wire, though render-unused
        // since the `~` sigil was dropped), over one registry that carries both tiers.
        let tmp = tempfile::tempdir().expect("tempdir");
        let providers = presenting_registry(tmp.path());
        for kind in ["@local/helpdesk.helpdesk", "@local/ops_feed.ops_feed"] {
            assert!(is_poller(kind, &providers), "{kind} is a poller");
        }
        assert!(
            !is_poller("helpdesk", &providers),
            "a plugin kind is spelled `<install>.<kind>`, never bare"
        );
        assert!(
            !is_poller("@local/helpdesk.helpdesk", &ProviderRegistry::builtin()),
            "a kind no installed plugin provides is not a poller"
        );
        for kind in [
            INTERVAL_KIND,
            DAILY_KIND,
            HOURLY_KIND,
            MONTHLY_KIND,
            FSWATCH_KIND,
            crate::MANUAL_KIND,
            crate::WEBHOOK_KIND,
        ] {
            assert!(!is_poller(kind, &providers), "{kind} is not a poller");
        }
    }

    #[test]
    fn wire_meta_drifts_on_card_metadata_not_live_state() {
        // A card edit is a `Changed` metadata drift (not an orphan+re-add): `wire_meta`
        // carries the icon, the lane and the level, so two `ServiceState`s differing only in
        // one of them compare unequal and the reload's changed-set picks the service up.
        // Without the lane and the level the info view's `Queue` row would freeze on an
        // already-attached client's boot seed — which is exactly the fact that explains a
        // long `Queued` dwell. Live-state churn is not a drift: a service waiting on (or
        // holding) its lane must not push a `Changed` on every run, and a re-armed
        // service's fresh `next_ms` countdown is live state, not config (ADR-0070).
        let base = ServiceState {
            name: "s".into(),
            state: "queued".into(),
            trigger_label: "Every 1h".into(),
            trigger_detail: "interval · every 1h".into(),
            trigger_fields: Vec::new(),
            confined: false,
            busy_ms: 0,
            group: "ops".into(),
            icon: "🔹".into(),
            description: String::new(),
            queue: "ops.heavy".into(),
            queue_priority: "normal".into(),
            queue_capacity: None,
            orphan: false,
            stale: false,
            next_ms: None,
            last_activity_ms: None,
            state_ms: None,
            is_poller: false,
            tokens: 0,
            cost: 0.0,
            turns: 0,
            poisoned: false,
            runs_total: 0,
            run_failures_total: 0,
            run_time_total_ms: 0,
            ok_run_time_total_ms: 0,
        };
        let drifts = [
            (
                "an icon recolour",
                ServiceState {
                    icon: "🚀".into(),
                    ..base.clone()
                },
            ),
            (
                "a lane move",
                ServiceState {
                    queue: "ops.light".into(),
                    ..base.clone()
                },
            ),
            (
                "leaving the lane",
                ServiceState {
                    queue: String::new(),
                    ..base.clone()
                },
            ),
            (
                "a level change on an unmoved lane",
                ServiceState {
                    queue_priority: "high".into(),
                    ..base.clone()
                },
            ),
            (
                "dropping the level",
                ServiceState {
                    queue_priority: String::new(),
                    ..base.clone()
                },
            ),
        ];
        for (what, drifted) in &drifts {
            assert_ne!(
                wire_meta(&base),
                wire_meta(drifted),
                "{what} is a wire drift"
            );
        }
        let churned = ServiceState {
            state: "busy".into(),
            busy_ms: 4200,
            next_ms: Some(1_800_000),
            ..base.clone()
        };
        for (what, same) in [
            ("an identical state", base.clone()),
            ("live churn", churned),
        ] {
            assert_eq!(wire_meta(&base), wire_meta(&same), "{what} is not a drift");
        }
    }

    /// The cosmetic-edit fixture, parameterised on the two things a card renders that a
    /// **stripped** definition cannot see: a service's `icon` and its `description` (both
    /// zeroed by `StripSpans`). Three services across packages, so the one that drifted is
    /// picked out of a set — and the two that must not drift are the awkward ones:
    /// `lun.sweep` names a wide emoji and sits in another package's queue lane, and `keeper`
    /// names **no** icon and **no** description at all, so it renders the 🔹 default (and no
    /// `About` band) a real config is mostly made of.
    fn cosmetic_fixture(icon: Option<&str>, description: Option<&str>) -> Tree {
        let icon_line = icon.map(|i| format!(r#"icon "{i}""#)).unwrap_or_default();
        let description_line = description
            .map(|d| format!(r#"description "{d}""#))
            .unwrap_or_default();
        vec![
            (
                "daemon.afkd",
                r#"import "core"; import "core:interval"

                import "lun"

                keeper :: service(interval) {
                  every    1m~3m
                  work_dir "/repo"
                  on_run(run: core.Run) {
                    $ true
                  }
                }
                "#
                .to_string(),
            ),
            ("ops/ops.afkd", "\n\nheavy :: queue\n".to_string()),
            (
                "lun/lun.afkd",
                format!(
                    r#"import "core"; import "core:interval"; import "core:daily"

                    import "ops"

                    refine :: service(interval) {{
                      every    1m
                      work_dir "/repo"
                      {icon_line}
                      {description_line}
                      on_run(run: core.Run) {{
                        $ mongosh --quiet --eval 'db.serverStatus().uptime'
                      }}
                    }}

                    sweep :: service(daily) {{
                      at       [ "02:00" ]
                      work_dir "/repo"
                      icon     "🧹"
                      queue    ops.heavy
                      on_run(run: core.Run) {{
                        $ true
                      }}
                    }}
                    "#
                ),
            ),
        ]
    }

    /// The names [`wire_drift`] picked out, for an assertion that reads as a set.
    fn drifted_names(drift: &[ServiceState]) -> Vec<String> {
        drift.iter().map(|ss| ss.name.clone()).collect()
    }

    /// An adversarial description for the reload tests: CJK, an emoji, and a **doubled**
    /// interior space, so a value that gets trimmed, re-collapsed or re-encoded anywhere on
    /// either attach road shows up rather than being absorbed.
    const ADVERSARIAL_DESCRIPTION: &str = "重要  ✓ mails the 每日 digest to ops";

    #[test]
    fn a_cosmetic_only_edit_behaves_the_same_but_drifts_the_wire() {
        // The second question is the whole fix: the card really did change, and
        // `wire_drift` is what sees it, which is what keeps a re-worded service off the 🕸️
        // stale path. The other direction pins what the *absent* side renders: the 🔹
        // default, and the empty string that is the info view's "no `About` band" key.
        let rows = [
            (
                "an added icon",
                cosmetic_fixture(None, None),
                cosmetic_fixture(Some("🚀"), None),
            ),
            (
                "an added description",
                cosmetic_fixture(Some("🚀"), None),
                cosmetic_fixture(Some("🚀"), Some(ADVERSARIAL_DESCRIPTION)),
            ),
        ];
        let card = |state: &ServiceState| (state.icon.clone(), state.description.clone());
        let expected = [
            (("🚀", ""), ("🔹", "")),
            (("🚀", ADVERSARIAL_DESCRIPTION), ("🚀", "")),
        ];
        for ((what, old, new), (fresh, back)) in rows.iter().zip(expected) {
            let (old, new) = (load_tree(old), load_tree(new));
            assert!(
                behaves_the_same(&new, &old, &BuiltinSchema),
                "{what} is cosmetic, so the behavioural half of the fast path must still \
                 say `unchanged` — the premise the no-restart repaint rests on",
            );
            let drift = wire_drift(&old, &new, &[], &ProviderRegistry::builtin());
            assert_eq!(
                drifted_names(&drift),
                ["lun.refine"],
                "{what}: only the edited service drifts, not its two siblings",
            );
            assert_eq!(
                card(&drift[0]),
                (fresh.0.to_string(), fresh.1.to_string()),
                "{what}: the fresh card carries the value verbatim — untrimmed, with its \
                 doubled interior space intact",
            );
            let reverse = wire_drift(&new, &old, &[], &ProviderRegistry::builtin());
            assert_eq!(
                card(&reverse[0]),
                (back.0.to_string(), back.1.to_string()),
                "{what}: a service naming none renders the default",
            );
        }
    }

    /// A config whose lane is declared by `declaration` — the same CJK-namespaced service
    /// on `heavy` every time, so the only difference between two generations of it is the
    /// declaration's body. Shared by the fast-path premise below and the applied-arm
    /// observation in [`an_applied_reload_moves_the_live_lane`], so the two read one
    /// fixture rather than two hand-written ones.
    fn lane_src(declaration: &str) -> String {
        format!(
            "import \"core\"; import \"core:interval\"\n\n{declaration}\n\n\
             builder :: service(interval) {{\n\
             \x20 every    1m\n\
             \x20 queue    heavy\n\
             \x20 priority high\n\
             \x20 on_run(run: core.Run) {{\n\
             \x20   $ ./build.sh\n\
             \x20 }}\n\
             }}\n"
        )
    }

    #[test]
    fn a_queue_capacity_edit_does_not_behave_the_same() {
        // The reload seam's premise, and the reason `Queue::capacity` is
        // `#[strip_spans(keep)]`: two configs differing only in a lane's declared capacity
        // must NOT be `behaves_the_same`, or the no-op fast path above would swallow the
        // edit and the live lane would never move. A stripped value would make them
        // equal, so this reds the moment the attribute changes.
        let narrow = load_src(&lane_src("heavy :: queue"));
        let empty_block = load_src(&lane_src("heavy :: queue { }"));
        let wide = load_src(&lane_src("heavy :: queue { capacity 3 }"));
        assert!(
            !behaves_the_same(&wide, &narrow, &BuiltinSchema),
            "a widened lane must reach the applied arm, not the no-op fast path"
        );
        assert!(
            !behaves_the_same(&narrow, &wide, &BuiltinSchema),
            "and narrowing it again must too"
        );
        // The other half of the same premise: a bare declaration and an empty block are
        // the *same* lane, so re-writing one as the other really is a no-op.
        assert!(
            behaves_the_same(&empty_block, &narrow, &BuiltinSchema),
            "`heavy :: queue` and `heavy :: queue {{ }}` are one lane"
        );
    }

    #[test]
    fn the_queue_seed_carries_the_resolved_lane_name() {
        // The wire seam of the lane's identity guarantee: the lowering stores the queue
        // **resolved**, so a bare in-package reference (`ops.a` writing `queue heavy`) and
        // an outside qualified one (`b` writing `queue ops.heavy`) seed the *same* string —
        // which is what lets two info-view cards reading `ops.heavy` prove one lane. A
        // service naming none seeds `""`, the render's "no `Queue` row" key.
        let config = load_tree(&[
            (
                "daemon.afkd",
                r#"import "core"; import "core:interval"

                import "ops"

                b :: service(interval) {
                  every    1s
                  work_dir "/repo"
                  queue    ops.heavy
                  on_run(run: core.Run) {
                    $ true
                  }
                }

                unqueued :: service(interval) {
                  every    1s
                  work_dir "/repo"
                  on_run(run: core.Run) {
                    $ true
                  }
                }
                "#,
            ),
            (
                "ops/ops.afkd",
                r#"import "core"; import "core:interval"

                heavy :: queue

                a :: service(interval) {
                  every    1s
                  work_dir "/repo"
                  queue    heavy
                  on_run(run: core.Run) {
                    $ true
                  }
                }

                urgent :: service(interval) {
                  every    1s
                  work_dir "/repo"
                  queue    heavy
                  priority high
                  on_run(run: core.Run) {
                    $ true
                  }
                }
                "#,
            ),
        ]);
        let registry = sandbox_registry(&config.sandboxes);
        let state_of = |name: &str| {
            let svc = config
                .services
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("no service `{name}`"));
            service_state(&config, svc, &registry, &ProviderRegistry::builtin())
        };
        let seed_of = |name: &str| state_of(name).queue;
        assert_eq!(seed_of("ops.a"), "ops.heavy", "the bare reference resolves");
        assert_eq!(
            seed_of("b"),
            "ops.heavy",
            "the qualified spelling is verbatim"
        );
        assert_eq!(
            seed_of("ops.a"),
            seed_of("b"),
            "both spellings seed one lane identity"
        );
        assert_eq!(seed_of("unqueued"), "", "a lane-less service seeds empty");

        // The lane's other half seeds beside it, spelled with the config word: a place on a
        // lane is the pair, and the info view's `Queue` row renders both. A **bare**
        // `queue heavy` seeds `normal` — the level it actually carries — not `""`, so the row
        // can never leave the operator guessing whether the daemon knows the level.
        let level_of = |name: &str| state_of(name).queue_priority;
        assert_eq!(
            level_of("ops.a"),
            "normal",
            "a bare `queue NAME` seeds its default level, not an empty one"
        );
        assert_eq!(level_of("ops.urgent"), "high", "a declared level seeds it");
        assert_eq!(
            level_of("unqueued"),
            "",
            "a lane-less service has no level to seed"
        );
    }

    #[test]
    fn reload_summary_speaks_the_status_line_grammar() {
        // The verdicts in fixed order, each zero dropped wherever it sits. A metadata-only
        // edit names `changed`, never "0 changes"; a hot reload inserts but never arms, so
        // an add is the bare count like every other verdict. The two all-zero routes say
        // different things: the fast path swapped nothing ("no changes"), while the applied
        // arm swapped the config-of-record for an edit no service reaches — a `top { … }`
        // block, a `bind` endpoint — so "no changes" would deny a live edit. A lane put back
        // to its declared capacity is not a service verdict: it trails as its own clause, and
        // stands alone when no service moved, on either arm.
        let rows: &[([usize; 6], bool, &str)] = &[
            ([0, 1, 0, 0, 0, 0], true, "Config reloaded · 1 changed"),
            ([0, 0, 0, 0, 0, 0], false, "Config reloaded · no changes"),
            (
                [0, 0, 0, 0, 0, 0],
                true,
                "Config reloaded · no service changes",
            ),
            (
                [1, 2, 1, 0, 0, 0],
                true,
                "Config reloaded · 1 added, 2 changed, 1 removed",
            ),
            (
                [0, 0, 0, 1, 1, 0],
                true,
                "Config reloaded · 1 orphaned, 1 adopted",
            ),
            (
                [1, 0, 0, 1, 0, 0],
                true,
                "Config reloaded · 1 added, 1 orphaned",
            ),
            (
                [0, 2, 0, 0, 0, 1],
                true,
                "Config reloaded · 2 changed · 1 queue restored to declared capacity",
            ),
            (
                [0, 0, 0, 0, 0, 2],
                true,
                "Config reloaded · 2 queues restored to declared capacity",
            ),
            (
                [0, 0, 0, 0, 0, 1],
                false,
                "Config reloaded · 1 queue restored to declared capacity",
            ),
        ];
        for &([added, changed, removed, orphaned, adopted, lanes], applied, want) in rows {
            assert_eq!(
                reload_summary(added, changed, removed, orphaned, adopted, lanes, applied),
                want
            );
        }

        // The daemon mints this line and `afkd top` passes it through verbatim, so it is held
        // to the status line's grammar at its source (`afkd_tui::notice`): a subject-first
        // report, `·` the one separator, no parenthetical, no period, one line — over every
        // branch: each verdict alone and all together, lanes 0/1/2, both arms.
        let mixes = [
            [0, 0, 0, 0, 0],
            [1, 0, 0, 0, 0],
            [0, 1, 0, 0, 0],
            [0, 0, 1, 0, 0],
            [0, 0, 0, 1, 0],
            [0, 0, 0, 0, 1],
            [3, 12, 1, 2, 1],
        ];
        for [added, changed, removed, orphaned, adopted] in mixes {
            for lanes in [0, 1, 2] {
                for applied in [false, true] {
                    let line =
                        reload_summary(added, changed, removed, orphaned, adopted, lanes, applied);
                    assert!(line.starts_with("Config reloaded · "), "{line:?}");
                    assert!(!line.contains('('), "no parenthetical: {line:?}");
                    assert!(!line.contains(" - "), "`·` is the one separator: {line:?}");
                    assert!(!line.contains(':'), "no colon separator: {line:?}");
                    assert!(!line.ends_with('.'), "no period: {line:?}");
                    assert!(!line.contains('\n'), "one line: {line:?}");
                }
            }
        }
    }

    // --- ADR-0070 fan-out: the reload build binds the SAME observer boot does ---------

    // The probe below is `engine::testutil`'s shared recorder with `recording_next_run()`
    // opted in — off by default because a drive loop emits the countdown every beat. It
    // records the two trigger-origin report kinds a reload-added service must still reach
    // an attached client with: the next-run countdown (`Next Run`), bucketed to
    // presence because the fixture jitters the instant, and the trigger's own diagnostics
    // (a vendor poll/claim fault lands on `service_error`). Both travel through the SAME
    // per-service `ReportHandle` the build path stamps onto the trigger, so recording both
    // catches a future split between them.

    /// The one fixture both halves build from, shaped like a real config rather than a
    /// placeholder: services in a **package** on **jittered range** intervals, which is
    /// exactly the service that was observed silent (`lun::refine`, `poll_interval
    /// 1m..3m`), plus a fixed-cadence sibling so the countdown is asserted over more than
    /// one trigger shape.
    fn namespaced_fixture() -> Tree {
        vec![
            ("daemon.afkd", "\n\nimport \"lun\"\n".to_string()),
            (
                "lun/lun.afkd",
                r#"import "core"; import "core:interval"

                refine :: service(interval) {
                  every    1m~3m
                  work_dir "/repo"
                  on_run(run: core.Run) {
                    $ true
                  }
                }

                sweep :: service(interval) {
                  every    45s
                  work_dir "/repo"
                  on_run(run: core.Run) {
                    $ true
                  }
                }
                "#
                .to_string(),
            ),
        ]
    }

    /// Drive exactly one trigger beat of `recipe`. An already-stopped token makes the beat
    /// deterministic and instant: `IntervalTrigger::drive` reports its countdown *before*
    /// the wait (ADR-0070), and a born-stopped child token returns `Interrupted` from
    /// `wait_or_run_now` at once — so no run, no child process, and no sleeping.
    fn drive_one_beat(recipe: &SupervisedService) {
        let stop = StopToken::new();
        stop.stop();
        recipe
            .trigger
            .drive(recipe.runner.as_ref(), recipe.clock.as_ref(), &stop);
    }

    /// A pool controller for a reload call site, over an empty config: with no
    /// `instances auto` service it holds no pool, so `live_order` is plain config order
    /// and the hand-off is inert — exactly the shape every pre-existing reload test wants.
    fn test_autoscale(
        reporter: &Arc<HeadlessReporter>,
        control: &ControlSender,
        daemon: &Arc<DaemonLog>,
    ) -> Arc<Autoscale> {
        Autoscale::install(
            Arc::new(afkd_engine::report::NoopReporter) as Arc<dyn Reporter>,
            Arc::clone(reporter),
            control.clone(),
            Arc::clone(daemon),
            None,
            Arc::new(SystemClock),
            IDLE_COOL_DOWN,
            Arc::new(Config::default()),
        )
    }

    /// The recipes a **reload** hands the supervisor for `src`, built with `observer` as the
    /// build path's reporter. The config-of-record starts empty, so every service in `src`
    /// reconciles as *added* — the reload-added case the fan-out bug was about.
    fn reload_recipes(files: &Tree, observer: &Arc<dyn Reporter>) -> Vec<SupervisedService> {
        let (_dir, path) = write_tree(files);
        let daemon = Arc::new(DaemonLog::disabled());
        let reporter = Arc::new(HeadlessReporter::new(
            Arc::new(InterruptInbox::new()),
            Arc::new(SignalListener::install().expect("install")),
            Arc::clone(&daemon),
        ));
        let (control, control_rx) = control_channel();
        let mut cor = ConfigOfRecord::default();
        headless_reload(
            &path,
            &ChildProcessGroups::new(),
            &ActiveRuns::new(),
            &QueueRegistry::new(),
            &ProviderSettings::new(BTreeMap::new()),
            &control,
            &reporter,
            observer,
            &mut cor,
            LogFormat::Console,
            None,
            &daemon,
            &test_autoscale(&reporter, &control, &daemon),
            None,
        );
        // Drop the sender so the drain below terminates; the added services' `Insert`
        // commands carry the recipes the supervisor would arm, in config order.
        drop(control);
        control_rx
            .into_iter()
            .filter_map(|req| match req.command {
                ServiceControl::Insert(recipe) => Some(*recipe),
                _ => None,
            })
            .collect()
    }

    /// The recipes **boot** builds for `src` with the same observer — the reference path.
    fn boot_recipes(files: &Tree, observer: &Arc<dyn Reporter>) -> Vec<SupervisedService> {
        let config = load_tree(files);
        match build_first(
            &ProviderRegistry::builtin(),
            &config,
            None,
            Some(Arc::clone(observer)),
            LogFormat::Console,
        )
        .expect("builds")
        {
            FirstBuild::Ready { services, .. } => services,
            FirstBuild::Refused(why) => panic!("unexpected refusal: {why}"),
        }
    }

    #[test]
    fn a_reload_built_service_reports_to_the_same_reporter_as_a_boot_built_one() {
        // The drift guard: over ONE fixture, the reload build path and the start-up build
        // path must bind the same reporter, so a client sees the same trigger-origin
        // events either way. Compared probe-to-probe rather than against a hand-written
        // string — an edit to either call site fails here. Before the fix the reload half
        // recorded nothing (its services' `ReportHandle`s wrapped the bare
        // `HeadlessReporter`, which fans out to no client) while boot recorded a countdown.
        let reload_probe = Arc::new(RecordingReporter::new().recording_next_run());
        let boot_probe = Arc::new(RecordingReporter::new().recording_next_run());
        let reload_observer = Arc::clone(&reload_probe) as Arc<dyn Reporter>;
        let boot_observer = Arc::clone(&boot_probe) as Arc<dyn Reporter>;

        for recipe in reload_recipes(&namespaced_fixture(), &reload_observer) {
            drive_one_beat(&recipe);
        }
        for recipe in boot_recipes(&namespaced_fixture(), &boot_observer) {
            drive_one_beat(&recipe);
        }

        let boot = boot_probe.snapshot();
        assert_eq!(
            reload_probe.snapshot(),
            boot,
            "a reload-built service must report through the same observer a boot-built one does",
        );
        assert_eq!(
            boot,
            vec![
                "next_run:lun.refine:some".to_string(),
                "next_run:lun.sweep:some".to_string(),
            ],
            "the shared value must be the namespaced services' countdowns, not nothing",
        );
    }

    /// A sibling service is always present so "the changed one" is picked out of a set
    /// rather than being the whole config.
    fn drift_fixture(autostart: bool, init: &str) -> Tree {
        vec![
            ("daemon.afkd", "\n\nimport \"infra\"\n".to_string()),
            (
                "infra/infra.afkd",
                format!(
                    r#"import "core"; import "core:interval"

                    keeper :: service(interval) {{
                      every    1m~3m
                      work_dir "/repo"
                      on_run(run: core.Run) {{
                        $ true
                      }}
                    }}

                    mongo :: service(interval) {{
                      every     45s
                      work_dir  "/repo"
                      autostart {autostart}
                      on_start() {{
                        $ {init}
                      }}
                      on_run(run: core.Run) {{
                        $ mongosh --quiet --eval 'db.serverStatus().uptime'
                      }}
                    }}
                    "#
                ),
            ),
        ]
    }

    const OLD_INIT: &str = "docker start lunchbox-mongodb";
    const NEW_INIT: &str =
        "docker start lunchbox-mongodb 2>/dev/null || docker run --name lunchbox-mongodb \
         -p 27017:27017 -d mongo:7 --replSet rs0";

    /// Reload `old` onto `new` with `running` marked as the running set over a **real**
    /// `DaemonLog`, and hand back every supervisor command the apply path emitted, labelled
    /// `Variant:name` (the recipe itself is opaque trait objects), beside the lines the
    /// reload wrote to the log. `running` is armed through the real reporter, then `prep`
    /// drives any further lifecycle edges on that same reporter (a force-abandon, a
    /// reclaim, the drain) before the reload runs, so the poison set the apply path
    /// consults is built exactly as the daemon builds it.
    fn reload_run(
        old: &Tree,
        new: &Tree,
        running: &[&str],
        prep: impl FnOnce(&HeadlessReporter),
    ) -> (Vec<String>, Vec<String>) {
        let (dir, path) = write_tree(new);
        let daemon = Arc::new(DaemonLog::start(
            dir.path(),
            LogFormat::Console,
            Arc::new(SystemLogClock::new()),
        ));
        let reporter = Arc::new(HeadlessReporter::new(
            Arc::new(InterruptInbox::new()),
            Arc::new(SignalListener::install().expect("install")),
            Arc::clone(&daemon),
        ));
        // The real running-set mutator, so the snapshot the apply path reads is built the
        // way the daemon builds it. (A *crashed* service is the same input here: its
        // `service_crashed` edge removes the name from this very set.)
        for name in running {
            reporter.service_armed(name);
        }
        prep(&reporter);
        let (control, control_rx) = control_channel();
        let mut cor = ConfigOfRecord {
            config: load_installed(old),
            ..ConfigOfRecord::default()
        };
        let observer = Arc::new(RecordingReporter::new().recording_next_run()) as Arc<dyn Reporter>;
        headless_reload(
            &path,
            &ChildProcessGroups::new(),
            &ActiveRuns::new(),
            &QueueRegistry::new(),
            &ProviderSettings::new(BTreeMap::new()),
            &control,
            &reporter,
            &observer,
            &mut cor,
            LogFormat::Console,
            None,
            &daemon,
            &test_autoscale(&reporter, &control, &daemon),
            None,
        );
        drop(control);
        let commands = control_rx
            .into_iter()
            .map(|req| match req.command {
                ServiceControl::Insert(svc) => format!("Insert:{}", svc.name),
                ServiceControl::Restage { name, .. } => format!("Restage:{name}"),
                ServiceControl::Start { name, .. } => format!("Start:{name}"),
                ServiceControl::Stop(name) => format!("Stop:{name}"),
                ServiceControl::Restart { name } => format!("Restart:{name}"),
                other => format!("{other:?}"),
            })
            .collect();
        (commands, daemon_log_lines(dir.path()))
    }

    /// Reload `src` onto `cor` through the real `headless_reload`, over a `queues` registry
    /// the caller **retains** across generations exactly as the daemon retains it. What
    /// this harness leaves behind is that registry's own state: a lane's live capacity is only
    /// observable on a registry that outlives the call, which is why the other reload
    /// harnesses (each handing in a throwaway) cannot see it.
    fn reload_over(queues: &Arc<QueueRegistry>, cor: &mut ConfigOfRecord, src: &str) {
        let (_dir, path) = write_tree(&main_file(src));
        let daemon = Arc::new(DaemonLog::disabled());
        let reporter = Arc::new(HeadlessReporter::new(
            Arc::new(InterruptInbox::new()),
            Arc::new(SignalListener::install().expect("install")),
            Arc::clone(&daemon),
        ));
        // Held, not dropped: the apply path sends the added service's `Insert` down this
        // channel, and this harness reads the registry rather than the commands.
        let (control, _control_rx) = control_channel();
        let observer = Arc::new(RecordingReporter::new()) as Arc<dyn Reporter>;
        headless_reload(
            &path,
            &ChildProcessGroups::new(),
            &ActiveRuns::new(),
            queues,
            &ProviderSettings::new(BTreeMap::new()),
            &control,
            &reporter,
            &observer,
            cor,
            LogFormat::Console,
            None,
            &daemon,
            &test_autoscale(&reporter, &control, &daemon),
            None,
        );
    }

    /// [`lane_src`] with the service's body confined, so `select_confiner` picks a confiner
    /// the chokepoint `reload_over` hands in was never started with — the reload the build
    /// **refuses**, keeping last-good.
    fn confined_lane_src(declaration: &str) -> String {
        format!(
            "import \"core\"; import \"core:interval\"\n\n\
             jail :: sandbox {{ network none; read_write [ \"/repo\" ] }}\n\n\
             {declaration}\n\n\
             builder :: service(interval) {{\n\
             \x20 every    1m\n\
             \x20 queue    heavy\n\
             \x20 priority high\n\
             \x20 sandbox  jail\n\
             \x20 on_run(run: core.Run) {{\n\
             \x20   $ ./build.sh\n\
             \x20 }}\n\
             }}\n"
        )
    }

    #[test]
    fn an_applied_reload_moves_the_live_lane() {
        // The reload half of the declared capacity, observed end to end on the registry the
        // daemon retains: an applied reload moves the live lane, a reload that fails to
        // load or is refused leaves it exactly where it was, and one that drops the key
        // puts the lane back to 1. Every generation goes through the real
        // `behaves_the_same` fast path rather than around it — the sibling test above
        // pins why the edit cannot be swallowed there, this one pins that the applied arm
        // is what moves the slot.
        let queues = QueueRegistry::new();
        let mut cor = ConfigOfRecord {
            config: load_installed(&main_file(&lane_src("heavy :: queue"))),
            ..ConfigOfRecord::default()
        };
        let capacity = || queues.slot("heavy").capacity();
        assert_eq!(capacity(), 1, "a lane starts one run wide");

        // Applied: the only edit is the declaration's body, and the live lane moves.
        reload_over(
            &queues,
            &mut cor,
            &lane_src("heavy :: queue { capacity 3 }"),
        );
        assert_eq!(
            capacity(),
            3,
            "an applied reload never reached the live lane"
        );

        // Fails to load: last-good is kept, so is the lane — even though the file it
        // could not parse asks for a different capacity.
        reload_over(
            &queues,
            &mut cor,
            &format!(
                "import \"core:interval\"\n{}\nbroken :: service(interval) {{",
                lane_src("heavy :: queue { capacity 5 }")
            ),
        );
        assert_eq!(capacity(), 3, "a reload that failed to load moved the lane");

        // Refused: the build never runs, for the same reason.
        reload_over(
            &queues,
            &mut cor,
            &confined_lane_src("heavy :: queue { capacity 9 }"),
        );
        assert_eq!(capacity(), 3, "a refused reload moved the lane");

        // The key dropped: `apply_capacity` writes every declared lane, so the lane
        // goes back to the default rather than keeping the capacity it was last given.
        reload_over(&queues, &mut cor, &lane_src("heavy :: queue"));
        assert_eq!(capacity(), 1, "dropping the key left the lane widened");
    }

    /// A raw client on the host socket at `sock`, handshaken and read past its welcome and
    /// seed, with a read timeout so a missing frame fails the test rather than hanging it.
    fn attached_client(sock: &Path) -> io::BufReader<std::os::unix::net::UnixStream> {
        use std::io::Write;
        let stream = std::os::unix::net::UnixStream::connect(sock).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("timeout");
        let mut hello = crate::proto::to_line(&crate::proto::Handshake::Hello {
            proto: crate::proto::PROTO_VERSION,
            password: None,
        });
        hello.push('\n');
        (&stream).write_all(hello.as_bytes()).expect("hello");
        let mut client = io::BufReader::new(stream);
        let _welcome = next_line(&mut client);
        let _snapshot = next_line(&mut client);
        client
    }

    /// The next frame line `client` reads, without its newline.
    fn next_line(client: &mut io::BufReader<std::os::unix::net::UnixStream>) -> String {
        use std::io::BufRead;
        let mut line = String::new();
        client
            .read_line(&mut line)
            .expect("a line before the timeout");
        line.trim_end().to_string()
    }

    /// The wire line of the lane frame naming `queue` at `capacity`.
    fn lane_frame(queue: &str, capacity: u32) -> String {
        crate::proto::to_line(&crate::proto::Frame::Meta(
            crate::proto::Meta::QueueCapacity {
                queue: queue.into(),
                capacity,
            },
        ))
    }

    #[test]
    fn a_no_op_reload_tells_the_operator_and_the_clients_which_lane_it_reset() {
        // The reset is never *silent*. The reload's own verdict counters
        // stay honest — they count **services**, and a lane is not a service — so the lane
        // rides the verdict as its own trailing clause, beside a `log_detail` line (stderr +
        // the daemon log, where `BIND_RESTART_NOTICE` already puts "the reload did a thing
        // the verdicts do not count") and one `Meta::QueueCapacity` per moved lane to
        // every attached client. The clause is what an operator actually reads: the verdict
        // lands in the same millisecond as the lane frame, and a footer holds one line.
        //
        // Driven through a real `SocketHost` with a real client attached, over the retained
        // registry, on the **no-op fast path** — the arm the runtime widen introduced, where
        // both of the fast path's predicates compare two config documents that are
        // byte-identical, so the re-assert only lands because it was hoisted over the `if`.
        let home = tempfile::TempDir::new().unwrap();
        let daemon = Arc::new(DaemonLog::start(
            home.path(),
            LogFormat::Console,
            Arc::new(SystemLogClock::new()),
        ));
        let src = lane_src("heavy :: queue { capacity 2 }");
        let (dir, path) = write_tree(&main_file(&src));
        let reporter = Arc::new(HeadlessReporter::new(
            Arc::new(InterruptInbox::new()),
            Arc::new(SignalListener::install().expect("install")),
            Arc::clone(&daemon),
        ));
        let (control, _control_rx) = control_channel();
        let observer = Arc::new(RecordingReporter::new()) as Arc<dyn Reporter>;
        let sock = dir.path().join("sock");
        let host = SocketHost::start(
            &sock,
            control.clone(),
            Arc::new(|| {}),
            &[],
            None,
            None,
            None,
        )
        .expect("the host binds");
        let queues = QueueRegistry::new();
        queues.apply_capacity(&load_src(&src).queues);
        assert_eq!(queues.slot("heavy").capacity(), 2, "the declared capacity");
        let mut client = attached_client(&sock);

        let mut cor = ConfigOfRecord {
            config: load_installed(&main_file(&src)),
            ..ConfigOfRecord::default()
        };
        let reload = |queues: &Arc<QueueRegistry>, cor: &mut ConfigOfRecord| {
            headless_reload(
                &path,
                &ChildProcessGroups::new(),
                &ActiveRuns::new(),
                queues,
                &ProviderSettings::new(BTreeMap::new()),
                &control,
                &reporter,
                &observer,
                cor,
                LogFormat::Console,
                Some(&host),
                &daemon,
                &test_autoscale(&reporter, &control, &daemon),
                None,
            );
        };

        // The operator widened the lane from `afkd top`; the file is untouched.
        queues.slot("heavy").set_capacity(5);
        reload(&queues, &mut cor);
        assert_eq!(queues.slot("heavy").capacity(), 2, "the reload reset it");

        // Exactly one lane frame, naming the lane and the capacity it now holds — and it
        // arrives **before** the reload's own verdict, which counts no service (none moved)
        // but says the lane was put back.
        assert_eq!(
            next_line(&mut client),
            lane_frame("heavy", 2),
            "the moved lane reaches the attached client"
        );
        let verdict = next_line(&mut client);
        assert!(
            verdict.contains(
                "\"message\":\"Config reloaded · 1 queue restored to declared capacity\""
            ),
            "the verdict carries the lane fact: {verdict}"
        );
        let lines = daemon_log_lines(home.path());
        assert!(
            lines
                .iter()
                .any(|l| l.contains("queue `heavy` capacity back to the declared 2 (was 5)")),
            "the operator is told which lane was reset and from what: {lines:?}"
        );

        // …and a second, immediately following, identical reload broadcasts **nothing**:
        // only lanes that actually *moved* are narrated, so a routine reload does not flash
        // a line per declared lane on every attached dashboard beside its verdict. The next
        // frame the client reads is that second reload's verdict, not a lane frame.
        let before = daemon_log_lines(home.path()).len();
        reload(&queues, &mut cor);
        let verdict = next_line(&mut client);
        assert!(
            verdict.contains("\"meta\":\"reloaded\""),
            "nothing was broadcast between the two verdicts: {verdict}"
        );
        assert!(
            verdict.contains(&reload_summary(0, 0, 0, 0, 0, 0, false)),
            "with nothing moved, the verdict is the all-zero no-op wording: {verdict}"
        );
        let after = daemon_log_lines(home.path());
        assert!(
            !after[before..]
                .iter()
                .any(|l| l.contains("capacity back to the declared")),
            "an unmoved lane is not narrated either: {:?}",
            &after[before..]
        );
        drop(host);
    }

    #[test]
    fn an_afkd_queue_step_broadcasts_and_is_audited() {
        // ADR-0052 §11 end to end, on the reporter chain a daemon really builds
        // (`BroadcastReporter { HeadlessReporter }`) with a real client attached:
        //
        // - The change is on the control transcript, naming the **service** whose body
        //   made it, the lane and the effective capacity — "a service body did it" is the
        //   answer that is hardest to guess and cheapest to log — in the very wording an
        //   operator's `+` leaves (the shared `queue_capacity_label`).
        // - the capacity reaches every attached dashboard as the same `Meta::QueueCapacity`
        //   frame `+` sends, or two operators disagree about one lane.
        let home = tempfile::TempDir::new().unwrap();
        let daemon = Arc::new(DaemonLog::start(
            home.path(),
            LogFormat::Console,
            Arc::new(SystemLogClock::new()),
        ));
        let queues = QueueRegistry::new();
        queues.apply_capacity(&load_src(&lane_src("heavy :: queue { capacity 2 }")).queues);
        let reporter = Arc::new(lane_reporter(&queues, Arc::clone(&daemon)));
        let (control, _control_rx) = control_channel();
        let sock = home.path().join("sock");
        let host = SocketHost::start(
            &sock,
            control,
            Arc::new(|| {}),
            &[],
            None,
            None,
            Some(Arc::clone(&daemon)),
        )
        .expect("the host binds");
        host.set_lanes(Arc::clone(&queues));
        // The reporter the supervisor is actually given: the broadcaster wrapping the
        // headless one, so the step's hop travels the production chain.
        let observer = host.reporter(
            Arc::clone(&reporter) as Arc<dyn Reporter>,
            Arc::new(crate::reconcile::OrphanStash::default()),
        );
        let mut client = attached_client(&sock);

        // The release body runs `afkd_queue heavy { capacity 5 }`.
        observer.queue_capacity_requested("媒体.release", "heavy", 5);
        assert_eq!(queues.slot("heavy").capacity(), 5, "the live lane moved");
        assert_eq!(
            next_line(&mut client),
            lane_frame("heavy", 5),
            "a body-set capacity must reach an attached dashboard exactly as an operator's does"
        );
        let audited = format!(
            "control from service 媒体.release: {}",
            crate::host::queue_capacity_label("heavy", 5)
        );
        let lines = daemon_log_lines(home.path());
        assert!(
            lines.iter().any(|l| l.contains(&audited)),
            "the transcript must name the service, the lane and the capacity: {lines:?}"
        );
        drop(host);
    }

    /// A reload over a **live `instances auto` pool**, through the real `headless_reload`
    /// with a real `SocketHost` attached, returning the order the broadcast left in the
    /// host's seed registry — the very list a late attach snapshots, and the same one the
    /// `Meta::Reloaded` frame carries to every attached client.
    fn reload_order_with_a_live_ephemeral(old_src: &str, new_src: &str) -> Vec<String> {
        let (dir, path) = write_tree(&main_file(new_src));
        let daemon = Arc::new(DaemonLog::disabled());
        let reporter = Arc::new(HeadlessReporter::new(
            Arc::new(InterruptInbox::new()),
            Arc::new(SignalListener::install().expect("install")),
            Arc::clone(&daemon),
        ));
        let (control, _control_rx) = control_channel();
        let old = load_installed(&main_file(old_src));
        // The daemon's own boot seed, in config order — what the registry starts as.
        let registry = sandbox_registry(&old.sandboxes);
        let seed: Vec<ServiceState> = old
            .services
            .iter()
            .map(|svc| service_state(&old, svc, &registry, &ProviderRegistry::builtin()))
            .collect();
        let host = SocketHost::start(
            &dir.path().join("sock"),
            control.clone(),
            Arc::new(|| {}),
            &seed,
            None,
            None,
            None,
        )
        .expect("the host binds");

        // The card the pool's mint already pushed: a full seed under the copy's name, at
        // its spliced position — the registry state a reload finds a grown pool in.
        let copy = ServiceState {
            name: "bosse.1".to_string(),
            ..seed
                .iter()
                .find(|s| s.name == "bosse.0")
                .expect("the fixture defines the base")
                .clone()
        };
        host.broadcast_spawned(
            copy,
            vec![
                "bosse.0".to_string(),
                "bosse.1".to_string(),
                "zulu".to_string(),
            ],
        );

        // A controller holding a live grown copy, exactly as a running pool would.
        let autoscale = Autoscale::install(
            Arc::new(afkd_engine::report::NoopReporter) as Arc<dyn Reporter>,
            Arc::clone(&reporter),
            control.clone(),
            Arc::clone(&daemon),
            None,
            Arc::new(SystemClock),
            IDLE_COOL_DOWN,
            Arc::new(old.clone()),
        );
        for name in ["bosse.0", "bosse.1"] {
            autoscale.service_armed(name);
            reporter.service_armed(name);
        }
        let mut cor = ConfigOfRecord {
            config: old,
            ..ConfigOfRecord::default()
        };
        let observer = Arc::new(RecordingReporter::new()) as Arc<dyn Reporter>;
        headless_reload(
            &path,
            &ChildProcessGroups::new(),
            &ActiveRuns::new(),
            &QueueRegistry::new(),
            &ProviderSettings::new(BTreeMap::new()),
            &control,
            &reporter,
            &observer,
            &mut cor,
            LogFormat::Console,
            Some(&host),
            &daemon,
            &autoscale,
            None,
        );
        host.registry_order()
    }

    /// The config a live pool reloads from and onto: an `instances auto` base with an
    /// alphabetically-later sibling, so "spliced after its base" and "appended at the end"
    /// are different answers.
    fn pooled_pair(every: &str) -> String {
        format!(
            r#"import "core"; import "core:interval"

            bosse :: service(interval) {{
              every     {every}
              instances auto
              on_run(run: core.Run) {{
                $ true
              }}
            }}

            zulu :: service(interval) {{
              every 9m
              on_run(run: core.Run) {{
                $ true
              }}
            }}
            "#
        )
    }

    #[test]
    fn a_reload_keeps_a_live_pool_copy_beside_its_base_in_the_broadcast_order() {
        // ADR-0047 + ADR-0066: a grown copy appears in no config, and `config_order_rank`
        // scores a name the order never lists `usize::MAX` — **last**. So an order read off
        // `new.services` alone would let one unrelated reload sweep the whole pool to the
        // bottom of every dashboard *and* of the daemon's own attach registry. The reload
        // splices each live ephemeral in directly after its base instead.
        assert_eq!(
            reload_order_with_a_live_ephemeral(&pooled_pair("50ms"), &pooled_pair("5m")),
            ["bosse.0", "bosse.1", "zulu"],
            "the grown copy sorts beside its base, not after `zulu`",
        );
    }

    /// A reload through the real `headless_reload` with a real `SocketHost` attached,
    /// handing back the host's seed registry **entries** — the very cards a *late* attach
    /// snapshots, where [`reload_order_with_a_live_ephemeral`] hands back only their names.
    /// No pool and no live copy: the question here is what a surviving service's card reads
    /// after the reload, not where it sorts.
    fn reload_cards_with_a_live_host(old: &Tree, new: &Tree) -> Vec<ServiceState> {
        let (dir, path) = write_tree(new);
        let daemon = Arc::new(DaemonLog::disabled());
        let reporter = Arc::new(HeadlessReporter::new(
            Arc::new(InterruptInbox::new()),
            Arc::new(SignalListener::install().expect("install")),
            Arc::clone(&daemon),
        ));
        let (control, _control_rx) = control_channel();
        let old = load_installed(old);
        // The daemon's own boot seed, in config order — what the registry starts as.
        let registry = sandbox_registry(&old.sandboxes);
        let seed: Vec<ServiceState> = old
            .services
            .iter()
            .map(|svc| service_state(&old, svc, &registry, &ProviderRegistry::builtin()))
            .collect();
        let host = SocketHost::start(
            &dir.path().join("sock"),
            control.clone(),
            Arc::new(|| {}),
            &seed,
            None,
            None,
            None,
        )
        .expect("the host binds");
        let mut cor = ConfigOfRecord {
            config: old,
            ..ConfigOfRecord::default()
        };
        let observer = Arc::new(RecordingReporter::new()) as Arc<dyn Reporter>;
        headless_reload(
            &path,
            &ChildProcessGroups::new(),
            &ActiveRuns::new(),
            &QueueRegistry::new(),
            &ProviderSettings::new(BTreeMap::new()),
            &control,
            &reporter,
            &observer,
            &mut cor,
            LogFormat::Console,
            Some(&host),
            &daemon,
            &test_autoscale(&reporter, &control, &daemon),
            None,
        );
        host.registry_cards()
    }

    #[test]
    fn both_attach_paths_read_the_same_description() {
        // A client attached **across** the reload and one attaching
        // **after** it must read the same sentence. The two are not two rendering functions
        // but two timelines, so the test pairs the two seams that carry them over one
        // shared fixture, rather than two hand-written expected strings:
        //
        //  - attached-across is `wire_drift(&old, &new, &[])`. That vector *is* the
        //    broadcast payload — `headless_reload` computes it as `wire_changed` and hands
        //    exactly it to `broadcast_reload_result` as the `Reloaded.changed` cards an
        //    attached client folds.
        //  - late-attach is `reload_cards_with_a_live_host`'s registry card, which is what
        //    `SocketHost` hands a client that connects after the reload — the cosmetic edit
        //    has to land there and not merely on the broadcast frame, which is what the fast
        //    path once denied it by returning before any broadcast at all.
        let old_src = cosmetic_fixture(Some("🚀"), None);
        let new_src = cosmetic_fixture(Some("🚀"), Some(ADVERSARIAL_DESCRIPTION));

        let broadcast = wire_drift(
            &load_tree(&old_src),
            &load_tree(&new_src),
            &[],
            &ProviderRegistry::builtin(),
        );
        let registry = reload_cards_with_a_live_host(&old_src, &new_src);
        let card = |cards: &[ServiceState], name: &str| {
            cards
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("`{name}` is in the set: {:?}", drifted_names(cards)))
                .clone()
        };

        let across = card(&broadcast, "lun.refine").description;
        let after = card(&registry, "lun.refine").description;
        assert_eq!(
            across, after,
            "the two attach roads must read one sentence, or the page says different \
             things depending on when you opened it",
        );
        // …and that one sentence is the one the operator wrote: the doubled interior space
        // and the wide glyphs survive un-trimmed and un-collapsed on both roads.
        assert_eq!(across, ADVERSARIAL_DESCRIPTION);

        // The controls: neither sibling was described, so both read `""` on the road that
        // carries them — the untouched siblings never drift at all, so only the registry
        // (which holds every service) can speak for them.
        for name in ["lun.sweep", "keeper"] {
            assert_eq!(
                card(&registry, name).description,
                "",
                "`{name}` names no description, so its card draws no band",
            );
        }
        assert_eq!(
            drifted_names(&broadcast),
            ["lun.refine"],
            "…and neither sibling is even pushed",
        );
    }

    #[test]
    fn a_cosmetic_only_reload_falls_through_the_fast_path_without_staging() {
        // The gate itself, through the real `headless_reload`: a cosmetic-only edit must
        // *stop* taking the fast path — it is applied, counted and named — while restaging
        // nothing, because the engine's recipe has no icon and no rendered cadence in it.
        // The running service keeps running on the recipe it was armed with.
        let running = ["lun.refine"];
        for (what, old, new) in [
            (
                "an added icon",
                cosmetic_fixture(None, None),
                cosmetic_fixture(Some("🚀"), None),
            ),
            (
                "an added description",
                cosmetic_fixture(Some("🚀"), None),
                cosmetic_fixture(Some("🚀"), Some(ADVERSARIAL_DESCRIPTION)),
            ),
        ] {
            let (commands, log) = reload_run(&old, &new, &running, |_| {});
            assert!(
                log.iter().any(|l| l
                    .contains("Service `lun.refine` display changed; applied (no restart needed)")),
                "{what} must name the service it repainted; log={log:?}",
            );
            assert!(
                log.iter()
                    .any(|l| l.contains("Config reloaded · 1 changed")),
                "{what} must be counted — the summary is what claimed nothing happened; \
                 log={log:?}",
            );
            assert!(
                commands.is_empty(),
                "{what} must restage nothing: a recolour is not a recipe change; \
                 commands={commands:?}",
            );
            assert!(
                !log.iter().any(|l| l.contains("staged (restart to adopt)")),
                "{what} must raise no stale marker; log={log:?}",
            );
        }
        // The control: a genuine no-op still short-circuits, and says so — a phantom
        // wire drift for a config compared against a comment-only rewrite of itself would
        // break it.
        let src = cosmetic_fixture(Some("🚀"), None);
        let (commands, log) = reload_run(
            &src,
            &edit_main(&src, |main| {
                format!("// the operator reflowed a comment\n{main}\n")
            }),
            &running,
            |_| {},
        );
        assert!(
            log.iter()
                .any(|l| l.contains("Config reloaded · no changes")),
            "a comment-only edit still takes the fast path; log={log:?}",
        );
        assert!(
            !log.iter().any(|l| l.contains("display changed")),
            "…and names nothing as repainted; log={log:?}",
        );
        assert!(commands.is_empty(), "commands={commands:?}");
        // The other family: a top-level edit no service's effective definition reaches (an
        // agent nothing sends to) *is* applied — the config-of-record swaps — so it must not
        // claim "no changes".
        let (commands, log) = reload_run(
            &src,
            &edit_main(&src, |main| {
                format!("import \"vendor:claude\"\n{main}\nspare :: agent(claude) {{\n  model \"opus\"\n}}\n")
            }),
            &running,
            |_| {},
        );
        assert!(
            log.iter()
                .any(|l| l.contains("Config reloaded · no service changes")),
            "a top-level-only edit reached the applied arm, so it must not deny the edit; \
             log={log:?}",
        );
        assert!(commands.is_empty(), "commands={commands:?}");
    }

    /// The `daemon.log` this run wrote, one entry per line (the stamp prefix included —
    /// assertions needle on the message).
    fn daemon_log_lines(home: &Path) -> Vec<String> {
        std::fs::read_to_string(home.join(crate::paths::DAEMON_LOG_FILENAME))
            .expect("the daemon log exists")
            .lines()
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn service_abandoned_logs_a_distinct_verb_and_the_reclaim_clears_it() {
        // The missing override, through the **real** reporter over a real `DaemonLog` and a
        // real `StatusHandle` — no double. Before this, a force-abandon took the trait's
        // no-op default, so daemon.log said nothing at all and `afkd status` kept showing
        // the service on its last live value (`idle`) while it sat poisoned. The verb is
        // deliberately distinct from `crashed`, so a transcript tells a re-armable init
        // fault from a poisoned abandon.
        let home = tempfile::TempDir::new().unwrap();
        let daemon = Arc::new(DaemonLog::start(
            home.path(),
            LogFormat::Console,
            Arc::new(SystemLogClock::new()),
        ));
        let reporter = HeadlessReporter::new(
            Arc::new(InterruptInbox::new()),
            Arc::new(SignalListener::install().expect("install")),
            Arc::clone(&daemon),
        );
        let status_path = home.path().join(crate::paths::STATUS_FILENAME);
        reporter.set_status(Arc::new(StatusHandle::new(
            status_path.clone(),
            &home.path().join("afkd.conf"),
            &["lunchbox.printouts".to_string()],
        )));
        let state_of = || {
            let json: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&status_path).expect("status"))
                    .expect("valid json");
            json["services"][0]["state"].as_str().unwrap().to_string()
        };

        reporter.service_armed("lunchbox.printouts");
        assert_eq!(
            state_of(),
            "idle",
            "the live value the abandon must move off"
        );

        reporter.service_abandoned("lunchbox.printouts", FORCE_ABANDON_REASON);
        let lines = daemon_log_lines(home.path());
        let abandoned: Vec<&String> = lines
            .iter()
            .filter(|l| l.contains("service lunchbox.printouts: abandoned"))
            .collect();
        assert_eq!(
            abandoned.len(),
            1,
            "exactly one abandon line, carrying its reason; log={lines:?}"
        );
        assert!(
            abandoned[0].contains(FORCE_ABANDON_REASON),
            "the line carries the poison reason verbatim: {}",
            abandoned[0]
        );
        assert!(
            !lines.iter().any(|l| l.contains(": crashed")),
            "a distinct verb: an abandon is not logged as a plain crash; log={lines:?}"
        );
        assert_eq!(
            state_of(),
            "crashed",
            "`afkd status` moves off its last live value onto the coarse `crashed` state the \
             wire folds an abandon to",
        );
        assert!(
            reporter.is_poisoned("lunchbox.printouts"),
            "the reload wording's poison set carries the name",
        );
        assert!(
            reporter.running_snapshot().contains("lunchbox.printouts"),
            "and it stays 'running': the leaked thread is alive, so a config-removed one is \
             an orphan, not a drop",
        );

        // The reclaim: the abandoned thread joined, so the supervisor parks the service.
        reporter.service_paused("lunchbox.printouts", true);
        let lines = daemon_log_lines(home.path());
        assert!(
            lines
                .iter()
                .any(|l| l.contains("service lunchbox.printouts: stopped")),
            "the reclaim writes the ordinary stopped line; log={lines:?}"
        );
        assert_eq!(state_of(), "stopped", "…and `afkd status` follows it");
        assert!(
            !reporter.is_poisoned("lunchbox.printouts"),
            "the poison lifts with the thread",
        );
    }

    #[test]
    fn a_reload_while_quitting_is_refused() {
        // A SIGHUP, or a reload queued just before the drain edge, reaches the reload path
        // after the daemon began quitting: nothing is reconciled — the drift that would
        // otherwise restage `infra.mongo` sends no control — and the refusal is logged.
        let (commands, log) = reload_run(
            &drift_fixture(false, OLD_INIT),
            &drift_fixture(false, NEW_INIT),
            &["infra.keeper"],
            |reporter| reporter.draining(),
        );
        assert_eq!(
            commands,
            Vec::<String>::new(),
            "a quitting daemon reconciles nothing"
        );
        assert!(
            log.iter()
                .any(|line| line.contains("reload refused: the daemon is shutting down")),
            "the daemon log carries the refusal: {log:?}",
        );
    }

    #[test]
    fn a_reload_sends_the_supervisor_exactly_these_commands() {
        // The whole bug each row guards is a *missing* (or extra) wire message, so the
        // assertion is over the drained control channel, not over `Reconcile`'s verdicts.
        let renamed: Tree = drift_fixture(true, OLD_INIT)
            .into_iter()
            .map(|(rel, text)| (rel, text.replace("mongo ::", "discuss ::")))
            .collect();
        type Names = &'static [&'static str];
        let rows: [(&str, Tree, Tree, Names, Names); 6] = [
            // A service that drifted while NOT running is in `changed` and in none of
            // `added`/`stale`/`orphaned`/`dropped`; the parked entry is staged onto its new
            // recipe, or it keeps its boot-time one until the daemon restarts.
            (
                "a changed non-running service",
                drift_fixture(false, OLD_INIT),
                drift_fixture(false, NEW_INIT),
                &["infra.keeper"],
                &["Restage:infra.mongo"],
            ),
            // A reload is not a start trigger: `autostart` is honored at boot (`arm_all`)
            // and nowhere else — not for one that merely drifted while parked…
            (
                "a changed non-running autostart service",
                drift_fixture(true, OLD_INIT),
                drift_fixture(true, NEW_INIT),
                &["infra.keeper"],
                &["Restage:infra.mongo"],
            ),
            // …and not for an `added` one: the add is an `Insert` and nothing else; a later
            // `Start` from the operator is what arms it.
            (
                "an added autostart service",
                main_file("\n"),
                drift_fixture(true, OLD_INIT),
                &[],
                &["Insert:infra.keeper", "Insert:infra.mongo"],
            ),
            // A rename is a remove plus an add: one parked `Insert` for the new name (not a
            // second live instance polling the same board) and nothing at all for the orphan,
            // whose run is its own.
            (
                "a rename of a running service",
                drift_fixture(true, OLD_INIT),
                renamed,
                &["infra.keeper", "infra.mongo"],
                &["Insert:infra.discuss"],
            ),
            // ADR-0028's never-bounce rule: one `Restage`, and no `Stop`/`Start`/`Restart`
            // on an in-flight instance.
            (
                "a changed running service",
                drift_fixture(false, OLD_INIT),
                drift_fixture(false, NEW_INIT),
                &["infra.keeper", "infra.mongo"],
                &["Restage:infra.mongo"],
            ),
            // An autostart-only flip is `changed` but never `stale`, so the non-running arm
            // keys on the running set rather than on `changed - stale`.
            (
                "an autostart-only flip on a running service",
                drift_fixture(false, OLD_INIT),
                drift_fixture(true, OLD_INIT),
                &["infra.keeper", "infra.mongo"],
                &[],
            ),
        ];
        for (what, old, new, running, want) in rows {
            let (commands, _) = reload_run(&old, &new, running, |_| {});
            assert_eq!(commands, want, "{what}");
        }
    }

    #[test]
    fn a_reload_tells_a_poisoned_service_it_adopts_when_its_thread_finishes() {
        // The advice that could not be taken: `staged (restart to adopt)` for a service whose
        // every re-arm the daemon refuses. Three legs over ONE drift fixture, so the wording
        // is read off the same input and only the service's lifecycle differs.
        let (old, new) = (drift_fixture(true, OLD_INIT), drift_fixture(true, NEW_INIT));
        let running = ["infra.keeper", "infra.mongo"];
        const POISON_LINE: &str = "staged, but the service is force-abandoned — it adopts the \
                                   new config once its thread finishes";

        // 1. Plainly running: today's wording, the control.
        let (commands, log) = reload_run(&old, &new, &running, |_| {});
        assert_eq!(commands, vec!["Restage:infra.mongo".to_string()]);
        assert!(
            log.iter().any(|l| l.contains("staged (restart to adopt)")),
            "a re-armable running service still hears the ordinary advice; log={log:?}"
        );

        // 2. Force-abandoned: the staging is unchanged (and it landed in `stale` at all, which
        // proves the name stayed in `running_snapshot`), but the advice names what it can
        // actually do — wait for the thread.
        let (commands, log) = reload_run(&old, &new, &running, |r| {
            r.service_abandoned("infra.mongo", FORCE_ABANDON_REASON);
        });
        assert_eq!(
            commands,
            vec!["Restage:infra.mongo".to_string()],
            "the poison changes the wording, never the staging",
        );
        assert!(
            log.iter().any(|l| l.contains(POISON_LINE)),
            "a poisoned service is told what actually adopts the recipe; log={log:?}"
        );
        assert!(
            !log.iter().any(|l| l.contains("(restart to adopt)")),
            "…and is not also told to do the thing it cannot do; log={log:?}"
        );

        // 3. Abandoned, then reclaimed by the thread's join: the reclaim parks the service, so
        // it leaves the running set and its verdict moves to the non-running `changed` arm —
        // whose ordinary wording is the honest one for a parked service.
        let (commands, log) = reload_run(&old, &new, &running, |r| {
            r.service_abandoned("infra.mongo", FORCE_ABANDON_REASON);
            r.service_paused("infra.mongo", true);
        });
        assert_eq!(commands, vec!["Restage:infra.mongo".to_string()]);
        assert!(
            log.iter()
                .any(|l| l.contains("applied (takes effect on next start)")),
            "a reclaimed service is parked, so staging IS adoption; log={log:?}"
        );
        assert!(
            !log.iter().any(|l| l.contains(POISON_LINE))
                && !log.iter().any(|l| l.contains("(restart to adopt)")),
            "…and neither the poison line nor the running one survives the reclaim; log={log:?}"
        );
    }

    /// Anything that reads `autostart` at reload time diverges on this input; nothing that
    /// parks unconditionally does.
    fn parked_add_fixture() -> Tree {
        vec![
            ("daemon.afkd", "\n\nimport \"lun\"\n".to_string()),
            (
                "lun/lun.afkd",
                r#"import "core"; import "core:interval"

                refine :: service(interval) {
                  every    1m~3m
                  work_dir "/repo"
                  icon     "🛠️"
                  on_start() {
                    $ docker start lunchbox-mongodb 2>/dev/null || docker run --name lunchbox-mongodb -p 27017:27017 -d mongo:7 --replSet rs0
                  }
                  on_run(run: core.Run) {
                    $ mongosh --quiet --eval 'db.serverStatus().uptime'
                  }
                }
                "#
                .to_string(),
            ),
        ]
    }

    /// Reload an empty config-of-record onto `src` with a real status snapshot attached,
    /// and return the coarse `state` `afkd status` reads back for `name` — through the
    /// on-disk file, the way the reader gets it.
    fn reloaded_status_state(files: &Tree, name: &str) -> String {
        let (dir, config_path) = write_tree(files);
        let status_path = dir.path().join("status.json");
        let daemon = Arc::new(DaemonLog::disabled());
        let reporter = Arc::new(HeadlessReporter::new(
            Arc::new(InterruptInbox::new()),
            Arc::new(SignalListener::install().expect("install")),
            Arc::clone(&daemon),
        ));
        reporter.set_status(Arc::new(StatusHandle::new(
            status_path.clone(),
            &config_path,
            &[],
        )));
        let (control, control_rx) = control_channel();
        let mut cor = ConfigOfRecord {
            config: load_installed(&main_file("\n")),
            ..ConfigOfRecord::default()
        };
        let observer = Arc::new(RecordingReporter::new().recording_next_run()) as Arc<dyn Reporter>;
        headless_reload(
            &config_path,
            &ChildProcessGroups::new(),
            &ActiveRuns::new(),
            &QueueRegistry::new(),
            &ProviderSettings::new(BTreeMap::new()),
            &control,
            &reporter,
            &observer,
            &mut cor,
            LogFormat::Console,
            None,
            &daemon,
            &test_autoscale(&reporter, &control, &daemon),
            None,
        );
        drop(control);
        drop(control_rx);
        let json = std::fs::read_to_string(&status_path).expect("status written");
        let v: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        v["services"]
            .as_array()
            .expect("services array")
            .iter()
            .find(|s| s["name"] == name)
            .expect("added service seeded")["state"]
            .as_str()
            .expect("coarse state")
            .to_string()
    }

    #[test]
    fn the_added_wire_seed_and_the_status_seed_agree_on_parked() {
        // An added service's initial coarse state is ONE datum folded by two
        // surfaces — `status.json` (what `afkd status` prints) and the `ServiceState` the
        // reload pushes onto the host registry (what a late-attaching `afkd top` snapshots).
        // They used to diverge the moment `autostart` defaulted on: the wire said `starting`
        // and, with no `Start` to follow, sat there forever. Assert they read the same value
        // over one shared fixture, not two hand-written strings.
        let config = load_tree(&parked_add_fixture());
        let name = "lun.refine";
        let wire = added_service_states(
            &config,
            &[name.to_string()],
            &sandbox_registry(&config.sandboxes),
            &ProviderRegistry::builtin(),
        );
        let wire_state = &wire.first().expect("added seed built").state;
        assert_eq!(
            wire_state,
            &reloaded_status_state(&parked_add_fixture(), name),
            "the `afkd top` wire seed and the `afkd status` seed must agree on an added \
             service's coarse state",
        );
        // ...and the value they agree on is parked, not the `autostart` reading either one
        // used to take.
        assert_eq!(wire_state, PARKED_STATE);
        // The metadata still crosses whole — the override is `state` alone, not a husk.
        let seed = wire.first().expect("added seed built");
        assert_eq!(seed.name, name);
        assert_eq!(seed.icon, "🛠️");
        assert_eq!(seed.group, "lun");
        assert_eq!(seed.trigger_label, "Every 1m..3m");
    }

    /// A `daemon { … }` block with `settings` spliced in, beside the drift fixture's two
    /// services — so every reload below reaches the applied arm through a *real* config,
    /// with the block sitting where an operator writes it: in the entry file.
    fn bind_fixture(block: &str, init: &str) -> Tree {
        edit_main(&drift_fixture(false, init), |main| {
            format!("{main}\n{block}\n")
        })
    }

    const BIND_A: &str = "daemon {\n  listen   \"127.0.0.1:8788\"\n  password \"a\"\n}";

    /// An edit inside the `bind` block is noticed and reported: the block is opaque to
    /// config-core (`BindSetting.settings`, ADR-0060), so the whole of it is what a restart
    /// would re-bind, and every shape it can drift by reads the same to the reload. Nothing
    /// binds a port here: the reload path never calls `parse_tcp_endpoint`, which is the
    /// very gap this line exists to announce.
    ///
    /// A reload that leaves the block alone writes no `bind` line — present and identical,
    /// absent from both, and (the span case) merely moved down a line. Each of those rows
    /// rides a genuine service edit, so the reload lands on the applied arm rather than
    /// passing vacuously on the `behaves_the_same` fast path.
    #[test]
    fn a_bind_edit_says_it_needs_a_daemon_restart_and_nothing_else_does() {
        let moved = format!("// the dashboard endpoint\n{BIND_A}");
        let rows: [(&str, &str, &str, &str, bool); 6] = [
            (
                "the password changed",
                BIND_A,
                "daemon {\n  listen   \"127.0.0.1:8788\"\n  password \"b\"\n}",
                OLD_INIT,
                true,
            ),
            ("the block appeared", "", BIND_A, OLD_INIT, true),
            ("the block disappeared", BIND_A, "", OLD_INIT, true),
            ("present and identical", BIND_A, BIND_A, NEW_INIT, false),
            ("absent from both", "", "", NEW_INIT, false),
            ("only moved down a line", BIND_A, &moved, NEW_INIT, false),
        ];
        for (what, old, new, init, noticed) in rows {
            let (commands, log) = reload_run(
                &bind_fixture(old, OLD_INIT),
                &bind_fixture(new, init),
                &["infra.keeper"],
                |_| {},
            );
            assert_eq!(
                log.iter().any(|l| l.contains(BIND_RESTART_NOTICE)),
                noticed,
                "{what}: the restart notice; log={log:?}"
            );
            if !noticed {
                assert_eq!(
                    commands,
                    vec!["Restage:infra.mongo".to_string()],
                    "{what}: the service edit must still land, or the row proves nothing",
                );
                assert!(
                    !log.iter().any(|l| l.contains("`bind`")),
                    "{what}: an untouched `bind` block must say nothing; log={log:?}"
                );
            }
        }
    }
}
