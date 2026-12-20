//! The headless run loop, the only supervised-run backend: build the supervisor through
//! [`build_first`], run it on a background thread, and block the main
//! thread on a wake loop until it drains. SIGINT and SIGTERM drain gracefully (a second
//! forces); SIGHUP reloads the config, restarting a changed running service on its new
//! recipe once its run in flight ends rather than cutting that run short. `afkd_quit` drains
//! and exits 0, and the
//! process manager relaunches into the new binary.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use afkd_engine::active_runs::ActiveRuns;
use afkd_engine::clock::{Clock, WaitOutcome};
use afkd_engine::control::{
    control_channel, AckWaiter, ControlRequest, ControlScope, ControlSender, LifecycleOutcome,
    ServiceControl, QUIT_REFUSAL,
};
use afkd_engine::daemoncall::{DaemonDialer, DaemonReply, DaemonRequest, DaemonTarget};
use afkd_engine::interrupt::{Interrupt, SignalSource};
use afkd_engine::queue::QueueRegistry;
use afkd_engine::report::Reporter;
use afkd_engine::sandbox::SandboxPolicy;
use afkd_engine::supervisor::{Shutdown, SupervisedService, Supervisor};
use afkd_engine::sync::{lock, StopToken};
use afkd_lang::{Config, ConfigError, PoolSpec, Service, StripSpans};
use afkd_system::hostload::HostLoadSampler;
use afkd_system::{
    ChildProcessGroups, SignalListener, SignalObserver, SystemClock, SystemLogClock,
};
use afkd_wire::backfill::{RunBases, RunCorpus};
use afkd_wire::cloud::{CloudStatus, Membership, ServiceVerb};
use afkd_wire::paths::status_file_path;
use afkd_wire::proto::{ReloadOutcome, ServiceState};
use afkd_wire::Outcome;

use crate::autoscale::{Autoscale, IDLE_COOL_DOWN};
use crate::cloud::feed::{Feed, FeedReporter};
use crate::cloud::link::LinkEvent;
use crate::cloud::transport::{Connect, Tungstenite};
use crate::cloud::{
    of_configuration, Applied, ConfigSource, Daemon as CloudDaemon, InstallOutcome, Installed,
    Machine, Settled, Updated, ANSWER_WAIT,
};
use crate::companion::{Companions, Limits};
use crate::configurations::{self, Admitted, Candidate};
use crate::factories::{companion_specs, BuiltinSchema, ProviderRegistry};
use crate::host::SocketHost;
use crate::reconcile::{behaves_the_same, reconcile, ConfigOfRecord};
use crate::runtimes::DaemonRunTimes;
use crate::status::{StatusHandle, PARKED_STATE};
use crate::tally::FileRunTally;
use crate::{
    build_first, build_reload_config, joined_confiner, sandbox_registry, select_confiner,
    uses_in_sandbox, DaemonLog, FirstBuild, InstanceLock, LogFormat, ReloadBuild, DAILY_KIND,
    FSWATCH_KIND, HOURLY_KIND, INTERVAL_KIND, MANUAL_KIND, MONTHLY_KIND, WEBHOOK_KIND,
};
use afkd_plugin_host::configload;
use afkd_plugin_host::install::{
    install_plugin, installed_for, uninstall_plugin, update_imported, InstalledFor,
    PluginVerbError, UpdateOutcome,
};
use afkd_plugin_host::plugincall::ProviderSettings;
use afkd_plugin_host::plugins::PluginsRoot;

/// What woke the headless main loop.
enum Wake {
    /// A SIGHUP or a wire reload: re-read and reconcile the config.
    Reload,
    /// The supervisor thread returned; the run is over.
    Done,
    /// A joined daemon's link heard something.
    Cloud {
        /// The generation of the link that heard it.
        generation: u64,
        /// What it heard.
        event: LinkEvent,
    },
    /// What is wrong on the machine changed, so its status says so.
    Problems,
    /// A queue's capacity was set outside the machine's own loop, by the control socket or a
    /// service's body, so a joined machine tells its server.
    Lanes,
    /// A joined daemon's install of a configuration's plugins ended.
    Installed {
        /// The generation of the link whose machine asked for it.
        generation: u64,
        /// The install's ticket.
        ticket: u64,
        /// How each plugin fared.
        results: Vec<Installed>,
    },
    /// A joined daemon's update of a plugin its configurations import ended.
    Updated {
        /// The generation of the link whose machine asked for it.
        generation: u64,
        /// The update's ticket.
        ticket: u64,
        /// How it fared.
        outcome: Updated,
    },
}

/// How often a joined daemon looks whether a drained configuration's services have settled, while
/// an assignment waits for them.
const SETTLE_TICK: Duration = Duration::from_secs(1);

/// Runs the configured services headlessly, returning the exit intent: a graceful drain is
/// `Success`, a forced second interrupt `Interrupted` (exit 130). A service's call made with a
/// `daemon` goes out through `dialer`.
///
/// A machine joined to an organization, `joined`, runs none of its files: it starts from the empty
/// config, keeps a link to its server and runs the configuration the server assigns it, held in
/// memory only. When `config_path` is a file it warns once, at start, that the config there is not
/// run. Each reload re-reads the credential file: one that appears starts the link, one that goes
/// stops it and the configuration's services and reloads the files. A local reload never stops a
/// service, so `afk cloud join` stops each one before it reloads.
///
/// # Errors
///
/// Returns the [`ConfigError`] of an installed plugin that fails discovery, or of a wiring fault
/// the first build meets before any service starts.
pub fn run_headless(
    config: Config,
    config_path: &Path,
    format: LogFormat,
    _lock: InstanceLock,
    dialer: Arc<dyn DaemonDialer>,
    joined: Option<&Membership>,
) -> Result<Outcome, ConfigError> {
    // Testing this needs a live supervisor thread and real signals, so the `cli` e2e suite covers
    // it.

    // A daemon of its own files runs none of the services placed by a machine's name.
    let config = configurations::own(config);

    // afkd's own transcript, rotated each start, so a daemon that dies overnight leaves
    // evidence. Best-effort: a fault degrades to a no-op log.
    let daemon: Arc<DaemonLog> = Arc::new(
        afkd_wire::paths::state_dir().map_or_else(DaemonLog::disabled, |state| {
            DaemonLog::start(&state, format, Arc::new(SystemLogClock::new()))
        }),
    );

    // What a joined machine tells its server besides its report: the feed folds the runs'
    // lifecycle from a reporter between the host and the pool controller, and is handed every
    // run's trace and output by the taps each service's build installs. Installed always, since a
    // reload may join the machine; it tells nothing until a machine starts it. It holds what is
    // wrong on the machine, so every error the log records from here on is among it.
    let feed = Arc::new(Feed::new());
    crate::cloud::feed::install(&feed);
    {
        let problems = Arc::clone(feed.problems());
        daemon.on_error(move |text| problems.daemon_error(text));
    }

    // A panicking daemon must not die silently: record the panic too, chaining the default
    // hook.
    {
        let daemon = Arc::clone(&daemon);
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            previous(info);
            daemon.panic(&info.to_string());
        }));
    }

    // What every child is capped with, fixed for the daemon's life, decided before anything
    // spawns: a daemon that reaches its service manager gives each child a systemd scope of its
    // own, bound to its unit; anything else runs uncapped and says why, once.
    let ceilings = Arc::new(afkd_system::cgroup::detect());
    daemon.memory(&ceilings.describe());

    // The caller holds the instance lock for the whole run: two daemons would double-run
    // every trigger and race the same claims.

    // Without signal handlers the run cannot be stopped safely, so refuse.
    let signal_observer: SignalObserver = {
        let daemon = Arc::clone(&daemon);
        Arc::new(move |name: &'static str| daemon.signal(name))
    };
    let listener = match SignalListener::install_with_observer(signal_observer) {
        Ok(listener) => Arc::new(listener),
        Err(err) => {
            eprintln!("afkd: cannot install signal handlers ({err}); refusing to run unstoppable");
            // Even this early refusal logs its exit.
            daemon.exit("signal-install-failed", Outcome::Failure.exit_code());
            return Ok(Outcome::Failure);
        }
    };

    // The interrupt inbox is the supervisor's one `SignalSource`: real signals forward into
    // it and `quit_requested` raises it, each interrupt keeping its kind.
    let inbox = Arc::new(InterruptInbox::new());
    {
        let inbox = Arc::clone(&inbox);
        let listener = Arc::clone(&listener);
        thread::spawn(move || loop {
            inbox.raise(listener.next_interrupt());
        });
    }

    // The claim journal must exist before services build, since a unit-driven trigger's factory
    // reads it. It snapshots the last run's leftover claims as crash victims, released at first
    // poll.
    if let Ok(path) = afkd_wire::paths::state_path(afkd_wire::paths::CLAIM_JOURNAL_FILENAME) {
        crate::set_claim_journal(Arc::new(crate::FileClaimJournal::load(path)));
    }

    // The due journal likewise, pruned to the configured names.
    if let Ok(path) = afkd_wire::paths::state_path(afkd_wire::paths::DUE_JOURNAL_FILENAME) {
        let owners: Vec<String> = config.services.iter().map(|s| s.name.clone()).collect();
        crate::set_due_journal(Arc::new(crate::FileDueJournal::load(path, &owners)));
    }

    // The run tally, read once here for the boot seeds. Nothing prunes it: a service the config
    // no longer names leaves its entry for a return.
    let run_tally = afkd_wire::paths::state_path(afkd_wire::paths::RUN_TALLY_FILENAME)
        .ok()
        .map(|path| Arc::new(FileRunTally::load(path)));

    // The reporter tracks the running set for reload reconciliation, and drains on `afkd_quit`.
    let reporter = Arc::new(HeadlessReporter::new(
        Arc::clone(&inbox),
        Arc::clone(&listener),
        Arc::clone(&daemon),
        dialer,
    ));
    // The base reporter sees every completed run, bound socket or not, so it records the tally.
    if let Some(tally) = &run_tally {
        reporter.set_tally(Arc::clone(tally));
    }

    // Minted before the services build, so the control socket can start first and wrap the
    // reporter `build_first` gets.
    let (control_sender, control_rx) = control_channel();
    let control_rx = hold_starts(control_rx);

    // The control socket at `<state dir>/sock`, best-effort. When it binds, `observer` is a
    // broadcasting reporter that fans every engine event to attached clients while still
    // forwarding to the `HeadlessReporter`; it is the one reporter every build, the
    // supervisor and every reload hold, so no seam bypasses clients. The attach seed comes
    // from the config here, so the host stays a pure relay.
    //
    // The daemon's one resolution of the plugins root, and its first discovery, before the
    // seed, which renders plugin kinds; the registry is carried into the build and the
    // autoscale mints. Discovery runs nothing.
    let plugins_root = PluginsRoot::installed();
    let providers = ProviderRegistry::from_root_strict(&plugins_root)?;
    let registry = sandbox_registry(&config.sandboxes);
    let seed: Vec<ServiceState> = config
        .services
        .iter()
        .map(|svc| service_state(&config, svc, &registry, &providers))
        .collect();
    let base: Arc<dyn Reporter> = Arc::clone(&reporter) as Arc<dyn Reporter>;
    // Shared by the config of record a reload reconciles into and the broadcasting reporter,
    // which releases a stopped orphan's entry and drops its card.
    let orphans = Arc::new(crate::reconcile::OrphanStash::default());
    // A wire reload feeds the same coalescing channel a SIGHUP does, and a wire quit raises
    // the request a body's `afkd.quit()` does, which drains as a SIGTERM.
    let triggers = {
        let (listener, inbox) = (Arc::clone(&listener), Arc::clone(&inbox));
        crate::host::Triggers {
            reload: Arc::new(move || listener.request_reload()),
            quit: Arc::new(move || inbox.raise(Interrupt::Request)),
        }
    };
    // A bad `bind` block degrades to UDS-only with a warning; the fail-closed parse never
    // exposes an unauthenticated TCP endpoint.
    let tcp = config.bind.as_ref().and_then(|bind| {
        match crate::host::parse_tcp_endpoint(bind, config_path) {
            Ok(endpoint) => Some(endpoint),
            Err(msg) => {
                eprintln!("afkd: {msg}; afk top TCP endpoint disabled");
                daemon.socket_unavailable(&format!("TCP endpoint: {msg}"));
                None
            }
        }
    });
    // What every companion is told; `None` means no socket and no companions.
    let mut bound_socket: Option<PathBuf> = None;
    // The default `<state dir>/runs` and the live `<temp>/afkd/runs`, read here so the host
    // stays env-free: a TCP client's backfill and `afk runs` read both, the quit ordering the
    // kept one. A `runs_dir` relocation degrades all of them alike, as the local client's own
    // backfill does.
    let run_bases = RunBases::from_env();
    // One source per service: a `keep_runs Always` service seeds from its kept dirs, its whole
    // history, and every other from its tally, since `On_Fail` keeps only its failures.
    let runs = RunCorpus {
        bases: run_bases.clone(),
        keeps_every_run: config
            .services
            .iter()
            .filter(|svc| svc.persist_runs)
            .map(|svc| svc.name.clone())
            .collect(),
        tallies: run_tally
            .as_ref()
            .map_or_else(HashMap::new, |tally| tally.snapshot()),
    };
    let (observer, socket_host) = match afkd_wire::paths::socket_path()
        .map_err(io::Error::other)
        .and_then(|path| {
            SocketHost::start(
                &path,
                &control_sender,
                &triggers,
                &seed,
                tcp,
                runs,
                Some(Arc::clone(&daemon)),
            )
            .map(|host| (host, path))
        }) {
        Ok((host, path)) => {
            // Before the services build, so their console sinks fan child lines out to
            // clients.
            host.install_log_broadcast();
            daemon.socket_bound(&path);
            bound_socket = Some(path.clone());
            let observer = host.reporter(Arc::clone(&base), Arc::clone(&orphans));
            // An `Arc`, since the pool controller pushes cards through the host too.
            (observer, Some(Arc::new(host)))
        }
        Err(err) => {
            eprintln!("afkd: control socket unavailable ({err}); afk top cannot attach");
            daemon.socket_unavailable(&err.to_string());
            (base, None)
        }
    };

    let observer: Arc<dyn Reporter> = Arc::new(FeedReporter::new(observer, Arc::clone(&feed)));

    // The pool controller decorates `observer`, between the feed and `build_first`, so every
    // seam reports through it and a minted copy's events reach its fold. Installed always,
    // since a reload may add a pool.
    let autoscale = Autoscale::install(
        Arc::clone(&observer),
        Arc::clone(&reporter),
        control_sender.clone(),
        Arc::clone(&daemon),
        socket_host.clone(),
        Arc::new(SystemClock),
        IDLE_COOL_DOWN,
        Arc::new(config.clone()),
        joined.is_some(),
    );
    let observer: Arc<dyn Reporter> = Arc::clone(&autoscale) as Arc<dyn Reporter>;

    // Built once; the chokepoint and services are kept for reload's reconcile. The `?` is
    // defensive: `run_mode` already validated this config.
    // A joined daemon's chokepoint confines what the configurations it later runs declare.
    let confiner = match joined {
        Some(_) => joined_confiner(),
        None => select_confiner(&config),
    };
    let (process_groups, active_runs, queues, provider_settings, services) = match build_first(
        &providers,
        &config,
        confiner,
        None,
        Some(Arc::clone(&observer)),
        format,
        Arc::clone(&ceilings),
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
        // A declared sandbox this host cannot honor: refuse rather than run unconfined.
        FirstBuild::Refused(why) => {
            eprintln!("{why}");
            daemon.exit("jail-refused", Outcome::Failure.exit_code());
            return Ok(Outcome::Failure);
        }
    };

    // Taken before the services move into the supervisor.
    let names: Vec<String> = services.iter().map(|svc| svc.name.clone()).collect();

    // The status snapshot, best-effort. One handle, two receivers: the reporter folds events
    // and writes the file, and the socket host answers `afk @host status` off the same model.
    if let Ok(status_path) = status_file_path() {
        let status = Arc::new(StatusHandle::new(status_path, config_path, &names));
        if let Some(host) = &socket_host {
            host.set_status(Arc::clone(&status));
        }
        reporter.set_status(status);
    }

    // The host gets the live lane registry, so `+`/`-` move the lanes runs wait on, the
    // config path and plugins root, so `afk @host doctor` re-reads the file as it is now,
    // and the memory ceilings, so that pass answers for this daemon's cgroups.
    if let Some(host) = &socket_host {
        host.set_lanes(Arc::clone(&queues));
        host.set_config(config_path, &plugins_root);
        host.set_memory_ceilings(Arc::clone(&ceilings));
    }
    // The reporter gets the lanes too, outside the host block, so an `afkd_queue` step
    // works even when the socket failed to bind.
    reporter.set_lanes(Arc::clone(&queues));

    // The companions start after the socket binds, their whole purpose, and before the
    // supervisor runs. No socket, no companions, said by name in the log.
    let specs = companion_specs(&providers, &config);
    let companions = if let Some(socket) = &bound_socket {
        let companions = Companions::new(socket, &process_groups, &daemon, Limits::from_env());
        for spec in specs.iter().cloned() {
            companions.start(spec);
        }
        Some(Arc::new(companions))
    } else {
        for spec in &specs {
            daemon.companion(
                &spec.name,
                "not started",
                Some("the control socket is unavailable"),
            );
        }
        None
    };

    // A mint builds against the same handles every configured service holds.
    autoscale.attach_build(
        // The boot build's registry, until a reload hands over the one it discovered
        // (`adopt_providers`): a mint does no filesystem work either way. The provider
        // settings need no such hand-off: this is the live table each reload applies into,
        // and a call reads it when it runs.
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
        // The active-run registry every service writes, so a Force reaches a wedged run.
        .with_active_runs(Arc::clone(&active_runs))
        // The due journal, so a stop afkd made itself forgets the record.
        .with_due_journal(crate::current_due_journal())
        // The run times a graceful quit orders the services by.
        .with_run_times(Arc::new(DaemonRunTimes::new(
            run_bases.kept,
            Arc::clone(&reporter),
        )));
    let signals: Arc<dyn SignalSource + Send + Sync> =
        Arc::clone(&inbox) as Arc<dyn SignalSource + Send + Sync>;
    let groups = Arc::clone(&process_groups);

    // The supervisor's drain and each SIGHUP wake the main thread, which blocks on it, and so
    // does each change of what is wrong on the machine, so its status follows.
    let (wake_tx, wake_rx) = mpsc::channel::<Wake>();
    {
        let wake = wake_tx.clone();
        feed.problems().on_change(move || {
            let _ = wake.send(Wake::Problems);
        });
    }
    // A capacity moved outside the machine's own loop, by a service's `afkd.set_capacity` or by
    // `afk queue` on the socket, wakes it to tell the server.
    {
        let wake = wake_tx.clone();
        feed.on_lanes_moved(move || {
            let _ = wake.send(Wake::Lanes);
        });
    }
    if let Some(host) = &socket_host {
        let wake = wake_tx.clone();
        host.on_lane_set(move || {
            let _ = wake.send(Wake::Lanes);
        });
    }

    // Its console diagnostics go straight to stderr: no alternate screen to protect.
    let handle = {
        let wake = wake_tx.clone();
        thread::spawn(move || {
            let shutdown = supervisor.run(&signals, groups.as_ref(), &|message: &str| {
                eprintln!("{message}");
            });
            let _ = wake.send(Wake::Done);
            shutdown
        })
    };

    // The pool tick, stopped right after the drain, so no tick races the exit stamp.
    let autoscale_stop = StopToken::new();
    let autoscale_tick = {
        let autoscale = Arc::clone(&autoscale);
        let stop = autoscale_stop.clone();
        thread::spawn(move || autoscale.run_ticks(&stop))
    };

    // The host sampler, one load reading a second and the lane table when it changed, to every
    // attached client, only when the socket bound; stopped and joined beside the pool tick.
    let hostload_stop = StopToken::new();
    let hostload_tick = socket_host.as_ref().map(|host| {
        let host = Arc::clone(host);
        let stop = hostload_stop.clone();
        thread::spawn(move || sample_host_until(&host, &SystemClock, &stop))
    });

    // Each SIGHUP wakes the main loop. Detached; it dies with the process.
    {
        let listener = Arc::clone(&listener);
        let wake = wake_tx.clone();
        thread::spawn(move || loop {
            listener.next_reload();
            if wake.send(Wake::Reload).is_err() {
                break;
            }
        });
    }

    // The companion count joins the banner only when nonzero, so the line the docs
    // reproduce stays byte-identical.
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

    // Version, pid, config, and the armed/parked split from the same `autostart` the attach
    // snapshot reads, so the log names what `afk top` shows.
    daemon.started(env!("CARGO_PKG_VERSION"), std::process::id(), config_path);
    // A joined machine runs none of its files: one that still holds a config is told so once,
    // at start, so its operator is not left wondering why an edit does nothing.
    if let (Some(membership), Some(dir)) = (joined, config_path.parent()) {
        if config_path.is_file() {
            daemon.files_not_run(&membership.organization, dir);
        }
    }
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

    // The last-good config of record.
    let mut cor = ConfigOfRecord {
        config,
        orphan_defs: orphans,
        ..ConfigOfRecord::default()
    };

    // A joined daemon's link, which reaches the main loop as a wake.
    let link_events = |wake: mpsc::Sender<Wake>| {
        move |generation: u64, event: LinkEvent| {
            let _ = wake.send(Wake::Cloud { generation, event });
        }
    };
    let connect = joined.and_then(|_| link_connector(&daemon));
    // The disk holding a joined machine's runs, measured from the first time it joins.
    let state_dir = afkd_wire::paths::state_dir();
    let disk_stop = StopToken::new();
    let mut disk_watch = None;
    let watch_disk = |watch: &mut Option<thread::JoinHandle<()>>| {
        if let (None, Some(dir)) = (&watch, &state_dir) {
            *watch = Some(crate::cloud::problems::watch_disk(
                Arc::clone(feed.problems()),
                dir.clone(),
                crate::cloud::problems::disk_use,
                Arc::new(SystemClock),
                disk_stop.clone(),
            ));
        }
    };
    if joined.is_some() {
        watch_disk(&mut disk_watch);
    }
    let mut generation = 0;
    let mut machine = joined.map(|membership| {
        Machine::start(
            membership.clone(),
            generation,
            connect.clone(),
            link_clock(),
            Arc::clone(&feed),
            link_events(wake_tx.clone()),
        )
    });

    // Every reload, the machine's files or a configuration, goes through one closure. A
    // configuration's runs are kept under the state dir.
    let mut reload = |source: ConfigSource<'_>| {
        headless_reload(
            source,
            &plugins_root,
            state_dir.as_deref(),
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
        )
    };

    // Block until the drain, servicing reloads and the link. While a configuration drains, or a
    // link that is down waits for its copies to be cut, look every tick whether it has settled.
    loop {
        // Say how the link stands and what it runs before blocking: only a wake changes either.
        reporter.set_cloud(machine.as_ref().map(Machine::status));
        let ticking = machine
            .as_ref()
            .is_some_and(|machine| machine.is_pending() || machine.awaits_cut());
        let wake = if ticking {
            match wake_rx.recv_timeout(SETTLE_TICK) {
                Ok(wake) => Some(wake),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match wake_rx.recv() {
                Ok(wake) => Some(wake),
                Err(mpsc::RecvError) => break,
            }
        };
        let mut side = MachineSide {
            reload: &mut reload,
            plugins_root: &plugins_root,
            control: &control_sender,
            reporter: &reporter,
            daemon: &daemon,
            queues: &queues,
            host: socket_host.as_deref(),
            wake: &wake_tx,
        };
        match wake {
            Some(Wake::Done) => break,
            Some(Wake::Reload) => match afkd_wire::cloud::read() {
                // A credential file that does not read keeps the last good config: taken for
                // none, it would run the files of a machine meant to be a machine.
                Err(err) => narrate_reload(
                    &daemon,
                    socket_host.as_deref(),
                    ReloadOutcome::Failed,
                    format!("Reload failed · {err} · previous config still active"),
                ),
                Ok(Some(membership)) => {
                    // A new membership, or a first one, gets a link of its own.
                    if machine
                        .as_ref()
                        .is_none_or(|current| *current.membership() != membership)
                    {
                        if let Some(old) = machine.take() {
                            old.leave(&side);
                        }
                        generation += 1;
                        watch_disk(&mut disk_watch);
                        machine = Some(Machine::start(
                            membership,
                            generation,
                            connect.clone().or_else(|| link_connector(&daemon)),
                            link_clock(),
                            Arc::clone(&feed),
                            link_events(wake_tx.clone()),
                        ));
                    }
                    if let Some(current) = &mut machine {
                        current.reapply(&mut side);
                    }
                }
                Ok(None) => {
                    if let Some(old) = machine.take() {
                        old.leave(&side);
                    }
                    // A refused reload says why itself, and keeps the last good config.
                    let _ = side.reload(ConfigSource::Files(config_path));
                }
            },
            Some(Wake::Cloud { generation, event }) => {
                if let Some(machine) = &mut machine {
                    machine.on_event(generation, event, &mut side);
                }
            }
            Some(Wake::Installed {
                generation,
                ticket,
                results,
            }) => {
                if let Some(machine) = &mut machine {
                    machine.on_installed(generation, ticket, results, &mut side);
                }
            }
            Some(Wake::Updated {
                generation,
                ticket,
                outcome,
            }) => {
                if let Some(machine) = &mut machine {
                    machine.on_updated(generation, ticket, outcome, &mut side);
                }
            }
            Some(Wake::Lanes) => {
                if let Some(machine) = &machine {
                    machine.report_capacities(&side);
                }
            }
            Some(Wake::Problems) | None => {}
        }
        if let Some(machine) = &mut machine {
            machine.watch_link(&mut side);
            machine.settle(&mut side);
        }
    }
    // The link goes before the drain completes, so no assignment lands on a stopping daemon.
    drop(machine);
    disk_stop.stop();
    if let Some(watch) = disk_watch {
        let _ = watch.join();
    }

    let shutdown = handle.join().unwrap_or(Shutdown::Graceful);

    // Every companion goes down with the daemon; both early returns are above the start, and
    // `Drop` covers an unwind.
    if let Some(companions) = &companions {
        companions.stop_all();
    }

    // The pool controller first: after the drain a tick could only send into a closed
    // channel.
    autoscale_stop.stop();
    let _ = autoscale_tick.join();
    // The sampler holds the host, about to drop.
    hostload_stop.stop();
    if let Some(handle) = hostload_tick {
        let _ = handle.join();
    }

    // Stamp the exit into the status file, which outlives the daemon, so a dead daemon's file
    // is self-describing; a crash writes nothing and the lock check is the backstop.
    let (reason, outcome) = match shutdown {
        Shutdown::Graceful => ("graceful", Outcome::Success),
        Shutdown::Forced => ("forced", Outcome::Interrupted),
    };
    reporter.mark_exited(reason);

    // The exit, always: the last line names the reason and the code.
    daemon.exit(reason, outcome.exit_code());
    Ok(outcome)
}

/// How often the daemon samples its host's load and its lanes' counts: the shell's own
/// heartbeat, so the strip ticks with every other `now`-fed cell.
const SAMPLE_TICK: Duration = Duration::from_secs(1);

/// Samples the host once per [`SAMPLE_TICK`] until `stop`: broadcasts each load reading, and
/// the lane table when it changed. Primed first, so the first load reading is a one-second
/// delta, and sampled every tick whoever is attached, so a delta after a quiet stretch is still
/// "now". A failed load read sends no load frame, and leaves the lanes' broadcast be.
fn sample_host_until(host: &SocketHost, clock: &dyn Clock, stop: &StopToken) {
    let mut sampler = HostLoadSampler::default();
    let _ = sampler.sample();
    while clock.wait(SAMPLE_TICK, stop) == WaitOutcome::Elapsed {
        if let Some(load) = sampler.sample() {
            host.broadcast_host_load(load);
        }
        host.broadcast_lanes();
    }
}

/// Applies a config reload from `source`: a SIGHUP or a wire `reload` reads the machine's
/// files, a joined daemon its configurations, each kept under `state_dir`, or none. Rebuilds
/// against the retained chokepoint, reconciles against the running set, and applies. A build
/// fault or refusal keeps the last good config, touches nothing running and returns why; a
/// configuration that does not run as sent is its own fault, in what is returned. On a change,
/// a changed running service restarts on its new recipe as soon as no run is in flight (at
/// once when idle, else once its run ends, never cut short), a changed stopped one stays
/// stopped on the new recipe, and the config of record swaps. Added services insert parked,
/// and once the verdict is broadcast the ones that start with the daemon start, as boot
/// starts them. What changed is returned, for a machine to stop what no operator will.
#[expect(
    clippy::too_many_arguments,
    reason = "one collaborator per concern: a wiring seam, not a data clump worth a struct"
)]
fn headless_reload(
    source: ConfigSource<'_>,
    plugins_root: &PluginsRoot,
    state_dir: Option<&Path>,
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
) -> Result<Applied, String> {
    // The reporter here is the one every built service reports through, so a reload-added
    // service's countdown reaches attached clients. Each outcome goes to stderr, the daemon
    // log and the clients' footer, its `outcome` beside the prose for a scripted reload.
    let narrate = |outcome: ReloadOutcome, msg: String| {
        narrate_reload(daemon, host, outcome, msg);
    };
    // A reconcile detail: stderr and the daemon log, never a client footer.
    let log_detail = |msg: &str| {
        eprintln!("afkd: reload: {msg}");
        daemon.reload(msg);
    };
    // A quitting daemon reconciles nothing: a service added mid-quit would belong to no quit
    // stage. What reaches here is a SIGHUP, which has no caller to answer.
    if reporter.is_quitting() {
        narrate(
            ReloadOutcome::Failed,
            format!("reload refused: {QUIT_REFUSAL}"),
        );
        return Err(QUIT_REFUSAL.to_owned());
    }
    let build = |providers: &ProviderRegistry, config: Result<Config, ConfigError>| {
        config.and_then(|config| {
            build_reload_config(
                providers,
                config,
                process_groups,
                active_runs,
                queues,
                provider_settings,
                None,
                Some(Arc::clone(observer)),
                format,
            )
        })
    };
    // The reload's one plugin discovery; a manifest fault keeps the last good config, as a
    // config fault does.
    let discover = || {
        ProviderRegistry::from_root_strict(plugins_root).map_err(|err| {
            narrate(
                ReloadOutcome::Failed,
                format!("Reload failed · {err} · previous config still active"),
            );
            err.to_string()
        })
    };
    // Each configuration a joined daemon runs, as this reload admits them, with why each one
    // that does not run as it was sent does not; none for a daemon on its own files.
    let mut admitted = Admitted::default();
    // The whole config of each configuration read that loads, before it is placed.
    let mut fresh = BTreeMap::new();
    let (providers, build) = match source {
        // A joined machine in no configuration runs none of its files: the empty config, which
        // reads no file and no plugin.
        ConfigSource::Nothing(membership) => {
            log_detail(&format!(
                "joined {} as {}: runs none of this machine's files",
                membership.organization, membership.machine
            ));
            let empty = ReloadBuild::Ready {
                config: Box::default(),
                services: Vec::new(),
            };
            (ProviderRegistry::builtin(), Ok(empty))
        }
        ConfigSource::Files(path) => {
            let providers = discover()?;
            // A daemon of its own files runs none of the services placed by a machine's name.
            let loaded = crate::load(path, &providers).map(configurations::own);
            let build = build(&providers, loaded);
            (providers, build)
        }
        // Each configuration read loads from memory against this machine's plugins, apart from
        // the others, and runs beside them only if it builds there; one that does not keeps its
        // last good config, or runs nothing, and is its fault alone. One unchanged runs on the
        // config it runs, unread, and is admitted first, so a save elsewhere cannot evict it.
        ConfigSource::Cloud {
            server,
            configurations: sent,
            unchanged,
            refused,
            asked,
            machine,
        } => {
            let providers = discover()?;
            let Some(state_dir) = state_dir else {
                let why = format!(
                    "a configuration's runs need a state dir: {}",
                    afkd_wire::paths::anchor_unset(afkd_wire::paths::Family::State)
                );
                narrate(
                    ReloadOutcome::Failed,
                    format!("Reload failed · {why} · previous config still active"),
                );
                return Err(why);
            };
            let unread = unchanged.iter().filter_map(|name| {
                let config = cor.configurations.get(name)?;
                Some(Candidate {
                    name: name.clone(),
                    new: Ok(config.clone()),
                    last_good: Some(config.clone()),
                })
            });
            let none = BTreeSet::new();
            let mut read = Vec::new();
            for (name, configuration) in sent {
                log_detail(&format!("configuration {name}: config from {server}"));
                let asked = asked.get(name).unwrap_or(&none);
                let new = match refused.get(name) {
                    Some(lines) => Err(lines.clone()),
                    None => configurations::prepare(
                        name,
                        configuration,
                        &providers,
                        process_groups.has_confiner(),
                        state_dir,
                    )
                    .map(|whole| {
                        let placed = configurations::place(&whole, configuration, machine, asked);
                        fresh.insert(name.clone(), whole);
                        placed
                    }),
                };
                // The config it ran, placed by the frame just sent, whether or not the new
                // files load: a configuration the frame moves keeps the copies it now wins.
                let last_good = cor
                    .wholes
                    .get(name)
                    .map(|whole| configurations::place(whole, configuration, machine, asked));
                read.push(Candidate {
                    name: name.clone(),
                    new,
                    last_good,
                });
            }
            admitted = configurations::admit(&providers, unread.chain(read).collect());
            let build = build(&providers, Ok(std::mem::take(&mut admitted.config)));
            (providers, build)
        }
    };
    // This reload's one discovery, shared: the controller keeps it for its mints.
    let providers = Arc::new(providers);
    // The compiled-in kinds' duration keys; a plugin's settings are typed by the checker.
    let schema = BuiltinSchema;
    match build {
        // A malformed reload: keep the last good config.
        Err(err) => {
            narrate(
                ReloadOutcome::Failed,
                format!("Reload failed · {err} · previous config still active"),
            );
            Err(err.to_string())
        }
        // An unhonorable sandbox: keep the last good config.
        Ok(ReloadBuild::Refused(why)) => {
            narrate(
                ReloadOutcome::Failed,
                format!("{why} · previous config still active"),
            );
            Err(why)
        }
        Ok(ReloadBuild::Ready {
            config: new,
            services,
        }) => {
            // First, above the no-op fast path: whether the daemon runs a server's
            // configurations decides which pools the controller grows, and a reload that
            // changes nothing still tells it.
            autoscale.serve(!matches!(source, ConfigSource::Files(_)));
            // Likewise above it: a reload that builds hands over the registry it discovered,
            // so a plugin installed since boot reaches every copy the pool mints. A failed or
            // refused reload keeps the previous one.
            autoscale.adopt_providers(Arc::clone(&providers));
            let mut applied = Applied {
                services: new.services.iter().map(|svc| svc.name.clone()).collect(),
                autostart: new
                    .services
                    .iter()
                    .filter(|svc| svc.autostart)
                    .map(|svc| svc.name.clone())
                    .collect(),
                faults: admitted.faults,
                ..Applied::default()
            };
            // What each configuration runs now is its fallback at the next reload.
            // A configuration that ran as sent takes its fresh whole; one kept on its last good
            // config, or left unchanged, keeps its old one.
            cor.wholes = admitted
                .configurations
                .keys()
                .filter_map(|name| {
                    let whole = fresh
                        .remove(name)
                        .filter(|_| !applied.faults.contains_key(name))
                        .or_else(|| cor.wholes.remove(name))?;
                    Some((name.clone(), whole))
                })
                .collect();
            cor.configurations = admitted.configurations;
            // Each `n(N)` pool of the configurations it runs, read from their whole configs, so
            // a machine that does not hold a pool's `.0` still knows its N.
            applied.pools = cor
                .wholes
                .values()
                .flat_map(|whole| &whole.services)
                .filter_map(|svc| match svc.pool {
                    Some(PoolSpec::PerConfig(n)) => Some((svc.name.clone(), n)),
                    _ => None,
                })
                .collect();
            // Put every lane back to its declared capacity, above the no-op fast path: an
            // operator's runtime `+` leaves the file untouched, so the reload meant to undo
            // it is exactly one that behaves and renders the same. Only the two failure arms
            // leave the live lanes alone, and so does a configuration not read again: its
            // lanes stay declared, at the capacity they have.
            let reassert = |lane: &str| {
                !matches!(source, ConfigSource::Cloud { unchanged, .. }
                    if unchanged.iter().any(|name| of_configuration(lane, name)))
            };
            let lanes = reassert_lanes(queues, &new.queues, host, log_detail, reassert);

            // No-op only if the config behaves the same and every card renders the same:
            // a `description` change or a respelled duration is invisible to the first and
            // visible to the second, so it falls through to the applied arm.
            if behaves_the_same(&new, &cor.config, &schema)
                && wire_drift(&cor.config, &new, &[], &providers).is_empty()
            {
                // `Applied`: the daemon demonstrably runs what is on disk.
                narrate(
                    ReloadOutcome::Applied,
                    reload_summary(0, 0, 0, 0, 0, &[], lanes, false),
                );
                return Ok(applied);
            }
            let recipes: HashMap<String, SupervisedService> = services
                .iter()
                .map(|svc| (svc.name.clone(), svc.clone()))
                .collect();
            // Read through the stash, which holds off a stop edge half done and starts the
            // marks afresh, so each removed service's stop is seen whole or settles at the
            // install below.
            let running = cor.orphan_defs.read_running(|| reporter.running_snapshot());
            let mut result = reconcile(cor, &new, &running, &schema);

            // The one setting a reload cannot apply: the bound endpoint and its live
            // sessions. Said rather than silently ignored, compared span-blind over the
            // whole block.
            if cor.config.bind.clone().stripped() != new.bind.clone().stripped() {
                log_detail(BIND_RESTART_NOTICE);
            }

            // Reconcile the companions; a settings change restarts one, since a companion
            // has no in-flight work to protect.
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
            // The providers' settings, outside the companion block: a socket-less daemon
            // still makes calls, and a call's child holds no state, so nothing restages.
            let table = crate::factories::provider_settings(&providers, &new);
            for name in provider_settings.apply(table) {
                log_detail(&format!(
                    "provider `{name}` settings changed (its next call reads them)"
                ));
            }
            // And the plugins each configuration imports, which a jailed body's next request
            // is resolved against.
            provider_settings.apply_imports(crate::factories::plugin_imports(&new));

            // The added services' wire seeds, each at the state boot seeds it: `starting` for
            // one that starts with the daemon, parked otherwise. Built *before* `*new` moves
            // into the config-of-record.
            let added_registry = sandbox_registry(&new.sandboxes);
            let added = added_service_states(&new, &result.added, &added_registry, &providers);

            // Added: inserted parked, and seeded in the status snapshot at the same state as
            // the wire, since a parked `Insert` emits no event to seed it. The ones that start
            // with the daemon are started only after the verdict below is broadcast, as boot
            // arms only after its seed: the `Start`'s own events then always land after the
            // `starting` upsert, never under it.
            for seed in &added {
                if let Some(recipe) = recipes.get(&seed.name) {
                    control.send(ServiceControl::Insert(Box::new(recipe.clone())));
                    reporter.seed_status_at(&seed.name, &seed.state);
                }
            }

            // Changed running services restart on their new recipe as soon as no run is in
            // flight: at once when idle, else once the run ends, which is never cut short.
            // Each answers once its restart is under way, so the wording below can say which
            // ones wait; bounded, so a wedged supervisor cannot hang the reload.
            let stop = StopToken::new();
            let adopting: Vec<(&String, AckWaiter)> = result
                .stale
                .iter()
                .filter_map(|name| {
                    let recipe = recipes.get(name)?;
                    let (ack, waiter) = AckWaiter::pair(&stop);
                    control.send_request(ControlRequest {
                        command: ServiceControl::Adopt {
                            name: name.clone(),
                            recipe: Box::new(recipe.clone()),
                        },
                        ack: Some(ack),
                        scope: ControlScope::One,
                    });
                    Some((name, waiter))
                })
                .collect();
            let deadline = Instant::now() + ADOPT_WAIT;
            let mut waiting = Vec::new();
            for (name, waiter) in adopting {
                let left = deadline.saturating_duration_since(Instant::now());
                let _ = waiter.wait(&SystemClock, &stop, Some(left));
                // A force-abandoned service refuses every re-arm until its leaked thread
                // finishes, so say what adopts the staged recipe instead.
                log_detail(&if reporter.is_poisoned(name) {
                    format!(
                        "Service `{name}` config changed; staged, but the service is \
                         force-abandoned — it adopts the new config once its thread finishes"
                    )
                } else if reporter.waits_for_run(name) {
                    waiting.push(name.clone());
                    format!("Service `{name}` config changed; restarts on it once its run finishes")
                } else {
                    format!("Service `{name}` config changed; restarted on it")
                });
            }

            // A returning definition adopts its running orphan: staging it, even unchanged,
            // lifts the supervisor's orphan mark, so `r` restarts it again. An adopted service
            // that changed without going stale (an autostart-only flip) is restaged here too,
            // which only stages the recipe its next restart adopts.
            for name in result
                .adopted
                .iter()
                .filter(|name| !result.stale.contains(name))
            {
                if let Some(recipe) = recipes.get(name) {
                    control.send(ServiceControl::Restage {
                        name: name.clone(),
                        recipe: Box::new(recipe.clone()),
                    });
                }
            }

            // Changed non-running services stay stopped: staging is adoption, and the next
            // `Start` arms the new spec. Keyed on run state, not `changed - stale`: an
            // autostart-only flip on a running service is changed but never stale. Nothing here
            // starts.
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

            // The surviving services whose card drifted, read while `cor.config` is still the
            // old config.
            let wire_changed = wire_drift(&cor.config, &new, &result.added, &providers);
            for svc in &wire_changed {
                if result.changed.contains(&svc.name) {
                    continue;
                }
                // No restage: the engine's recipe carries no description or rendered cadence,
                // so the card is all that changed.
                log_detail(&format!(
                    "Service `{}` display changed; applied (no restart needed)",
                    svc.name
                ));
            }

            // The stash install, last before the verdict is read: a removed service whose stop
            // edge ran after the running read above is handed back by the stash, which has
            // already seen it stop, so it is dropped here rather than orphaned and stranded.
            // One whose stop edge runs after this finds its stash entry and drops itself.
            let settled = cor
                .orphan_defs
                .install(std::mem::take(&mut result.orphan_defs));
            result.orphaned.retain(|name| !settled.contains(name));
            result.dropped.extend(settled);

            // An orphan keeps running until it stops on its own, marked so that a restart stops
            // it and nothing re-arms it; a dropped one, whichever of its stop and this reload
            // came first, has its status entry removed and its drop logged, and its parked
            // entry stays inert until a re-add's `Insert` replaces its recipe.
            for name in &result.orphaned {
                control.send(ServiceControl::Orphan(name.clone()));
                log_detail(&format!(
                    "service `{name}` removed from config; \
                     leaving its running instance (orphan - will not re-arm)"
                ));
            }
            for name in &result.dropped {
                reporter.drop_status(name);
                log_detail(&format!("service `{name}` removed from config"));
                daemon.service(name, "dropped", Some("removed from config"));
            }

            // Those that start with the daemon, by the seed each was given above.
            let starting: Vec<String> = added
                .iter()
                .filter(|seed| seed.state != PARKED_STATE && recipes.contains_key(&seed.name))
                .map(|seed| seed.name.clone())
                .collect();
            let orphaned = result.orphaned.clone();
            let adopted = result.adopted.clone();
            let dropped = result.dropped.clone();
            let stale = result.stale.clone();
            // What the operator can see changed: the definition drifts and the card-only
            // ones, counted once.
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
                &waiting,
                lanes,
                true,
            );
            // Before the config of record moves: the pool controller keeps, drains or forgets
            // each pool by the verdict.
            autoscale.on_reload(&new, &result, &running);
            // The post-reload order, so an added service lands at its config position. A live
            // `auto` copy is in no config and would sink to the bottom, so each ephemeral is
            // spliced after its base, read after the hand-off above.
            let order: Vec<String> = autoscale.live_order(&new);
            applied.added.clone_from(&result.added);
            applied.orphaned.clone_from(&result.orphaned);
            applied.stale.clone_from(&result.stale);
            // Field-wise: the stash is the `Arc` the reporter also holds, installed above.
            cor.config = *new;
            // The rich reload result rather than `narrate`, so the client renders the reconcile
            // outcome, not just a footer flash.
            eprintln!("afkd: {msg}");
            daemon.reload(&msg);
            if let Some(host) = host {
                host.broadcast_reload_result(
                    msg,
                    added,
                    wire_changed,
                    orphaned,
                    adopted,
                    &dropped,
                    stale,
                    &order,
                );
            }
            // Only now, after the verdict that seeds each one `starting`, does an added
            // service that starts with the daemon start. A rename starts its new name beside
            // the orphan of the old one, accepted as ADR-0028 records. Each `Start` is waited
            // on, so a service that arms has armed by the time the reload returns: the machine
            // reads the running set next, and a service whose `Start` still queued would be
            // neither running nor stopped to it.
            let mut arming = Vec::new();
            for name in &result.added {
                if starting.contains(name) {
                    let (ack, waiter) = AckWaiter::pair(&stop);
                    control.send_request(ControlRequest {
                        command: ServiceControl::Start {
                            name: name.clone(),
                            recipe: None,
                        },
                        ack: Some(ack),
                        scope: ControlScope::One,
                    });
                    arming.push(waiter);
                    log_detail(&format!("added service `{name}` (started)"));
                } else if recipes.contains_key(name) {
                    log_detail(&format!(
                        "added service `{name}` (stopped; autostart false)"
                    ));
                }
            }
            let deadline = Instant::now() + ARM_WAIT;
            for waiter in arming {
                let left = deadline.saturating_duration_since(Instant::now());
                let _ = waiter.wait(&SystemClock, &stop, Some(left));
            }
            Ok(applied)
        }
    }
}

/// How long a reload waits for the supervisor to take up the restarts it sent, so its log
/// line can say which ones wait for a run. The supervisor answers at its next dispatch.
const ADOPT_WAIT: Duration = Duration::from_secs(5);

/// How long a reload, or a joined machine's start, waits for the supervisor to take a `Start`
/// up: a service that arms has armed when the wait returns, and one it does not take up in time
/// is left to arm on its own.
const ARM_WAIT: Duration = Duration::from_secs(5);

/// The connector a joined daemon opens its link with, trusting the webpki roots; `None`,
/// said in the daemon log, when its TLS cannot be set up.
fn link_connector(daemon: &DaemonLog) -> Option<Arc<dyn Connect>> {
    match Tungstenite::webpki() {
        Ok(connect) => Some(Arc::new(connect)),
        Err(err) => {
            let line = format!("cloud: cannot set up the link's TLS ({err}); it runs nothing");
            eprintln!("afkd: {line}");
            daemon.reload(&line);
            None
        }
    }
}

/// The daemon as a [`Machine`] drives it: the one reload closure, the plugins it reloads
/// against, the control channel, the running set, the live lanes and the control socket that
/// tells the dashboards of each change, and the main loop's wake, which an install's or an
/// update's end reaches it by.
struct MachineSide<'a> {
    reload: &'a mut dyn FnMut(ConfigSource<'_>) -> Result<Applied, String>,
    plugins_root: &'a PluginsRoot,
    control: &'a ControlSender,
    reporter: &'a HeadlessReporter,
    daemon: &'a DaemonLog,
    queues: &'a QueueRegistry,
    host: Option<&'a SocketHost>,
    wake: &'a mpsc::Sender<Wake>,
}

impl CloudDaemon for MachineSide<'_> {
    fn reload(&mut self, source: ConfigSource<'_>) -> Result<Applied, String> {
        (self.reload)(source)
    }

    fn missing_plugins(&self, files: &BTreeMap<String, String>) -> Vec<String> {
        // A manifest that does not discover is the reload's fault to say, not a missing plugin.
        let (plugins, _) = self.plugins_root.discover();
        configload::missing_plugins(files, &plugins, crate::agents())
    }

    fn plugin_versions(
        &self,
        files: &BTreeMap<String, String>,
    ) -> BTreeMap<String, Option<String>> {
        let (plugins, _) = self.plugins_root.discover();
        configload::imported_versions(files, &plugins, crate::agents())
    }

    fn update(
        &self,
        generation: u64,
        ticket: u64,
        plugin: &str,
        configurations: Vec<(String, BTreeMap<String, String>)>,
    ) {
        // Detached, as an install is: a fetch takes minutes at worst.
        let wake = self.wake.clone();
        let plugin = plugin.to_owned();
        thread::spawn(move || {
            let outcome = updated(update_imported(&plugin, &configurations, crate::agents()));
            let _ = wake.send(Wake::Updated {
                generation,
                ticket,
                outcome,
            });
        });
    }

    fn install(&self, generation: u64, ticket: u64, organization: &str, plugins: Vec<String>) {
        // Detached: a fetch takes minutes at worst, and a quit does not wait for it. A wake
        // sent after the loop ended goes nowhere.
        let wake = self.wake.clone();
        let organization = organization.to_owned();
        thread::spawn(move || {
            let results = plugins
                .into_iter()
                .map(|plugin| {
                    let outcome = install_imported(&plugin, &organization);
                    Installed { plugin, outcome }
                })
                .collect();
            let _ = wake.send(Wake::Installed {
                generation,
                ticket,
                results,
            });
        });
    }

    fn placed(&self, organization: &str) -> Vec<String> {
        installed_for(organization)
    }

    fn uninstall(&self, plugin: &str) -> Result<(), String> {
        uninstall_plugin(plugin, crate::agents())
            .map(drop)
            .map_err(|err| err.to_string())
    }

    fn live(&self) -> HashSet<String> {
        self.reporter.running_snapshot()
    }

    fn start(&self, service: &str) {
        let stop = StopToken::new();
        let (ack, waiter) = AckWaiter::pair(&stop);
        self.control.send_request(ControlRequest {
            command: ServiceControl::Start {
                name: service.to_owned(),
                recipe: None,
            },
            ack: Some(ack),
            scope: ControlScope::One,
        });
        let _ = waiter.wait(&SystemClock, &stop, Some(ARM_WAIT));
    }

    fn stop(&self, service: &str) {
        delay_stop_on_request();
        self.control.send_request(ControlRequest {
            command: ServiceControl::Stop(service.to_owned()),
            ack: None,
            scope: ControlScope::Family,
        });
    }

    fn force(&self, service: &str) {
        self.control.send(ServiceControl::Force(service.to_owned()));
    }

    fn restart(&self, service: &str) {
        self.control.send(ServiceControl::Restart {
            name: service.to_owned(),
        });
    }

    fn forget(&self, service: &str) {
        self.control
            .send(ServiceControl::Remove(service.to_owned()));
        self.reporter.drop_status(service);
    }

    fn control(&self, verb: ServiceVerb, services: Vec<String>, settled: Settled) {
        // Send each one now, in order with what the loop sends next, by the socket's own mapping
        // and one copy at a time, as the CLI fans a family out; only the wait goes off the loop.
        let stop = StopToken::new();
        let waiters: Vec<Option<AckWaiter>> = services
            .iter()
            .map(|service| {
                let (_, command) =
                    crate::host::to_service_control(verb.control().command(service))?;
                let (ack, waiter) = AckWaiter::pair(&stop);
                self.control.send_request(ControlRequest {
                    command,
                    ack: Some(ack),
                    scope: ControlScope::One,
                });
                Some(waiter)
            })
            .collect();
        thread::spawn(move || {
            let deadline = Instant::now() + ANSWER_WAIT;
            let outcomes = waiters
                .into_iter()
                .map(|waiter| match waiter {
                    Some(waiter) => {
                        let left = deadline.saturating_duration_since(Instant::now());
                        waiter.wait(&SystemClock, &stop, Some(left))
                    }
                    // A verb the socket does not take is never sent.
                    None => LifecycleOutcome::Undelivered,
                })
                .collect();
            settled(outcomes);
        });
    }

    fn lanes(&self) -> Vec<String> {
        self.queues
            .declared()
            .into_iter()
            .map(|queue| queue.name)
            .collect()
    }

    fn capacities(&self) -> BTreeMap<String, u32> {
        self.queues
            .readings()
            .into_iter()
            .map(|reading| {
                let capacity = u32::try_from(reading.capacity).unwrap_or(u32::MAX);
                (reading.name, capacity)
            })
            .collect()
    }

    fn set_capacity(&self, lane: &str, capacity: u32) -> Option<u32> {
        apply_lane_capacity(self.queues, self.host, self.daemon, lane, capacity)
    }

    fn note(&self, line: &str) {
        eprintln!("afkd: {line}");
        self.daemon.reload(line);
    }
}

/// Sets `lane` on the live `queues` to admit `capacity` runs at once for a joined machine's
/// server, as the control socket's `QueueCapacity` command does: the effective capacity goes to
/// every dashboard attached to `host` as the socket broadcasts it, and on the `daemon` log's
/// transcript in the words an operator's `+` leaves. A daemon whose socket did not bind still
/// moves the lane. The capacity the lane admits now, or `None` with no such lane, when nothing
/// is set or sent.
fn apply_lane_capacity(
    queues: &QueueRegistry,
    host: Option<&SocketHost>,
    daemon: &DaemonLog,
    lane: &str,
    capacity: u32,
) -> Option<u32> {
    let effective = crate::host::set_lane_capacity(queues, lane, capacity)?;
    if let Some(host) = host {
        host.broadcast_queue_capacity(lane, effective);
    }
    daemon.control_from_server(&crate::host::queue_capacity_label(lane, effective));
    Some(effective)
}

/// The test affordance holding back each stop a joined machine sends a service, by the
/// milliseconds it names, read only in debug builds so a release build has no seam.
#[cfg(debug_assertions)]
const TEST_STOP_DELAY_ENV: &str = "AFKD_TEST_STOP_DELAY_MS";

/// Waits the milliseconds [`TEST_STOP_DELAY_ENV`] names before a joined machine stops a
/// service. A reload logs a copy placed on another machine before the stop that follows it
/// reaches the copy, and on a loaded machine that gap is long enough to read: the e2e that reads
/// the leaving copy's status after the line widens it with this, so the gap is there on every
/// run.
#[cfg(debug_assertions)]
fn delay_stop_on_request() {
    let delay = std::env::var(TEST_STOP_DELAY_ENV)
        .ok()
        .and_then(|ms| ms.parse().ok());
    if let Some(ms) = delay {
        thread::sleep(Duration::from_millis(ms));
    }
}

/// A release build has no test seam, so a stop is never held back.
#[cfg(not(debug_assertions))]
#[inline]
fn delay_stop_on_request() {}

/// The test affordance holding back each `Start` on its way to the supervisor, by the
/// milliseconds it names, read only in debug builds so a release build has no seam.
#[cfg(debug_assertions)]
const TEST_START_DELAY_ENV: &str = "AFKD_TEST_START_DELAY_MS";

/// Relays `rx` through a thread that sleeps the milliseconds [`TEST_START_DELAY_ENV`] names
/// before it forwards each `Start`, every request in the order sent and with its ack. A reload
/// that sends a `Start` and the configuration that drops it land within milliseconds on a
/// loaded machine; the e2e that reads what such a drop leaves behind widens that gap with this,
/// so it is there on every run. `rx` as is when the variable is not set.
#[cfg(debug_assertions)]
fn hold_starts(rx: mpsc::Receiver<ControlRequest>) -> mpsc::Receiver<ControlRequest> {
    let Some(delay) = std::env::var(TEST_START_DELAY_ENV)
        .ok()
        .and_then(|ms| ms.parse::<u64>().ok())
    else {
        return rx;
    };
    let (tx, held) = mpsc::channel();
    thread::spawn(move || {
        for request in rx {
            if matches!(request.command, ServiceControl::Start { .. }) {
                thread::sleep(Duration::from_millis(delay));
            }
            if tx.send(request).is_err() {
                break;
            }
        }
    });
    held
}

/// A release build has no test seam, so a `Start` is never held back.
#[cfg(not(debug_assertions))]
#[inline]
fn hold_starts(rx: mpsc::Receiver<ControlRequest>) -> mpsc::Receiver<ControlRequest> {
    rx
}

/// The test affordance driving the time a joined machine's link has been down by, naming a file
/// that holds the milliseconds to add to the machine's clock, read only in debug builds so a
/// release build has no seam.
#[cfg(debug_assertions)]
const TEST_LINK_CLOCK_ENV: &str = "AFKD_TEST_LINK_CLOCK";

/// A clock whose time is its start plus the milliseconds a file holds, 0 while the file is
/// absent, so an e2e moves a link's 8 and 9 minutes by writing one number. Its waits are the
/// system's, so the link's own pauses run in real time.
#[cfg(debug_assertions)]
struct DrivenClock {
    start: Instant,
    file: PathBuf,
}

#[cfg(debug_assertions)]
impl Clock for DrivenClock {
    fn now(&self) -> Instant {
        let ms = std::fs::read_to_string(&self.file)
            .ok()
            .and_then(|text| text.trim().parse().ok())
            .unwrap_or(0);
        self.start + Duration::from_millis(ms)
    }

    fn wait(&self, dur: Duration, stop: &StopToken) -> WaitOutcome {
        SystemClock.wait(dur, stop)
    }
}

/// The clock a joined machine's link is timed by: in a debug build, the [`DrivenClock`] of the
/// file [`TEST_LINK_CLOCK_ENV`] names; else the system's.
#[cfg(debug_assertions)]
fn link_clock() -> Arc<dyn Clock + Send + Sync> {
    match std::env::var_os(TEST_LINK_CLOCK_ENV) {
        Some(file) => Arc::new(DrivenClock {
            start: Instant::now(),
            file: PathBuf::from(file),
        }),
        None => Arc::new(SystemClock),
    }
}

/// A release build has no test seam, so the link is timed by the system's clock.
#[cfg(not(debug_assertions))]
fn link_clock() -> Arc<dyn Clock + Send + Sync> {
    Arc::new(SystemClock)
}

/// Installs the plugin a configuration imports as `plugin`, as `afk install <plugin>` does,
/// marked as installed for `organization`'s configurations. A source that declares another
/// plugin leaves `plugin` missing, so it fails rather than being fetched again; one an operator
/// installed meanwhile is there.
fn install_imported(plugin: &str, organization: &str) -> InstallOutcome {
    match install_plugin(plugin, InstalledFor::Organization(organization), &|_| {}) {
        Ok(report) if report.name == plugin => InstallOutcome::Placed(report.version),
        Ok(report) => {
            InstallOutcome::Failed(format!("its source declares the plugin `{}`", report.name))
        }
        Err(PluginVerbError::AlreadyInstalled { name, .. }) if name == plugin => {
            InstallOutcome::Present
        }
        Err(err) => InstallOutcome::Failed(err.to_string()),
    }
}

/// How the update of a plugin a configuration imports fared, as a machine answers its server: a
/// new version that does not load is kept from each configuration it breaks, named with each
/// error it adds there.
fn updated(outcome: UpdateOutcome) -> Updated {
    match outcome {
        UpdateOutcome::Advanced { from, to } => Updated::Moved { from, to },
        // `update_imported` resolves only plugins that load, so it never yields a restore;
        // were one to, the plugin now loads at `to`.
        UpdateOutcome::AlreadyCurrent { version } | UpdateOutcome::Restored { to: version } => {
            Updated::Current(version)
        }
        UpdateOutcome::Refused {
            version, problems, ..
        } => Updated::Kept(format!("{version} does not load {}", problems.join("; "))),
        UpdateOutcome::Failed { problem } => Updated::Kept(problem),
    }
}

/// Says a reload's verdict on stderr, in the daemon log and on every client's footer.
fn narrate_reload(
    daemon: &DaemonLog,
    host: Option<&SocketHost>,
    outcome: ReloadOutcome,
    msg: String,
) {
    eprintln!("afkd: {msg}");
    daemon.reload(&msg);
    if let Some(host) = host {
        host.broadcast_reload(outcome, msg);
    }
}

/// Records every declared lane on the live registry and writes the declared capacity back onto
/// each one `reassert` accepts, narrating and broadcasting only the lanes that moved: an
/// operator's runtime `+` lives in memory alone, so no config comparison can see it. A
/// slot-less lane counts as unmoved. Returns how many moved, which the verdict carries as its
/// own clause: every footer holds one line, so the lane flash is overwritten in the same
/// millisecond.
fn reassert_lanes(
    queues: &QueueRegistry,
    declared: &[afkd_lang::Queue],
    host: Option<&SocketHost>,
    log_detail: impl Fn(&str),
    reassert: impl Fn(&str) -> bool,
) -> usize {
    // Read before the apply, so "moved" is a fact about the registry.
    let before: Vec<(&str, usize)> = declared
        .iter()
        .filter(|q| reassert(&q.name))
        .filter_map(|q| Some((q.name.as_str(), queues.existing(&q.name)?.capacity())))
        .collect();
    queues.apply_capacity_where(declared, &reassert);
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

/// The detail line a drifted `bind { … }` block earns, the one setting a reload cannot apply.
const BIND_RESTART_NOTICE: &str = "`bind` endpoint changed; the daemon keeps the endpoint \
                                   it bound at startup (restart afkd to apply)";

/// The one-line reload verdict for the daemon log and the footer: the nonzero verdicts in a
/// fixed order, in the status line's grammar. `changed` counts definition and card drifts;
/// `stale` is a subset, so not counted; `removed` is `dropped`. `waiting`, the changed
/// services whose restart waits for their run in flight, follows by name as its own clause,
/// and `lanes` after it. All zero reads `no changes` on the fast path but `no service changes`
/// when the config of record did swap, which would otherwise deny a live top-level edit.
#[expect(
    clippy::too_many_arguments,
    reason = "one count per clause of the verdict it spells"
)]
fn reload_summary(
    added: usize,
    changed: usize,
    removed: usize,
    orphaned: usize,
    adopted: usize,
    waiting: &[String],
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
    let mut clauses = Vec::new();
    if !parts.is_empty() {
        clauses.push(parts.join(", "));
    }
    match waiting {
        [] => {}
        [one] => clauses.push(format!("{one} restarts once its run finishes")),
        many => clauses.push(format!(
            "{} restart once their runs finish",
            many.join(", ")
        )),
    }
    match lanes {
        0 => {}
        1 => clauses.push("1 queue restored to declared capacity".to_owned()),
        n => clauses.push(format!("{n} queues restored to declared capacity")),
    }
    if !clauses.is_empty() {
        format!("Config reloaded · {}", clauses.join(" · "))
    } else if applied {
        "Config reloaded · no service changes".to_owned()
    } else {
        "Config reloaded · no changes".to_owned()
    }
}

/// The wire seeds for a reload's added services, through the same [`service_state`] as the
/// attach snapshot, so they cross with full metadata and the state boot seeds: `starting` for
/// one the reload starts once this seed is broadcast, whose own events then settle it, and
/// [`PARKED_STATE`] for one with `autostart false`.
fn added_service_states(
    new: &Config,
    added: &[String],
    registry: &[(String, SandboxPolicy)],
    providers: &ProviderRegistry,
) -> Vec<ServiceState> {
    added
        .iter()
        .filter_map(|name| new.services.iter().find(|s| &s.name == name))
        .map(|svc| service_state(new, svc, registry, providers))
        .collect()
}

/// One service's [`ServiceState`] seed from the config, never probed: the one path the attach
/// snapshot and a reload-added service share. `providers` names a plugin kind's dashboard
/// noun and info rows.
pub(crate) fn service_state(
    config: &Config,
    svc: &Service,
    registry: &[(String, SandboxPolicy)],
    providers: &ProviderRegistry,
) -> ServiceState {
    ServiceState {
        name: svc.name.clone(),
        // `starting` for an autostart service, else parked.
        state: if svc.autostart {
            "starting"
        } else {
            PARKED_STATE
        }
        .to_owned(),
        trigger_label: trigger_label(svc),
        trigger_detail: trigger_detail(svc),
        trigger_fields: trigger_fields(svc),
        confined: uses_in_sandbox(config, svc, registry),
        group: svc.group.clone(),
        // `""` is the info view's "no `About` band" key.
        description: svc.description.clone(),
        // Stored resolved by `validate`; `""` is the "no `Queue` row" key.
        queue: svc.queue.as_ref().map_or_default(|q| q.name.clone()),
        // The level crosses beside the lane, since the `Queue` row names both.
        queue_priority: svc
            .queue
            .as_ref()
            .map_or_default(|q| q.priority.word().to_owned()),
        // A static property of the kind, so the tui never learns kinds exist.
        is_poller: is_poller(&svc.trigger.kind, providers),
        // Everything else is live or disk state, folded in by the daemon. The lane's capacity
        // in particular must be the live one, stamped by the host on the way out, never this
        // config's.
        ..ServiceState::default()
    }
}

/// Whether a trigger `kind` is a poller, driven by `drive_poll_loop`: every plugin trigger
/// kind, and no compiled-in one. Carried on the card, but not rendered.
fn is_poller(kind: &str, providers: &ProviderRegistry) -> bool {
    providers.plugins.trigger(kind).is_some()
}

/// A service's wire metadata: the config-derived fields a card renders. A reload's card drift
/// keys on these, so a re-worded description pushes a `Changed` and a state-only flip does
/// not; the lane and its level are in, or the `Queue` row would freeze on a client's boot seed.
fn wire_meta(ss: &ServiceState) -> (&str, &str, bool, &str, &str, &str, &str) {
    (
        &ss.trigger_label,
        &ss.trigger_detail,
        ss.confined,
        &ss.group,
        &ss.description,
        &ss.queue,
        &ss.queue_priority,
    )
}

/// The surviving services whose [`wire_meta`] drifted, each as its fresh [`ServiceState`]:
/// the cards a reload must push. This is where the drift the reconcile cannot see lives: a
/// re-wording, a respelled cadence. Call it while `old` is still the config of
/// record. An add is not a drift; `exclude` skips the added names.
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

/// The display noun for a compiled-in trigger `kind`, or `None`, a plugin kind among them:
/// `fswatch` is a grammar token, so its cell names what the service watches.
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

/// `s` with its first character upper-cased and, unlike `pretty_key`, no `_` substitution:
/// an unnamed kind should read visibly wrong (`Acme_pr_review`), not plausibly right.
fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// The `afk top` list's described cadence: the kind's display noun plus the one facet that
/// identifies its schedule (`Every 10m`, `Daily at 02:00`), values echoed as written so the
/// list and the info view agree. Two or more `at` entries compress to `{Name} ×{n}`; pollers
/// stay bare. Deliberately not the info view's vocabulary, which reads the config word.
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
        // The datum `trigger_fields` reads; an empty entry is absent, so `at ""` reads `Daily`.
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
    name.to_owned()
}

/// The per-kind ordered `(key, is_list)` settings table both trigger projections read, so
/// they cannot name different keys. Empty is the bare-kind fallback.
fn trigger_keys(kind: &str) -> &'static [(&'static str, bool)] {
    match kind {
        INTERVAL_KIND => &[("every", false), ("run_missed", false)],
        DAILY_KIND => &[
            ("at", true),
            ("day", true),
            ("timezone", false),
            ("run_missed", false),
        ],
        HOURLY_KIND => &[
            ("at", true),
            ("between", true),
            ("day", true),
            ("timezone", false),
            ("run_missed", false),
        ],
        MONTHLY_KIND => &[
            ("day", true),
            ("at", true),
            ("timezone", false),
            ("run_missed", false),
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

/// The structured info-view trigger config: each set key as an ordered `(key, value)` row,
/// spelled as the config writes it, values echoed as written, lists space-joined. Formatted
/// app-side so the settings tree never enters the pure core.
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
                Some(v) if !v.is_empty() => v.to_owned(),
                _ => continue,
            }
        };
        let key = afkd_lang::written_trigger_key(&service.trigger.kind, key);
        fields.push((key.to_owned(), value));
    }
    fields
}

/// The flat info-view trigger string: the kind plus ` · <key> <value>` per set key, the same
/// table as [`trigger_fields`], so the two cannot disagree.
fn trigger_detail(service: &Service) -> String {
    let mut detail = service.trigger.kind.clone();
    for (key, value) in trigger_fields(service) {
        let _ = write!(detail, " · {key} {value}");
    }
    detail
}

/// The supervisor's one [`SignalSource`]: forwarded signals and `afkd_quit` requests alike,
/// in order and each with its kind, so a second request changes nothing and a second signal
/// forces.
pub(crate) struct InterruptInbox {
    pending: Mutex<VecDeque<Interrupt>>,
    woken: Condvar,
}

impl InterruptInbox {
    /// An empty inbox.
    pub(crate) fn new() -> Self {
        Self {
            pending: Mutex::new(VecDeque::new()),
            woken: Condvar::new(),
        }
    }

    /// Raises one interrupt, waking a supervisor blocked in `next_interrupt`.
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
            pending = self
                .woken
                .wait(pending)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// The headless [`Reporter`]: it renders nothing, but keeps the running set a reload
/// reconciles against, and feeds the inbox, the reload listener, the status snapshot and the
/// daemon log.
pub(crate) struct HeadlessReporter {
    /// The services believed to be running.
    running: Mutex<HashSet<String>>,
    /// The force-abandoned services: their leaked thread still runs, so they stay in
    /// `running` (a removed one is orphaned, not dropped) but cannot adopt a staged recipe.
    /// Cleared when the thread finally joins.
    poisoned: Mutex<HashSet<String>>,
    /// The services a reload changed mid-run, restarting on the new recipe once the run ends.
    /// Cleared by the re-arm, a park or a crash.
    waiting: Mutex<HashSet<String>>,
    /// The inbox an `afkd_quit` raises.
    inbox: Arc<InterruptInbox>,
    /// The listener an `afkd_reload` feeds, the channel a SIGHUP uses.
    listener: Arc<SignalListener>,
    /// The status snapshot, once the service list is known; unset without a home.
    status: OnceLock<Arc<StatusHandle>>,
    /// The durable run tally, which every completed run lands in whether or not the control
    /// socket bound; unset without a home.
    tally: OnceLock<Arc<FileRunTally>>,
    /// The live queue lanes, once the boot build minted them, for an `afkd_queue` step. Here
    /// rather than only on the host, since the step must work on a socket-less daemon.
    lanes: OnceLock<Arc<QueueRegistry>>,
    /// The daemon log, recording daemon-level service lifecycle.
    daemon: Arc<DaemonLog>,
    /// Set at the drain edge: a quitting daemon refuses a reload.
    quitting: AtomicBool,
    /// What sends a service's call made with a `daemon` to that daemon.
    dialer: Arc<dyn DaemonDialer>,
}

impl HeadlessReporter {
    pub(crate) fn new(
        inbox: Arc<InterruptInbox>,
        listener: Arc<SignalListener>,
        daemon: Arc<DaemonLog>,
        dialer: Arc<dyn DaemonDialer>,
    ) -> Self {
        Self {
            running: Mutex::new(HashSet::new()),
            poisoned: Mutex::new(HashSet::new()),
            waiting: Mutex::new(HashSet::new()),
            inbox,
            listener,
            status: OnceLock::new(),
            tally: OnceLock::new(),
            lanes: OnceLock::new(),
            daemon,
            quitting: AtomicBool::new(false),
            dialer,
        }
    }

    /// Whether the daemon is quitting.
    pub(crate) fn is_quitting(&self) -> bool {
        self.quitting.load(Ordering::SeqCst)
    }

    /// How long `service`'s last completed run took, from the status model.
    pub(crate) fn last_run(&self, service: &str) -> Option<Duration> {
        self.status
            .get()?
            .last_run_ms(service)
            .map(Duration::from_millis)
    }

    /// Attaches the status snapshot (idempotent).
    pub(crate) fn set_status(&self, status: Arc<StatusHandle>) {
        let _ = self.status.set(status);
    }

    /// Attaches the run tally (idempotent).
    pub(crate) fn set_tally(&self, tally: Arc<FileRunTally>) {
        let _ = self.tally.set(tally);
    }

    /// Records one completed run of `service` in the run tally, if there is one. A parked or
    /// stopped run is no failure, as the host's live fold counts it.
    fn tally_run(&self, service: &str, failed: bool, elapsed: Duration) {
        if let Some(tally) = self.tally.get() {
            tally.record(service, failed, elapsed.as_millis() as u64);
        }
    }

    /// Says what a joined daemon's link and configuration are in the status snapshot, `None`
    /// for a daemon running its own files.
    pub(crate) fn set_cloud(&self, cloud: Option<CloudStatus>) {
        if let Some(status) = self.status.get() {
            status.set_cloud(cloud);
        }
    }

    /// Attaches the queue lanes (idempotent).
    pub(crate) fn set_lanes(&self, lanes: Arc<QueueRegistry>) {
        let _ = self.lanes.set(lanes);
    }

    /// The running service names, for reconciliation.
    fn running_snapshot(&self) -> HashSet<String> {
        lock(&self.running).clone()
    }

    /// Whether `name` is force-abandoned, for the reload wording.
    fn is_poisoned(&self, name: &str) -> bool {
        lock(&self.poisoned).contains(name)
    }

    /// Whether a reload's restart of `name` waits for its run in flight, for the reload
    /// wording.
    fn waits_for_run(&self, name: &str) -> bool {
        lock(&self.waiting).contains(name)
    }

    /// Stamps a clean exit into the status snapshot.
    fn mark_exited(&self, reason: &str) {
        if let Some(status) = self.status.get() {
            status.mark_exited(reason);
        }
    }

    /// Seeds a service parked into the status snapshot: a pool mint.
    pub(crate) fn seed_status(&self, name: &str) {
        self.seed_status_at(name, PARKED_STATE);
    }

    /// Seeds a service into the status snapshot at `state`: a reload add, `starting` for
    /// one the reload starts and parked otherwise.
    pub(crate) fn seed_status_at(&self, name: &str, state: &str) {
        if let Some(status) = self.status.get() {
            status.seed_service(name, state);
        }
    }

    /// Removes a service from the status snapshot: a reload drop, or a pool retire.
    pub(crate) fn drop_status(&self, name: &str) {
        if let Some(status) = self.status.get() {
            status.remove_service(name);
        }
    }
}

impl Reporter for HeadlessReporter {
    fn service_armed(&self, service: &str) {
        lock(&self.running).insert(service.to_owned());
        lock(&self.waiting).remove(service);
        self.daemon.service(service, "armed", None);
        if let Some(status) = self.status.get() {
            status.armed(service);
        }
    }

    fn service_paused(&self, service: &str, paused: bool) {
        if paused {
            lock(&self.running).remove(service);
            // The one place the poison lifts: this edge comes only once the abandoned
            // thread joins.
            lock(&self.poisoned).remove(service);
            lock(&self.waiting).remove(service);
            self.daemon.service(service, "stopped", None);
        } else {
            lock(&self.running).insert(service.to_owned());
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

    fn restart_after_run(&self, service: &str) {
        lock(&self.waiting).insert(service.to_owned());
        if let Some(status) = self.status.get() {
            status.restart_after_run(service);
        }
    }

    fn queue_waiting(&self, service: &str, queue: &str) {
        if let Some(status) = self.status.get() {
            status.queued(service, queue);
        }
        // The one per-beat verb in the transcript; see `DaemonLog::service`.
        self.daemon.service(service, "queued", Some(queue));
    }

    fn run_queue_waiting(&self, service: &str, queue: &str) {
        if let Some(status) = self.status.get() {
            status.run_queued(service, queue);
        }
        // As a pre-run wait writes it: a mid-run wait is as rare and as worth a line.
        self.daemon.service(service, "queued", Some(queue));
    }

    fn run_queue_entered(&self, service: &str) {
        if let Some(status) = self.status.get() {
            status.run_unqueued(service);
        }
    }

    fn check_started(&self, service: &str) {
        if let Some(status) = self.status.get() {
            status.checking(service);
        }
        // No transcript line: a check runs on every beat of every poller, forever.
    }

    fn check_finished(&self, service: &str) {
        if let Some(status) = self.status.get() {
            status.check_done(service);
        }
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
        self.tally_run(service, false, elapsed);
        if let Some(status) = self.status.get() {
            status.run_ok(service, elapsed.as_millis() as u64);
        }
    }

    fn run_failed(&self, service: &str, reason: &str, elapsed: Duration) {
        self.tally_run(service, true, elapsed);
        if let Some(status) = self.status.get() {
            status.run_failed(service, reason, elapsed.as_millis() as u64);
        }
    }

    fn run_parked(&self, service: &str, elapsed: Duration) {
        self.tally_run(service, false, elapsed);
        if let Some(status) = self.status.get() {
            status.run_parked(service, elapsed.as_millis() as u64);
        }
    }

    fn run_stopped(&self, service: &str, elapsed: Duration) {
        self.tally_run(service, false, elapsed);
        if let Some(status) = self.status.get() {
            status.run_stopped(service, elapsed.as_millis() as u64);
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
        lock(&self.waiting).remove(service);
        self.daemon.service(service, "crashed", Some(reason));
        if let Some(status) = self.status.get() {
            status.crashed(service, reason);
        }
    }

    fn service_abandoned(&self, service: &str, reason: &str) {
        // A verb of its own, so the transcript tells a re-armable crash from a poisoned
        // abandon, which read alike on the wire.
        self.daemon.service(service, "abandoned", Some(reason));
        lock(&self.poisoned).insert(service.to_owned());
        // Not removed from `running`: the thread is alive, so a removed poisoned service is
        // an orphan, not a dropped one.
        if let Some(status) = self.status.get() {
            status.crashed(service, reason);
        }
    }

    fn quit_requested(&self, _service: &str) -> Result<(), String> {
        // A request, not a signal: a second during the quit changes nothing.
        self.inbox.raise(Interrupt::Request);
        Ok(())
    }

    /// A service's call made with a `daemon`, sent to that daemon as `afk @host` sends it.
    fn daemon_call(
        &self,
        _service: &str,
        target: DaemonTarget<'_>,
        request: &DaemonRequest,
        stop: &StopToken,
    ) -> DaemonReply {
        self.dialer.call(target, request, stop)
    }

    fn reload_requested(&self, _service: &str) -> Result<(), String> {
        // A quitting daemon queues no reload, and says so to the body that asked.
        if self.is_quitting() {
            return Err(QUIT_REFUSAL.to_owned());
        }
        // The same coalescing channel a SIGHUP feeds; the step that asked finishes against
        // its original config.
        self.listener.request_reload();
        Ok(())
    }

    fn draining(&self) {
        self.quitting.store(true, Ordering::SeqCst);
    }

    fn queue_capacity_requested(&self, service: &str, queue: &str, capacity: usize) {
        // In memory and at once, on a socket-less daemon too. The clamp is
        // `set_lane_capacity`'s, which reads back what the lane holds.
        let Some(lanes) = self.lanes.get() else {
            return;
        };
        match crate::host::set_lane_capacity(lanes, queue, capacity as u32) {
            Some(effective) => self.daemon.control_from_service(
                service,
                &crate::host::queue_capacity_label(queue, effective),
            ),
            // Unreachable: every declared lane has a slot from boot. Logged, so it leaves a
            // trace.
            None => self
                .daemon
                .control_from_service(service, &format!("queue {queue}: no such lane")),
        }
    }
}

/// The dialer of a test's reporter, which reaches no daemon, as a run with no dialer answers.
#[cfg(test)]
pub(crate) struct NoDialer;

#[cfg(test)]
impl DaemonDialer for NoDialer {
    fn call(&self, _: DaemonTarget<'_>, request: &DaemonRequest, _: &StopToken) -> DaemonReply {
        Err(format!(
            "{}: this run reaches no daemon",
            request.call_name()
        ))
    }

    fn quit_local(&self) -> Result<(), String> {
        Err("this run reaches no daemon".to_owned())
    }

    fn reload_local(&self) -> Result<(), String> {
        Err("this run reaches no daemon".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::*;
    use afkd_engine::sync::StopToken;
    use afkd_engine::testutil::RecordingReporter;
    use afkd_wire::cloud::Configuration;

    use crate::testconfig::{broken_plugins_root, load_src, load_tree, load_tree_with, write_tree};

    /// A config as the files of its package tree, each a `(path under the config dir,
    /// text)`; its entry is `daemon.afk`.
    type Tree = Vec<(&'static str, String)>;

    /// The one-file tree whose `daemon.afk` is `src`.
    fn main_file(src: &str) -> Tree {
        vec![("daemon.afk", src.to_owned())]
    }

    /// The config-of-record a daemon holds for `files`: loaded under the registry every
    /// `headless_reload` below discovers from the root the test hands it, as boot loads it
    /// and as the reload loads the next generation — a load reads the discovered plugins'
    /// settings files, so a config loaded under another registry could differ from the
    /// reload's.
    fn load_discovered(files: &Tree) -> Config {
        let providers = ProviderRegistry::from_root_strict(&PluginsRoot::default())
            .expect("no root discovers no fault");
        load_tree_with(files, &providers)
    }

    /// `tree` with its `daemon.afk` rewritten by `edit`.
    fn edit_main(tree: &Tree, edit: impl Fn(&str) -> String) -> Tree {
        tree.iter()
            .map(|(rel, text)| match *rel {
                "daemon.afk" => (*rel, edit(text)),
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
        // A body's `afkd.reload()` enqueues onto the SAME coalescing reload channel a
        // SIGHUP / the wire `reload` feed. Once the daemon crosses its drain edge (ADR-0026)
        // it is answered with the refusal instead of queued — the restart reads the config
        // anyway, and the body that asked must not hear "queued". Each reader reports back
        // over a channel, so a missing enqueue fails on the timeout instead of hanging the
        // test.
        let listener = Arc::new(SignalListener::install().expect("install"));
        let reporter = HeadlessReporter::new(
            Arc::new(InterruptInbox::new()),
            Arc::clone(&listener),
            Arc::new(DaemonLog::disabled()),
            Arc::new(NoDialer),
        );
        let reader = || {
            let (tx, rx) = mpsc::channel();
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
            Err("the daemon is shutting down".to_owned()),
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
        // The inbox keeps each interrupt's kind, in arrival order: an `afkd.quit()` landing
        // after a SIGTERM is a request — which a draining supervisor ignores — not the
        // second signal that would force the quit.
        let inbox = Arc::new(InterruptInbox::new());
        let reporter = HeadlessReporter::new(
            Arc::clone(&inbox),
            Arc::new(SignalListener::install().expect("install")),
            Arc::new(DaemonLog::disabled()),
            Arc::new(NoDialer),
        );
        inbox.raise(Interrupt::Signal);
        assert_eq!(reporter.quit_requested("selfdev.update"), Ok(()));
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
            Arc::new(NoDialer),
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

    /// The whole `on_run` signature a `service(<kind>)` writes (reference §10.3).
    fn on_run_head(kind: &str) -> &'static str {
        match kind {
            "fswatch" => "on_run proc(run: afkd.Run, changes: list[str])",
            "webhook" => "on_run proc(run: afkd.Run, request: webhook.Request)",
            _ => "on_run proc(run: afkd.Run)",
        }
    }

    /// Builds a one-service config of `kind` with `settings` and returns that service's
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
        // never `00:15` — and the label names the cadence only: no timezone, `day` or
        // `run_missed` facet, and two or more `at`s compress to the count `trigger_fields`
        // reads. The detail shows only the keys the config set, `run_missed` last on every
        // time kind and echoed as written, `false` included.
        let rows: &[(&str, &str, &str, &str)] = &[
            ("interval", "every 30s", "Every 30s", "interval · every 30s"),
            ("interval", "every 1h", "Every 1h", "interval · every 1h"),
            ("interval", "every 2m", "Every 2m", "interval · every 2m"),
            (
                "interval",
                "every 1m~3m",
                "Every 1m~3m",
                "interval · every 1m~3m",
            ),
            (
                "interval",
                "every 24h; run_missed true",
                "Every 24h",
                "interval · every 24h · run_missed true",
            ),
            (
                "daily",
                r#"at [ "09:00" ]; day [ Mon, Tue ]; timezone "Asia/Tokyo""#,
                "Daily at 09:00",
                "daily · at 09:00 · day Mon Tue · timezone Asia/Tokyo",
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
                r#"at [ "02:00" ]; timezone "America/Vancouver"; run_missed true"#,
                "Daily at 02:00",
                "daily · at 02:00 · timezone America/Vancouver · run_missed true",
            ),
            (
                "daily",
                r#"at [ "02:00" ]; run_missed false"#,
                "Daily at 02:00",
                "daily · at 02:00 · run_missed false",
            ),
            (
                "daily",
                r#"at [ "02:00", "17:30" ]; day [ Mon, Tue, Wed, Thu, Fri ]
                   timezone "Africa/Nairobi"; run_missed true"#,
                "Daily ×2",
                "daily · at 02:00 17:30 · day Mon Tue Wed Thu Fri · timezone Africa/Nairobi \
                 · run_missed true",
            ),
            (
                "hourly",
                r#"at [ ":15" ]; between [ "08:00", "20:00" ]"#,
                "Hourly at :15",
                "hourly · at :15 · between 08:00 20:00",
            ),
            (
                "hourly",
                r#"at [ ":15" ]; between [ "08:00", "20:00" ]; day [ Sat, Sun ]"#,
                "Hourly at :15",
                "hourly · at :15 · between 08:00 20:00 · day Sat Sun",
            ),
            (
                "hourly",
                r#"at [ ":15" ]; run_missed true"#,
                "Hourly at :15",
                "hourly · at :15 · run_missed true",
            ),
            (
                "hourly",
                r#"at [ ":00", ":30" ]"#,
                "Hourly ×2",
                "hourly · at :00 :30",
            ),
            (
                "monthly",
                r#"day [ 1, 15, Last ]; at [ "09:00" ]; timezone "Asia/Kolkata""#,
                "Monthly at 09:00",
                "monthly · day 1 15 Last · at 09:00 · timezone Asia/Kolkata",
            ),
            (
                "monthly",
                r#"day [ 1 ]; at [ "06:00" ]; run_missed true"#,
                "Monthly at 06:00",
                "monthly · day 1 · at 06:00 · run_missed true",
            ),
            (
                "monthly",
                r#"day [ First_Mon ]; at [ "09:15" ]"#,
                "Monthly at 09:15",
                "monthly · day First_Mon · at 09:15",
            ),
            (
                "monthly",
                r#"day [ First_Mon ]; at [ "17:15" ]"#,
                "Monthly at 17:15",
                "monthly · day First_Mon · at 17:15",
            ),
            (
                "monthly",
                r#"day [ First_Mon ]; at [ "09:15", "13:15", "17:15" ]"#,
                "Monthly ×3",
                "monthly · day First_Mon · at 09:15 13:15 17:15",
            ),
            // A list item with a space in it and wide glyphs, so a list item and the list's
            // own separator read alike, and a glob full of the separator's neighbours —
            // `match`, spelled as the config wrote it, not as it lowered (`glob`).
            (
                "fswatch",
                r#"paths [ "src/", "docs/設計 ノート/" ]; events [ Create, Modify ]
                   match [ "**/*.{md,rs}" ]; debounce 2s"#,
                "Filesystem",
                "fswatch · paths src/ docs/設計 ノート/ · events Create Modify · \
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
            // The duplicated-surface parity rule (`crates/client/src/parity.rs`): the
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

        // An empty `at` is absent, not a facet: never `Daily at `. The checker refuses an
        // empty time, so the service loads with one and has it emptied after.
        let mut config = load_src(&trigger_src("daily", r#"at [ "02:00" ]"#));
        let svc = config.services.iter_mut().find(|s| s.name == "s").unwrap();
        svc.trigger.settings =
            afkd_lang::SettingsTree::from_entries(vec![afkd_lang::SettingsEntry {
                key: "at".to_owned(),
                line: svc.trigger.line,
                value: Some(afkd_lang::SettingsValue::Scalar(String::new())),
                block: None,
            }]);
        assert_eq!(trigger_label(svc), "Daily", "an empty at: the label");
        assert_eq!(
            trigger_detail(svc),
            "daily · at ",
            "an empty at: the detail"
        );
    }

    #[test]
    fn trigger_keys_name_only_schema_keys() {
        // The info view's key table and the language's trigger schemas name one key set: a
        // key the table reads that the schema lacks is a row no config can ever fill.
        for kind in afkd_lang::schema::TRIGGER_KINDS {
            let schema = afkd_lang::schema::trigger(kind).unwrap();
            let names = schema.settings.names();
            for &(key, _) in trigger_keys(kind) {
                let key = afkd_lang::written_trigger_key(kind, key);
                assert!(
                    names.contains(&key),
                    "{kind}: the info view reads `{key}`, which the schema lacks: {names:?}"
                );
            }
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
        svc.trigger.kind = kind.to_owned();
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
            label_of("monthly", r#"day [ First_Mon ]; at [ "09:15" ]"#),
            label_of("monthly", r#"day [ First_Mon ]; at [ "09:15", "17:15" ]"#),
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
    fn presenting_registry(root: &Path) -> ProviderRegistry {
        for name in ["helpdesk", "ops_feed"] {
            let dir = root.join(name);
            std::fs::create_dir_all(&dir).expect("mk the plugin dir");
            std::fs::write(
                dir.join(afkd_plugin_host::plugins::MANIFEST_FILENAME),
                format!(
                    "name = \"{name}\"\nversion = \"0.1.0\"\nproto = 2\nshape = \"provider\"\n\
                     source = \"https://example.com/{name}\"\nexec = \"bot\"\n\n\
                     [[kind]]\nname = \"{name}\"\nrole = \"trigger\"\nmain = true\n\
                     [[kind.setting]]\nname = \"board\"\ntype = \"str\"\n\
                     [[kind.setting]]\nname = \"label\"\ntype = \"list[str]\"\n\
                     [[kind.setting]]\nname = \"every\"\ntype = \"duration\"\n\
                     [[kind.slot]]\nname = \"on_run\"\n\
                     param = [ {{ name = \"run\", type = \"afkd.Run\" }} ]\n"
                ),
            )
            .expect("manifest");
        }
        let (plugins, faults) = afkd_plugin_host::plugins::Plugins::load_from(root);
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
            MANUAL_KIND,
            WEBHOOK_KIND,
        ] {
            assert!(!is_poller(kind, &providers), "{kind} is not a poller");
        }
    }

    #[test]
    fn wire_meta_drifts_on_card_metadata_not_live_state() {
        // A card edit is a `Changed` metadata drift (not an orphan+re-add): `wire_meta`
        // carries the description, the lane and the level, so two `ServiceState`s differing only in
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
            description: String::new(),
            queue: "ops.heavy".into(),
            queue_priority: "Normal".into(),
            queue_capacity: None,
            waiting_on: None,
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
            faulted_since_arm: false,
            runs_total: 0,
            run_failures_total: 0,
            run_time_total_ms: 0,
            ok_run_time_total_ms: 0,
        };
        let drifts = [
            (
                "a re-worded description",
                ServiceState {
                    description: "mails the 每日 digest ✓".into(),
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
                    queue_priority: "High".into(),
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

    /// The cosmetic-edit fixture, parameterised on the thing a card renders that a
    /// **stripped** definition cannot see: a service's `description` (zeroed by
    /// `StripSpans`). Three services across packages, so the one that drifted is picked out
    /// of a set — and the two that must not drift are the awkward ones: `lun.sweep` names a
    /// wide emoji and sits in another package's queue lane, and `keeper` names **no**
    /// description at all, so it renders the no-`About`-band card a real config is mostly
    /// made of. `None` is a service with no `description` line, the one an operator adds a
    /// description to.
    fn cosmetic_fixture(description: Option<&str>) -> Tree {
        let description_line = description.map_or_default(|d| format!(r#"description "{d}""#));
        vec![
            (
                "daemon.afk",
                r#"import "afkd"; import "svc:interval"

                import "lun"

                keeper :: service(interval) {
                  every    1m~3m
                  work_dir "/repo"
                  on_run proc(run: afkd.Run) {
                    $ true
                  }
                }
                "#
                .to_owned(),
            ),
            ("ops/ops.afk", "\n\nheavy :: queue\n".to_owned()),
            (
                "lun/lun.afk",
                format!(
                    r#"import "afkd"; import "svc:interval"; import "svc:daily"

                    import "ops"

                    refine :: service(interval) {{
                      every    1m
                      work_dir "/repo"
                      {description_line}
                      on_run proc(run: afkd.Run) {{
                        $ mongosh --quiet --eval 'db.serverStatus().uptime'
                      }}
                    }}

                    sweep :: service(daily) {{
                      at          [ "02:00" ]
                      work_dir    "/repo"
                      description "{SWEEP_DESCRIPTION}"
                      queue       ops.heavy
                      on_run proc(run: afkd.Run) {{
                        $ true
                      }}
                    }}
                    "#
                ),
            ),
        ]
    }

    /// The sentence [`cosmetic_fixture`]'s `lun.sweep` writes, which no edit there touches.
    const SWEEP_DESCRIPTION: &str = "掃除 🧹 — the wide one";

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
        // Adding or re-wording a `description` leaves the config *behaving* identically —
        // `StripSpans` zeroes the field — so the reload's first question answers "no-op". The
        // second question sees that the card changed: `wire_drift` reports it, which keeps a
        // re-worded service off the 🕸️ stale path. The other direction pins what the
        // earlier side renders: the empty string that is the info view's "no `About` band"
        // key, or the sentence it carried.
        let rows = [
            (
                "an added description",
                cosmetic_fixture(None),
                cosmetic_fixture(Some(ADVERSARIAL_DESCRIPTION)),
            ),
            (
                "a re-worded description",
                cosmetic_fixture(Some("ships nightly")),
                cosmetic_fixture(Some(ADVERSARIAL_DESCRIPTION)),
            ),
        ];
        let card = |state: &ServiceState| state.description.clone();
        let expected = [
            (ADVERSARIAL_DESCRIPTION, ""),
            (ADVERSARIAL_DESCRIPTION, "ships nightly"),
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
                fresh,
                "{what}: the fresh card carries the value verbatim — untrimmed, with its \
                 doubled interior space intact",
            );
            let reverse = wire_drift(&new, &old, &[], &ProviderRegistry::builtin());
            assert_eq!(
                card(&reverse[0]),
                back,
                "{what}: the card goes back to the earlier sentence, or to none",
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
            "import \"afkd\"; import \"svc:interval\"\n\n{declaration}\n\n\
             builder :: service(interval) {{\n\
             \x20 every    1m\n\
             \x20 queue    heavy(priority=High)\n\
             \x20 on_run proc(run: afkd.Run) {{\n\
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
                "daemon.afk",
                r#"import "afkd"; import "svc:interval"

                import "ops"

                b :: service(interval) {
                  every    1s
                  work_dir "/repo"
                  queue    ops.heavy
                  on_run proc(run: afkd.Run) {
                    $ true
                  }
                }

                unqueued :: service(interval) {
                  every    1s
                  work_dir "/repo"
                  on_run proc(run: afkd.Run) {
                    $ true
                  }
                }
                "#,
            ),
            (
                "ops/ops.afk",
                r#"import "afkd"; import "svc:interval"

                heavy :: queue

                a :: service(interval) {
                  every    1s
                  work_dir "/repo"
                  queue    heavy
                  on_run proc(run: afkd.Run) {
                    $ true
                  }
                }

                urgent :: service(interval) {
                  every    1s
                  work_dir "/repo"
                  queue    heavy(priority=High)
                  on_run proc(run: afkd.Run) {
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
        // `queue heavy` seeds `Normal` — the level it actually carries — not `""`, so the row
        // can never leave the operator guessing whether the daemon knows the level.
        let level_of = |name: &str| state_of(name).queue_priority;
        assert_eq!(
            level_of("ops.a"),
            "Normal",
            "a bare `queue NAME` seeds its default level, not an empty one"
        );
        assert_eq!(level_of("ops.urgent"), "High", "a declared level seeds it");
        assert_eq!(
            level_of("unqueued"),
            "",
            "a lane-less service has no level to seed"
        );
    }

    #[test]
    fn reload_summary_speaks_the_status_line_grammar() {
        // The verdicts in fixed order, each zero dropped wherever it sits. A metadata-only
        // edit names `changed`, never "0 changes"; an add is the bare count like every other
        // verdict. The two all-zero routes say different things: the fast path swapped
        // nothing ("no changes"), while the applied arm swapped the config-of-record for an
        // edit no service reaches, such as a `bind` endpoint, so "no changes" would deny a
        // live edit. A changed service whose restart waits for its run is named in a clause
        // of its own, singular or plural, before the lanes. A lane put back to its declared
        // capacity is not a service verdict: it trails as its own clause, and stands alone
        // when no service moved, on either arm.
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
                reload_summary(
                    added,
                    changed,
                    removed,
                    orphaned,
                    adopted,
                    &[],
                    lanes,
                    applied
                ),
                want
            );
        }
        let one = ["lunchbox.develop".to_owned()];
        let two = ["lunchbox.develop".to_owned(), "媒体.build".to_owned()];
        for (waiting, lanes, want) in [
            (
                &one[..],
                0,
                "Config reloaded · 1 added, 2 changed · lunchbox.develop restarts once its run \
                 finishes",
            ),
            (
                &two[..],
                1,
                "Config reloaded · 1 added, 2 changed · lunchbox.develop, 媒体.build restart \
                 once their runs finish · 1 queue restored to declared capacity",
            ),
        ] {
            assert_eq!(reload_summary(1, 2, 0, 0, 0, waiting, lanes, true), want);
        }

        // The daemon mints this line and `afk top` passes it through verbatim, so it is held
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
            for (lanes, waiting) in [0, 1, 2].into_iter().zip([&[][..], &one[..], &two[..]]) {
                for applied in [false, true] {
                    let line = reload_summary(
                        added, changed, removed, orphaned, adopted, waiting, lanes, applied,
                    );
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

    /// The one fixture both halves build from: a service in a **package** on a **jittered
    /// range** interval (`lun::refine`, `every 1m~3m`), the shape whose countdown must still
    /// reach a client, plus a fixed-cadence sibling so the countdown is asserted over more
    /// than one trigger shape.
    fn namespaced_fixture() -> Tree {
        vec![
            ("daemon.afk", "\n\nimport \"lun\"\n".to_owned()),
            (
                "lun/lun.afk",
                r#"import "afkd"; import "svc:interval"

                refine :: service(interval) {
                  every    1m~3m
                  work_dir "/repo"
                  on_run proc(run: afkd.Run) {
                    $ true
                  }
                }

                sweep :: service(interval) {
                  every    45s
                  work_dir "/repo"
                  on_run proc(run: afkd.Run) {
                    $ true
                  }
                }
                "#
                .to_owned(),
            ),
        ]
    }

    /// Drives exactly one trigger beat of `recipe`. An already-stopped token makes the beat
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
    /// pool service it holds no pool, so `live_order` is plain config order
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
            false,
        )
    }

    /// The recipes a **reload** hands the supervisor for `src`, built with `observer` as the
    /// build path's reporter. The config-of-record starts empty, so every service in `src`
    /// reconciles as *added* — the reload-added case whose report fan-out the tests pin.
    fn reload_recipes(files: &Tree, observer: &Arc<dyn Reporter>) -> Vec<SupervisedService> {
        let (_dir, path) = write_tree(files);
        let daemon = Arc::new(DaemonLog::disabled());
        let reporter = Arc::new(HeadlessReporter::new(
            Arc::new(InterruptInbox::new()),
            Arc::new(SignalListener::install().expect("install")),
            Arc::clone(&daemon),
            Arc::new(NoDialer),
        ));
        let (control, control_rx) = control_channel();
        // Answered, so no `Start` the reload waits on is left to wait out its bound.
        let control_rx = answering(control_rx, |_| {});
        let mut cor = ConfigOfRecord::default();
        let _ = headless_reload(
            ConfigSource::Files(&path),
            &PluginsRoot::default(),
            None,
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
            .filter_map(|command| match command {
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
            select_confiner(&config),
            None,
            Some(Arc::clone(observer)),
            LogFormat::Console,
            afkd_system::cgroup::MemoryCeilings::undetected(),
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
        // string — an edit to either call site fails here. A reload half whose services'
        // `ReportHandle`s wrapped the bare `HeadlessReporter`, which fans out to no client,
        // would record nothing while boot recorded a countdown.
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
                "next_run:lun.refine:some".to_owned(),
                "next_run:lun.sweep:some".to_owned(),
            ],
            "the shared value must be the namespaced services' countdowns, not nothing",
        );
    }

    /// A service in a package whose `on_start` is a long shell one-liner guarded by a `||`
    /// fallback, parameterised on the two axes the reload tests vary: the resolved `autostart`
    /// and the `on_start` command that drifts. A sibling service is always present so "the
    /// changed one" is picked out of a set rather than being the whole config.
    fn drift_fixture(autostart: bool, init: &str) -> Tree {
        vec![
            ("daemon.afk", "\n\nimport \"infra\"\n".to_owned()),
            (
                "infra/infra.afk",
                format!(
                    r#"import "afkd"; import "svc:interval"

                    keeper :: service(interval) {{
                      every    1m~3m
                      work_dir "/repo"
                      on_run proc(run: afkd.Run) {{
                        $ true
                      }}
                    }}

                    mongo :: service(interval) {{
                      every     45s
                      work_dir  "/repo"
                      autostart {autostart}
                      on_start proc() {{
                        $ {init}
                      }}
                      on_run proc(run: afkd.Run) {{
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

    /// Reloads `old` onto `new` with `running` marked as the running set over a **real**
    /// `DaemonLog`, and hands back every supervisor command the apply path emitted, labelled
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
        reload_run_with(&PluginsRoot::default(), old, new, running, prep)
    }

    /// [`reload_run`] whose reload discovers its plugins under `plugins`; the config of
    /// record is still [`load_discovered`]'s.
    fn reload_run_with(
        plugins: &PluginsRoot,
        old: &Tree,
        new: &Tree,
        running: &[&str],
        prep: impl FnOnce(&HeadlessReporter),
    ) -> (Vec<String>, Vec<String>) {
        let (mut commands, log) = reload_chain(plugins, old, &[new], running, prep);
        (commands.remove(0), log)
    }

    /// [`reload_run_with`] over a chain of reloads, `old` onto each of `news` in turn, on one
    /// daemon: the config of record, the orphan stash and the running set carry from one
    /// reload to the next. Hands back the commands of each reload, then the daemon log.
    fn reload_chain(
        plugins: &PluginsRoot,
        old: &Tree,
        news: &[&Tree],
        running: &[&str],
        prep: impl FnOnce(&HeadlessReporter),
    ) -> (Vec<Vec<String>>, Vec<String>) {
        let written: Vec<_> = news.iter().map(|tree| write_tree(tree)).collect();
        let home = written[0].0.path();
        let daemon = Arc::new(DaemonLog::start(
            home,
            LogFormat::Console,
            Arc::new(SystemLogClock::new()),
        ));
        let reporter = Arc::new(HeadlessReporter::new(
            Arc::new(InterruptInbox::new()),
            Arc::new(SignalListener::install().expect("install")),
            Arc::clone(&daemon),
            Arc::new(NoDialer),
        ));
        // The real running-set mutator, so the snapshot the apply path reads is built the
        // way the daemon builds it. (A *crashed* service is the same input here: its
        // `service_crashed` edge removes the name from this very set.)
        for name in running {
            reporter.service_armed(name);
        }
        prep(&reporter);
        let (control, control_rx) = control_channel();
        let control_rx = answering(control_rx, |_| {});
        let mut cor = ConfigOfRecord {
            config: load_discovered(old),
            ..ConfigOfRecord::default()
        };
        let observer = Arc::new(RecordingReporter::new().recording_next_run()) as Arc<dyn Reporter>;
        let mut commands = Vec::new();
        for (_, path) in &written {
            let _ = headless_reload(
                ConfigSource::Files(path),
                plugins,
                None,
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
            commands.push(
                through_barrier(&control, &control_rx)
                    .map(command_label)
                    .collect(),
            );
        }
        (commands, daemon_log_lines(home))
    }

    /// `command` as `Variant:name`, the recipe being opaque trait objects.
    fn command_label(command: ServiceControl) -> String {
        match command {
            ServiceControl::Insert(svc) => format!("Insert:{}", svc.name),
            ServiceControl::Restage { name, .. } => format!("Restage:{name}"),
            ServiceControl::Adopt { name, .. } => format!("Adopt:{name}"),
            ServiceControl::Orphan(name) => format!("Orphan:{name}"),
            ServiceControl::Start { name, .. } => format!("Start:{name}"),
            ServiceControl::Stop(name) => format!("Stop:{name}"),
            ServiceControl::Restart { name } => format!("Restart:{name}"),
            other => format!("{other:?}"),
        }
    }

    /// [`reload_chain`] with no barrier between the reloads and a supervisor slow to take each
    /// `Start` up: it holds each one for `hold`, then arms it through the real reporter, and
    /// only then answers it. The reloads of `news` run back to back, as a link's second
    /// configuration lands on its first, and every command comes back in one list, in the order
    /// sent, beside the daemon log. `old` is the config of record, none of it running.
    fn reload_racing_its_starts(
        old: &Tree,
        news: &[&Tree],
        hold: Duration,
    ) -> (Vec<String>, Vec<String>) {
        let written: Vec<_> = news.iter().map(|tree| write_tree(tree)).collect();
        let home = written[0].0.path();
        let daemon = Arc::new(DaemonLog::start(
            home,
            LogFormat::Console,
            Arc::new(SystemLogClock::new()),
        ));
        let reporter = Arc::new(HeadlessReporter::new(
            Arc::new(InterruptInbox::new()),
            Arc::new(SignalListener::install().expect("install")),
            Arc::clone(&daemon),
            Arc::new(NoDialer),
        ));
        let (control, control_rx) = control_channel();
        let arming = Arc::clone(&reporter);
        let control_rx = answering(control_rx, move |command| {
            if let ServiceControl::Start { name, .. } = command {
                thread::sleep(hold);
                arming.service_paused(name, false);
                arming.service_armed(name);
            }
        });
        let mut cor = ConfigOfRecord {
            config: load_discovered(old),
            ..ConfigOfRecord::default()
        };
        let observer = Arc::new(RecordingReporter::new().recording_next_run()) as Arc<dyn Reporter>;
        for (_, path) in &written {
            let _ = headless_reload(
                ConfigSource::Files(path),
                &PluginsRoot::default(),
                None,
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
        }
        let commands = through_barrier(&control, &control_rx)
            .map(command_label)
            .collect();
        (commands, daemon_log_lines(home))
    }

    #[test]
    fn a_reload_right_after_an_add_orphans_the_service_it_started() {
        // A service a reload adds and starts is the running set's the moment that reload
        // returns, so the reload that drops it next finds it running and orphans it: the
        // supervisor stops it, and nothing re-arms it. Returned before its `Start` had armed,
        // the add left the service neither running nor stopped: the next reload dropped it,
        // forgetting its row, and the queued `Start` armed it after, listed with nothing to stop
        // it. The supervisor here takes 300ms to arm each `Start`, so the gap is there on every
        // run.
        let with = main_file(
            "import \"afkd\"; import \"svc:interval\"\n\n\
             svc :: service(interval) {\n\
             \x20 every 1h\n\
             \x20 on_run proc(run: afkd.Run) {\n\
             \x20   $ true\n\
             \x20 }\n\
             }\n",
        );
        let without = main_file("\n");
        let (commands, log) =
            reload_racing_its_starts(&without, &[&with, &without], Duration::from_millis(300));
        assert!(
            commands.iter().any(|command| command == "Orphan:svc"),
            "the service the add armed is orphaned, not dropped: {commands:?}"
        );
        assert!(
            log.iter().any(|line| line
                .contains("service `svc` removed from config; leaving its running instance")),
            "the log says the running instance is left: {log:?}"
        );
        assert!(
            !log.iter()
                .any(|line| line.ends_with("service `svc` removed from config")),
            "the log does not say the service was dropped: {log:?}"
        );
    }

    /// The name of the command [`through_barrier`] marks the end of a reload's commands with.
    const BARRIER: &str = "\u{0}barrier";

    /// Answers `rx` on a thread as the supervisor would: `act` sees each command first, then
    /// each `Adopt` is acked `Completed`, its restart under way, and each `Start` likewise, its
    /// arm done, and every command goes on to the receiver returned, in the order sent. The
    /// thread ends when every sender drops.
    fn answering(
        rx: mpsc::Receiver<ControlRequest>,
        mut act: impl FnMut(&ServiceControl) + Send + 'static,
    ) -> mpsc::Receiver<ServiceControl> {
        let (tx, answered) = mpsc::channel();
        thread::spawn(move || {
            for request in rx {
                act(&request.command);
                if let (ServiceControl::Adopt { .. } | ServiceControl::Start { .. }, Some(ack)) =
                    (&request.command, request.ack)
                {
                    ack.resolve(LifecycleOutcome::Completed);
                }
                let _ = tx.send(request.command);
            }
        });
        answered
    }

    /// The commands [`answering`] passed on since the last call, up to a barrier sent now, so
    /// none still on its way is missed.
    fn through_barrier<'a>(
        control: &ControlSender,
        answered: &'a mpsc::Receiver<ServiceControl>,
    ) -> impl Iterator<Item = ServiceControl> + 'a {
        control.send(ServiceControl::Remove(BARRIER.to_owned()));
        answered.iter().take_while(
            |command| !matches!(command, ServiceControl::Remove(name) if name == BARRIER),
        )
    }

    /// Reloads `src` onto `cor` through the real `headless_reload`, over a `queues` registry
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
            Arc::new(NoDialer),
        ));
        // Answered, not dropped: the apply path sends the added service's `Insert` and `Start`
        // down this channel, and this harness reads the registry rather than the commands.
        let (control, control_rx) = control_channel();
        let _answered = answering(control_rx, |_| {});
        let observer = Arc::new(RecordingReporter::new()) as Arc<dyn Reporter>;
        let _ = headless_reload(
            ConfigSource::Files(&path),
            &PluginsRoot::default(),
            None,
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

    /// A configuration's `daemon.afk`: its `builder` echoes, confined to `strict` when
    /// `sandboxed`.
    fn configuration_src(sandboxed: bool) -> String {
        let (policy, confined) = if sandboxed {
            ("strict :: jail { network [] }\n\n", "  jail strict\n")
        } else {
            ("", "")
        };
        format!(
            "import \"afkd\"; import \"svc:interval\"\n\n{policy}\
             // 監視 — the configuration's builder\n\
             builder :: service(interval) {{\n\
             \x20 every 1h\n{confined}\
             \x20 on_run proc(run: afkd.Run) {{\n\
             \x20   $ echo \"ビルド\"\n\
             \x20 }}\n\
             }}\n"
        )
    }

    /// Reloads the configurations `sent`, each `(name, daemon.afk)`, onto `cor` as a joined
    /// daemon does, its state dir `state`, on a chokepoint built with no confiner.
    fn cloud_reload(
        cor: &mut ConfigOfRecord,
        sent: &[(&str, &str)],
        state: &Path,
    ) -> Result<Applied, String> {
        let daemon = Arc::new(DaemonLog::disabled());
        cloud_reload_over(cor, sent, &[], &QueueRegistry::new(), state, &daemon)
    }

    /// [`cloud_reload`] that keeps the configurations `unchanged` running unread, onto the lanes
    /// `queues`, its lines in the daemon log `daemon`.
    fn cloud_reload_over(
        cor: &mut ConfigOfRecord,
        sent: &[(&str, &str)],
        unchanged: &[&str],
        queues: &Arc<QueueRegistry>,
        state: &Path,
        daemon: &Arc<DaemonLog>,
    ) -> Result<Applied, String> {
        let configurations: BTreeMap<String, Configuration> = sent
            .iter()
            .map(|(name, src)| {
                let files = BTreeMap::from([("daemon.afk".to_owned(), (*src).to_owned())]);
                let configuration = Configuration {
                    files,
                    machine: "orbit".to_owned(),
                    machines: BTreeSet::from(["orbit".to_owned()]),
                    elsewhere: BTreeSet::new(),
                };
                ((*name).to_owned(), configuration)
            })
            .collect();
        let unchanged: BTreeSet<String> = unchanged.iter().map(|name| (*name).to_owned()).collect();
        cloud_reload_of(
            cor,
            &configurations,
            &unchanged,
            &BTreeMap::new(),
            queues,
            state,
            daemon,
        )
    }

    /// [`cloud_reload_over`] of `configurations` as sent, those in `refused` refused for the
    /// lines they map to, whatever their files say.
    fn cloud_reload_of(
        cor: &mut ConfigOfRecord,
        configurations: &BTreeMap<String, Configuration>,
        unchanged: &BTreeSet<String>,
        refused: &BTreeMap<String, Vec<String>>,
        queues: &Arc<QueueRegistry>,
        state: &Path,
        daemon: &Arc<DaemonLog>,
    ) -> Result<Applied, String> {
        let reporter = Arc::new(HeadlessReporter::new(
            Arc::new(InterruptInbox::new()),
            Arc::new(SignalListener::install().expect("install")),
            Arc::clone(daemon),
            Arc::new(NoDialer),
        ));
        // Answered, not dropped: the apply path sends each added service's `Insert` and
        // `Start` down it.
        let (control, control_rx) = control_channel();
        let _answered = answering(control_rx, |_| {});
        let observer = Arc::new(RecordingReporter::new()) as Arc<dyn Reporter>;
        headless_reload(
            ConfigSource::Cloud {
                server: "https://app.afkd.example",
                configurations,
                unchanged,
                refused,
                asked: &BTreeMap::new(),
                machine: "orbit",
            },
            &PluginsRoot::default(),
            Some(state),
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
            daemon,
            &test_autoscale(&reporter, &control, daemon),
            None,
        )
    }

    #[test]
    fn a_reload_reads_only_the_configurations_sent_and_keeps_the_others() {
        let state = tempfile::tempdir().expect("a state dir");
        let home = tempfile::TempDir::new().expect("a home");
        let daemon = Arc::new(DaemonLog::start(
            home.path(),
            LogFormat::Console,
            Arc::new(SystemLogClock::new()),
        ));
        let queues = QueueRegistry::new();
        let mut cor = ConfigOfRecord::default();
        // The configuration's builder every `every`, on its lane `heavy` of one.
        let laned = |every: &str| {
            let src = configuration_src(false)
                .replace("  every 1h\n", &format!("  every {every}\n  queue heavy\n"));
            format!("{src}\n// 重い — the configuration's lane\nheavy :: queue {{ capacity 1 }}\n")
        };
        cloud_reload_over(
            &mut cor,
            &[("develop", &laned("1h")), ("ops", &laned("1h"))],
            &[],
            &queues,
            state.path(),
            &daemon,
        )
        .expect("both apply");
        let develop_before = cor.configurations["develop"].clone();
        let ops_before = cor.configurations["ops"].clone();
        // An operator widened both lanes from `afk top`.
        for lane in ["develop/heavy", "ops/heavy"] {
            queues.slot(lane).set_capacity(4);
        }
        let before = daemon_log_lines(home.path()).len();

        // `develop` saved: it alone is read. `ops`'s files are not sent, and it runs on.
        let applied = cloud_reload_over(
            &mut cor,
            &[("develop", &laned("2h"))],
            &["ops"],
            &queues,
            state.path(),
            &daemon,
        )
        .expect("the save applies");
        assert_eq!(applied.services, ["develop/builder", "ops/builder"]);
        assert!(applied.faults.is_empty(), "{:?}", applied.faults);
        assert_eq!(cor.configurations["ops"], ops_before);
        assert_ne!(
            cor.configurations["develop"], develop_before,
            "the save did not apply"
        );
        let lines = daemon_log_lines(home.path());
        let said = &lines[before..];
        let says = |text: &str| said.iter().any(|line| line.contains(text));
        assert!(says("configuration develop: config from"), "{said:?}");
        assert!(
            !says("configuration ops: config from"),
            "ops was read: {said:?}"
        );
        assert!(says("Service `develop/builder` config changed"), "{said:?}");
        assert!(!says("ops/builder"), "ops's builder was touched: {said:?}");

        // `develop`'s lane goes back to what its file declares; `ops`'s keeps the operator's
        // width, and is still a lane the daemon declares, for `afk queue` and the census.
        assert_eq!(queues.slot("develop/heavy").capacity(), 1);
        assert_eq!(queues.slot("ops/heavy").capacity(), 4);
        assert!(
            says("queue `develop/heavy` capacity back to the declared 1 (was 4)"),
            "{said:?}"
        );
        assert!(!says("queue `ops/heavy`"), "{said:?}");
        let declared: Vec<String> = queues.declared().into_iter().map(|q| q.name).collect();
        assert_eq!(declared, ["develop/heavy", "ops/heavy"]);
        let readings: Vec<(String, usize)> = queues
            .readings()
            .into_iter()
            .map(|reading| (reading.name, reading.capacity))
            .collect();
        assert_eq!(
            readings,
            [("develop/heavy".to_owned(), 1), ("ops/heavy".to_owned(), 4)]
        );
    }

    #[test]
    fn a_configuration_that_does_not_run_keeps_its_last_good_config_or_runs_nothing() {
        let state = tempfile::tempdir().expect("a state dir");
        let mut cor = ConfigOfRecord::default();
        let good = configuration_src(false);
        let broken = good.replace("every 1h", "every soon");

        // A first config that does not load runs nothing, and the reload says why it alone.
        let applied = cloud_reload(&mut cor, &[("develop", &broken)], state.path())
            .expect("the reload applies");
        assert_eq!(applied.services, Vec::<String>::new());
        let fault = &applied.faults["develop"];
        assert!(!fault.kept);
        assert!(fault.why.contains("daemon.afk"), "{}", fault.why);

        // One that loads runs under its name.
        let applied =
            cloud_reload(&mut cor, &[("develop", &good)], state.path()).expect("it applies");
        assert_eq!(applied.services, ["develop/builder"]);
        assert!(applied.faults.is_empty(), "{:?}", applied.faults);
        assert_eq!(cor.configurations.keys().collect::<Vec<_>>(), ["develop"]);

        // A save that does not load keeps it running.
        let applied =
            cloud_reload(&mut cor, &[("develop", &broken)], state.path()).expect("it applies");
        assert_eq!(applied.services, ["develop/builder"]);
        assert!(applied.faults["develop"].kept);
        let names: Vec<&str> = cor
            .config
            .services
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(names, ["develop/builder"]);
    }

    #[test]
    fn a_kept_last_good_config_is_placed_by_each_frame_from_its_whole_config() {
        let state = tempfile::tempdir().expect("a state dir");
        let daemon = Arc::new(DaemonLog::disabled());
        // Among `nova` and `orbit`, `orbit` wins `deploy` and `docs`, and `nova` wins `lint`.
        let src = "import \"afkd\"; import \"svc:interval\"\n\n\
                   deploy :: service(interval) {\n  every 1h\n  \
                   on_run proc(run: afkd.Run) {\n    $ echo \"配備\"\n  }\n}\n\n\
                   docs :: service(interval) {\n  every 1h\n  \
                   on_run proc(run: afkd.Run) {\n    $ echo \"文書\"\n  }\n}\n\n\
                   lint :: service(interval) {\n  every 1h\n  instances n(1)\n  \
                   on_run proc(run: afkd.Run) {\n    $ echo \"検査\"\n  }\n}\n\n\
                   pacer :: service(interval) {\n  every 1h\n  instances on({ \"*\": n(1) })\n  \
                   on_run proc(run: afkd.Run) {\n    $ echo \"ペース\"\n  }\n}\n";
        let sent = |machines: &[&str]| {
            let configuration = Configuration {
                files: BTreeMap::from([("daemon.afk".to_owned(), src.to_owned())]),
                machine: "orbit".to_owned(),
                machines: machines.iter().map(|&id| id.to_owned()).collect(),
                elsewhere: BTreeSet::new(),
            };
            BTreeMap::from([("develop".to_owned(), configuration)])
        };
        let refused = BTreeMap::from([(
            "develop".to_owned(),
            vec!["plugin `@acme/kanban` is not installed".to_owned()],
        )]);
        let mut cor = ConfigOfRecord::default();
        let reload = |cor: &mut ConfigOfRecord, machines: &[&str], refused: &_| {
            cloud_reload_of(
                cor,
                &sent(machines),
                &BTreeSet::new(),
                refused,
                &QueueRegistry::new(),
                state.path(),
                &daemon,
            )
            .expect("the reload applies")
        };
        let held = |cor: &ConfigOfRecord| -> Vec<String> {
            let mut names: Vec<String> = cor.configurations["develop"]
                .services
                .iter()
                .map(|s| s.name.clone())
                .collect();
            names.sort();
            names
        };

        // It loads on orbit alone, which runs every service.
        reload(&mut cor, &["orbit"], &BTreeMap::new());
        assert_eq!(
            held(&cor),
            [
                "develop/deploy",
                "develop/docs",
                "develop/lint",
                "develop/pacer"
            ]
        );
        // Refused among [orbit, nova], it holds `pacer` and the services orbit wins.
        let applied = reload(&mut cor, &["nova", "orbit"], &refused);
        assert!(applied.faults["develop"].kept);
        assert_eq!(
            held(&cor),
            ["develop/deploy", "develop/docs", "develop/pacer"]
        );
        // Refused again on orbit alone, it holds all of them again.
        reload(&mut cor, &["orbit"], &refused);
        assert_eq!(
            held(&cor),
            [
                "develop/deploy",
                "develop/docs",
                "develop/lint",
                "develop/pacer"
            ]
        );
    }

    #[test]
    fn a_configurations_sandbox_the_chokepoint_cannot_confine_is_its_own_fault() {
        // The chokepoint here was built with no confiner, so a sandbox is never confinable:
        // with `bwrap` on the host it needs a restart, without it there is no backend.
        let expected = |why: &str| {
            if crate::bwrap_available() {
                why == crate::RELOAD_NEEDS_CONFINER
            } else {
                why.contains("jail backend is not installed")
            }
        };
        let state = tempfile::tempdir().expect("a state dir");
        let mut cor = ConfigOfRecord::default();
        let confined = configuration_src(true);

        let applied = cloud_reload(&mut cor, &[("develop", &confined)], state.path())
            .expect("a configuration's sandbox refuses no reload");
        let fault = &applied.faults["develop"];
        assert!(expected(&fault.why), "{}", fault.why);
        assert!(!fault.kept);
        assert_eq!(applied.services, Vec::<String>::new());

        // Once it runs unconfined, a save that adds the sandbox keeps the one before.
        let plain = configuration_src(false);
        cloud_reload(&mut cor, &[("develop", &plain)], state.path()).expect("it applies");
        let applied =
            cloud_reload(&mut cor, &[("develop", &confined)], state.path()).expect("it applies");
        let fault = &applied.faults["develop"];
        assert!(expected(&fault.why), "{}", fault.why);
        assert!(fault.kept);
        assert_eq!(applied.services, ["develop/builder"]);
    }

    #[test]
    fn one_configurations_failed_save_keeps_its_last_good_config_beside_anothers_edit() {
        let state = tempfile::tempdir().expect("a state dir");
        let mut cor = ConfigOfRecord::default();
        let good = configuration_src(false);
        let edited = good.replace("every 1h", "every 2h");
        let broken = good.replace("every 1h", "every soon");

        cloud_reload(
            &mut cor,
            &[("develop", &good), ("ops", &good)],
            state.path(),
        )
        .expect("both apply");
        let ops_before = cor.configurations["ops"].clone();

        // `develop`'s edit applies, `ops`'s save does not load and its last good config runs on.
        let applied = cloud_reload(
            &mut cor,
            &[("develop", &edited), ("ops", &broken)],
            state.path(),
        )
        .expect("the reload applies");
        assert_eq!(applied.services, ["develop/builder", "ops/builder"]);
        assert_eq!(applied.faults.keys().collect::<Vec<_>>(), ["ops"]);
        let fault = &applied.faults["ops"];
        assert!(fault.kept);
        assert!(fault.why.contains("daemon.afk"), "{}", fault.why);
        assert_eq!(cor.configurations["ops"], ops_before);
        // The two ran one config; now `develop`'s runs its edit and `ops`'s the one before.
        let settings = |name: &str| {
            let service = cor.config.services.iter().find(|s| s.name == name);
            service.map(|s| s.trigger.settings.clone())
        };
        assert_eq!(
            settings("ops/builder").as_ref(),
            Some(&ops_before.services[0].trigger.settings)
        );
        assert_ne!(settings("develop/builder"), settings("ops/builder"));
    }

    #[test]
    fn a_sandbox_in_one_configuration_faults_it_alone_and_the_other_runs() {
        // As above: the chokepoint here has no confiner, so the host decides the line.
        let expected = |why: &str| {
            if crate::bwrap_available() {
                why == crate::RELOAD_NEEDS_CONFINER
            } else {
                why.contains("jail backend is not installed")
            }
        };
        let state = tempfile::tempdir().expect("a state dir");
        let mut cor = ConfigOfRecord::default();
        let plain = configuration_src(false);
        let confined = configuration_src(true);

        let applied = cloud_reload(
            &mut cor,
            &[("develop", &plain), ("ops", &confined)],
            state.path(),
        )
        .expect("one configuration's sandbox refuses no reload");
        assert_eq!(applied.services, ["develop/builder"]);
        assert_eq!(applied.faults.keys().collect::<Vec<_>>(), ["ops"]);
        let fault = &applied.faults["ops"];
        assert!(expected(&fault.why), "{}", fault.why);
        assert!(!fault.kept);

        // A later frame edits `develop` and still confines `ops`: the edit applies, `ops` is
        // still its own fault.
        let before = cor.configurations["develop"].clone();
        let edited = plain.replace("every 1h", "every 2h");
        let applied = cloud_reload(
            &mut cor,
            &[("develop", &edited), ("ops", &confined)],
            state.path(),
        )
        .expect("it applies");
        assert_eq!(applied.services, ["develop/builder"]);
        assert!(!applied.faults["ops"].kept);
        assert_ne!(
            cor.configurations["develop"], before,
            "the edit did not apply"
        );
        assert_eq!(cor.configurations.keys().collect::<Vec<_>>(), ["develop"]);
    }

    /// [`lane_src`] with the service's body confined, so `select_confiner` picks a confiner
    /// the chokepoint `reload_over` hands in was never started with — the reload the build
    /// **refuses**, keeping last-good.
    fn confined_lane_src(declaration: &str) -> String {
        format!(
            "import \"afkd\"; import \"svc:interval\"\n\n\
             work_jail :: jail {{ network []; read_write [ \"/repo\" ] }}\n\n\
             {declaration}\n\n\
             builder :: service(interval) {{\n\
             \x20 every    1m\n\
             \x20 queue    heavy(priority=High)\n\
             \x20 jail     work_jail\n\
             \x20 on_run proc(run: afkd.Run) {{\n\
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
            config: load_discovered(&main_file(&lane_src("heavy :: queue"))),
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

        // The edit fails to load: last-good is kept, so is the lane — even though the file it
        // could not parse asks for a different capacity.
        reload_over(
            &queues,
            &mut cor,
            &format!(
                "import \"svc:interval\"\n{}\nbroken :: service(interval) {{",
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
        attached_with_snapshot(sock).0
    }

    /// [`attached_client`] with the seed it read, the services a client attaching now
    /// snapshots.
    fn attached_with_snapshot(
        sock: &Path,
    ) -> (
        io::BufReader<std::os::unix::net::UnixStream>,
        Vec<ServiceState>,
    ) {
        use std::io::Write;
        let stream = std::os::unix::net::UnixStream::connect(sock).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("timeout");
        let mut hello = afkd_wire::proto::to_line(&afkd_wire::proto::Handshake::Hello {
            proto: afkd_wire::proto::PROTO_VERSION,
            password: None,
            oneshot: false,
        });
        hello.push('\n');
        (&stream).write_all(hello.as_bytes()).expect("hello");
        let mut client = io::BufReader::new(stream);
        let _welcome = next_line(&mut client);
        let snapshot = next_line(&mut client);
        match afkd_wire::proto::from_line(&snapshot) {
            Ok(afkd_wire::proto::Frame::Meta(afkd_wire::proto::Meta::Snapshot {
                services,
                ..
            })) => (client, services),
            other => panic!("expected the attach snapshot, got {other:?}"),
        }
    }

    /// The next frame line `client` reads, without its newline.
    fn next_line(client: &mut io::BufReader<std::os::unix::net::UnixStream>) -> String {
        use std::io::BufRead;
        let mut line = String::new();
        client
            .read_line(&mut line)
            .expect("a line before the timeout");
        line.trim_end().to_owned()
    }

    /// The wire line of the lane frame naming `queue` at `capacity`.
    fn lane_frame(queue: &str, capacity: u32) -> String {
        afkd_wire::proto::to_line(&afkd_wire::proto::Frame::Meta(
            afkd_wire::proto::Meta::QueueCapacity {
                queue: queue.into(),
                capacity,
            },
        ))
    }

    #[test]
    fn a_no_op_reload_tells_the_operator_and_the_clients_which_lane_it_reset() {
        // The other half: the reset is never *silent*. The reload's own verdict counters
        // stay honest — they count **services**, and a lane is not a service — so the lane
        // rides the verdict as its own trailing clause, beside a `log_detail` line (stderr +
        // the daemon log, where `BIND_RESTART_NOTICE` already puts "the reload did a thing
        // the verdicts do not count") and one `Meta::QueueCapacity` per moved lane to
        // every attached client. The clause is what an operator actually reads: the verdict
        // lands in the same millisecond as the lane frame, and a footer holds one line.
        //
        // Driven through a real `SocketHost` with a real client attached, over the retained
        // registry, on the **no-op fast path**, where both of the fast path's predicates
        // compare two config documents that are byte-identical, so the re-assert only lands
        // because it sits above the `if`.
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
            Arc::new(NoDialer),
        ));
        let (control, control_rx) = control_channel();
        let _answered = answering(control_rx, |_| {});
        let observer = Arc::new(RecordingReporter::new()) as Arc<dyn Reporter>;
        let sock = dir.path().join("sock");
        let host = SocketHost::start(
            &sock,
            &control,
            &crate::host::Triggers::inert(),
            &[],
            None,
            RunCorpus::default(),
            None,
        )
        .expect("the host binds");
        let queues = QueueRegistry::new();
        queues.apply_capacity(&load_src(&src).queues);
        assert_eq!(queues.slot("heavy").capacity(), 2, "the declared capacity");
        let mut client = attached_client(&sock);

        let mut cor = ConfigOfRecord {
            config: load_discovered(&main_file(&src)),
            ..ConfigOfRecord::default()
        };
        let reload = |queues: &Arc<QueueRegistry>, cor: &mut ConfigOfRecord| {
            let _ = headless_reload(
                ConfigSource::Files(&path),
                &PluginsRoot::default(),
                None,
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

        // The operator widened the lane from `afk top`; the file is untouched.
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
            verdict.contains(&reload_summary(0, 0, 0, 0, 0, &[], 0, false)),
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
        // - the change is on the control transcript, naming the **service** whose body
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
            &control,
            &crate::host::Triggers::inert(),
            &[],
            None,
            RunCorpus::default(),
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

    #[test]
    fn an_added_service_the_reload_arms_reads_armed_after_the_reload() {
        // The order the add's `Start` keeps: the verdict the reload broadcasts upserts the
        // added service `starting`, and only then does its `Start` go, whose own events settle
        // it. Sent before the verdict, beside a changed running service whose restart the
        // reload waits on, the arm would land first and the `starting` upsert overwrite it, for
        // every later attach to read. Over a real `SocketHost` and the chain a daemon builds,
        // `BroadcastReporter { HeadlessReporter }`, with the control channel answered as the
        // supervisor would: the restart under way, and an arm for each `Start`.
        let new: Tree = vec![
            (
                "daemon.afk",
                "\n\nimport \"infra\"\nimport \"lun\"\n".to_owned(),
            ),
            drift_fixture(false, NEW_INIT).remove(1),
            added_fixture(true).remove(1),
        ];
        let (dir, path) = write_tree(&new);
        let daemon = Arc::new(DaemonLog::disabled());
        let reporter = Arc::new(HeadlessReporter::new(
            Arc::new(InterruptInbox::new()),
            Arc::new(SignalListener::install().expect("install")),
            Arc::clone(&daemon),
            Arc::new(NoDialer),
        ));
        let (control, control_rx) = control_channel();
        let old = load_discovered(&drift_fixture(false, OLD_INIT));
        let registry = sandbox_registry(&old.sandboxes);
        let seed: Vec<ServiceState> = old
            .services
            .iter()
            .map(|svc| service_state(&old, svc, &registry, &ProviderRegistry::builtin()))
            .collect();
        let sock = dir.path().join("sock");
        let host = SocketHost::start(
            &sock,
            &control,
            &crate::host::Triggers::inert(),
            &seed,
            None,
            RunCorpus::default(),
            None,
        )
        .expect("the host binds");
        let observer = host.reporter(
            Arc::clone(&reporter) as Arc<dyn Reporter>,
            Arc::new(crate::reconcile::OrphanStash::default()),
        );
        for name in ["infra.keeper", "infra.mongo"] {
            observer.service_paused(name, false);
            observer.service_armed(name);
        }
        let arming = Arc::clone(&observer);
        let answered = answering(control_rx, move |command| {
            if let ServiceControl::Start { name, .. } = command {
                arming.service_paused(name, false);
                arming.service_armed(name);
            }
        });
        let mut cor = ConfigOfRecord {
            config: old,
            ..ConfigOfRecord::default()
        };
        let applied = headless_reload(
            ConfigSource::Files(&path),
            &PluginsRoot::default(),
            None,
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
        )
        .expect("the reload applies");
        assert_eq!(applied.added, ["lun.refine"]);
        assert_eq!(applied.stale, ["infra.mongo"]);
        let commands: Vec<ServiceControl> = through_barrier(&control, &answered).collect();
        let last = commands.last();
        assert!(
            matches!(last, Some(ServiceControl::Start { name, .. }) if name == "lun.refine"),
            "the add's `Start` goes last: {commands:?}"
        );

        let (_client, services) = attached_with_snapshot(&sock);
        let state_of = |name: &str| {
            services.iter().find(|s| s.name == name).map_or_else(
                || panic!("`{name}` is on the snapshot: {services:?}"),
                |s| s.state.clone(),
            )
        };
        assert_eq!(
            state_of("lun.refine"),
            "armed",
            "a late attach reads the added service as armed, not stuck `starting`"
        );
        assert_eq!(state_of("infra.mongo"), "armed");
        drop(host);
    }

    #[test]
    fn a_removed_service_is_dropped_and_logged_whichever_lands_first_its_stop_or_the_reload() {
        // A service the new config removes is dropped once, and says so in the daemon log,
        // whether its stop edge lands before the reload reads the running set, after the
        // reload orphaned it, or between the reload's running read and its stash install. The
        // last order is forced: the supervisor's answer to the `Adopt` the reload waits on
        // runs the whole stop edge, so the reload sits after its running read and before its
        // stash install. Over a real `SocketHost`, `StatusHandle` and `DaemonLog`, and the
        // chain a daemon builds, `BroadcastReporter { HeadlessReporter }`.
        #[derive(Clone, Copy, PartialEq)]
        enum Order {
            StopFirst,
            RemovalFirst,
            StopInsideTheReload,
        }
        const GONE: &str = "infra.gone";
        let gone_file = "import \"afkd\"; import \"svc:interval\"\n\n\
                         gone :: service(interval) {\n\
                         \x20 every 1h\n\
                         \x20 on_run proc(run: afkd.Run) {\n\
                         \x20   $ true\n\
                         \x20 }\n\
                         }\n";

        for (order, reason) in [
            (Order::StopFirst, "removed from config"),
            (Order::RemovalFirst, "orphan stopped"),
            (Order::StopInsideTheReload, "removed from config"),
        ] {
            let mut old_tree = drift_fixture(false, OLD_INIT);
            old_tree.push(("infra/gone.afk", gone_file.to_owned()));
            let (dir, path) = write_tree(&drift_fixture(false, NEW_INIT));
            let home = dir.path();
            let daemon = Arc::new(DaemonLog::start(
                home,
                LogFormat::Console,
                Arc::new(SystemLogClock::new()),
            ));
            let reporter = Arc::new(HeadlessReporter::new(
                Arc::new(InterruptInbox::new()),
                Arc::new(SignalListener::install().expect("install")),
                Arc::clone(&daemon),
                Arc::new(NoDialer),
            ));
            let old = load_discovered(&old_tree);
            let names: Vec<String> = old.services.iter().map(|s| s.name.clone()).collect();
            assert!(
                names.iter().any(|n| n == GONE),
                "the old config has it: {names:?}"
            );
            let status = Arc::new(StatusHandle::new(
                home.join(afkd_wire::paths::STATUS_FILENAME),
                &home.join("afkd.conf"),
                &names,
            ));
            reporter.set_status(Arc::clone(&status));
            let registry = sandbox_registry(&old.sandboxes);
            let seed: Vec<ServiceState> = old
                .services
                .iter()
                .map(|svc| service_state(&old, svc, &registry, &ProviderRegistry::builtin()))
                .collect();
            let (control, control_rx) = control_channel();
            let host = SocketHost::start(
                &home.join("sock"),
                &control,
                &crate::host::Triggers::inert(),
                &seed,
                None,
                RunCorpus::default(),
                Some(Arc::clone(&daemon)),
            )
            .expect("the host binds");
            host.set_status(Arc::clone(&status));
            let orphans = Arc::new(crate::reconcile::OrphanStash::default());
            let observer = host.reporter(
                Arc::clone(&reporter) as Arc<dyn Reporter>,
                Arc::clone(&orphans),
            );
            for name in &names {
                observer.service_paused(name, false);
                observer.service_armed(name);
            }
            let stopping = Arc::clone(&observer);
            let answered = answering(control_rx, move |command| {
                if let ServiceControl::Adopt { name, .. } = command {
                    if order == Order::StopInsideTheReload && name == "infra.mongo" {
                        stopping.service_paused(GONE, true);
                    }
                }
            });
            let mut cor = ConfigOfRecord {
                config: old,
                orphan_defs: Arc::clone(&orphans),
                ..ConfigOfRecord::default()
            };
            if order == Order::StopFirst {
                observer.service_paused(GONE, true);
            }
            let applied = headless_reload(
                ConfigSource::Files(&path),
                &PluginsRoot::default(),
                None,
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
            )
            .expect("the reload applies");
            assert_eq!(applied.stale, ["infra.mongo"], "{reason}");
            let commands: Vec<ServiceControl> = through_barrier(&control, &answered).collect();
            if order == Order::RemovalFirst {
                assert!(
                    commands
                        .iter()
                        .any(|c| matches!(c, ServiceControl::Orphan(name) if name == GONE)),
                    "the running service is orphaned: {commands:?}"
                );
                observer.service_paused(GONE, true);
            } else {
                assert!(
                    !commands
                        .iter()
                        .any(|c| matches!(c, ServiceControl::Orphan(name) if name == GONE)),
                    "a stopped service is dropped, not orphaned: {commands:?}"
                );
                assert!(
                    !applied.orphaned.iter().any(|name| name == GONE),
                    "{:?}",
                    applied.orphaned
                );
            }

            assert!(
                !host.registry_order().iter().any(|name| name == GONE),
                "the card is gone, {reason}: {:?}",
                host.registry_order()
            );
            assert!(
                !status.compact_json().contains(GONE),
                "the status model has no entry for it, {reason}"
            );
            assert!(
                orphans.snapshot().is_empty(),
                "the stash holds nothing, {reason}: {:?}",
                orphans.snapshot().keys().collect::<Vec<_>>()
            );
            let drops: Vec<String> = daemon_log_lines(home)
                .into_iter()
                .filter(|line| line.contains("service infra.gone: dropped ("))
                .collect();
            assert_eq!(drops.len(), 1, "exactly one drop line: {drops:?}");
            assert!(
                drops[0].ends_with(&format!("service infra.gone: dropped ({reason})")),
                "the drop says {reason}: {drops:?}"
            );
            drop(host);
        }
    }

    #[test]
    fn a_capacity_the_server_sets_moves_the_lane_and_reaches_every_dashboard() {
        // A joined machine's server sets a lane through the socket's own `set_lane_capacity`,
        // and every attached dashboard reads the very frame the socket's `QueueCapacity`
        // command sends, with the change on the transcript in an operator's `+` words.
        let home = tempfile::TempDir::new().unwrap();
        let daemon = Arc::new(DaemonLog::start(
            home.path(),
            LogFormat::Console,
            Arc::new(SystemLogClock::new()),
        ));
        let heavy = load_src(&lane_src("heavy :: queue { capacity 2 }"));
        let declared: Vec<afkd_lang::Queue> = ["develop", "ops"]
            .into_iter()
            .flat_map(|name| heavy.clone().under(name, Path::new("/work")).queues)
            .collect();
        let queues = QueueRegistry::new();
        queues.apply_capacity(&declared);
        let (control, _control_rx) = control_channel();
        let sock = home.path().join("sock");
        let host = SocketHost::start(
            &sock,
            &control,
            &crate::host::Triggers::inert(),
            &[],
            None,
            RunCorpus::default(),
            Some(Arc::clone(&daemon)),
        )
        .expect("the host binds");
        host.set_lanes(Arc::clone(&queues));
        let mut client = attached_client(&sock);

        assert_eq!(
            apply_lane_capacity(&queues, Some(&host), &daemon, "develop/heavy", 3),
            Some(3)
        );
        assert_eq!(
            queues.slot("develop/heavy").capacity(),
            3,
            "the live lane moved"
        );
        assert_eq!(
            queues.slot("ops/heavy").capacity(),
            2,
            "another configuration's lane of the same name stays"
        );
        assert_eq!(
            next_line(&mut client),
            lane_frame("develop/heavy", 3),
            "a server-set capacity reaches an attached dashboard exactly as an operator's does"
        );
        let audited = format!(
            "control from the server: {}",
            crate::host::queue_capacity_label("develop/heavy", 3)
        );
        let lines = daemon_log_lines(home.path());
        assert!(
            lines.iter().any(|l| l.contains(&audited)),
            "the transcript names the lane and the capacity: {lines:?}"
        );

        // An unknown lane is set nowhere and sends nothing: the next frame the client reads is
        // the next set's, and a capacity past the bound settles at it, as the socket clamps.
        assert_eq!(
            apply_lane_capacity(&queues, Some(&host), &daemon, "develop/light", 4),
            None
        );
        assert!(
            queues.existing("develop/light").is_none(),
            "no lane was minted"
        );
        assert_eq!(
            apply_lane_capacity(&queues, Some(&host), &daemon, "develop/heavy", 40),
            Some(32)
        );
        assert_eq!(next_line(&mut client), lane_frame("develop/heavy", 32));

        // A daemon whose socket did not bind still moves the lane.
        assert_eq!(
            apply_lane_capacity(&queues, None, &daemon, "ops/heavy", 1),
            Some(1)
        );
        assert_eq!(queues.slot("ops/heavy").capacity(), 1);
        drop(host);
    }

    /// A reload over a **live pool**, through the real `headless_reload`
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
            Arc::new(NoDialer),
        ));
        let (control, control_rx) = control_channel();
        // Answered, so the restart of the changed base the reload waits on is taken up.
        let _answered = answering(control_rx, |_| {});
        let old = load_discovered(&main_file(old_src));
        // The daemon's own boot seed, in config order — what the registry starts as.
        let registry = sandbox_registry(&old.sandboxes);
        let seed: Vec<ServiceState> = old
            .services
            .iter()
            .map(|svc| service_state(&old, svc, &registry, &ProviderRegistry::builtin()))
            .collect();
        let host = SocketHost::start(
            &dir.path().join("sock"),
            &control,
            &crate::host::Triggers::inert(),
            &seed,
            None,
            RunCorpus::default(),
            None,
        )
        .expect("the host binds");

        // The card the pool's mint already pushed: a full seed under the copy's name, at
        // its spliced position — the registry state a reload finds a grown pool in.
        let copy = ServiceState {
            name: "bosse.1".to_owned(),
            ..seed
                .iter()
                .find(|s| s.name == "bosse.0")
                .expect("the fixture defines the base")
                .clone()
        };
        host.broadcast_spawned(
            copy,
            &[
                "bosse.0".to_owned(),
                "bosse.1".to_owned(),
                "zulu".to_owned(),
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
            false,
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
        let _ = headless_reload(
            ConfigSource::Files(&path),
            &PluginsRoot::default(),
            None,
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

    /// The config a live pool reloads from and onto: an `n(10)` pool's base with an
    /// alphabetically-later sibling, so "spliced after its base" and "appended at the end"
    /// are different answers.
    fn pooled_pair(every: &str) -> String {
        format!(
            r#"import "afkd"; import "svc:interval"

            bosse :: service(interval) {{
              every     {every}
              instances n(10)
              on_run proc(run: afkd.Run) {{
                $ true
              }}
            }}

            zulu :: service(interval) {{
              every 9m
              on_run proc(run: afkd.Run) {{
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
            Arc::new(NoDialer),
        ));
        let (control, control_rx) = control_channel();
        let _answered = answering(control_rx, |_| {});
        let old = load_discovered(old);
        // The daemon's own boot seed, in config order — what the registry starts as.
        let registry = sandbox_registry(&old.sandboxes);
        let seed: Vec<ServiceState> = old
            .services
            .iter()
            .map(|svc| service_state(&old, svc, &registry, &ProviderRegistry::builtin()))
            .collect();
        let host = SocketHost::start(
            &dir.path().join("sock"),
            &control,
            &crate::host::Triggers::inert(),
            &seed,
            None,
            RunCorpus::default(),
            None,
        )
        .expect("the host binds");
        let mut cor = ConfigOfRecord {
            config: old,
            ..ConfigOfRecord::default()
        };
        let observer = Arc::new(RecordingReporter::new()) as Arc<dyn Reporter>;
        let _ = headless_reload(
            ConfigSource::Files(&path),
            &PluginsRoot::default(),
            None,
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
        // The parity half: a client attached **across** the reload and one attaching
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
        //    has to land there and not merely on the broadcast frame, which a fast path
        //    returning before any broadcast at all would deny it.
        let old_src = cosmetic_fixture(None);
        let new_src = cosmetic_fixture(Some(ADVERSARIAL_DESCRIPTION));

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

        // The controls: neither sibling's sentence was edited, so each reads what it wrote
        // on the road that carries it — the untouched siblings never drift at all, so only
        // the registry (which holds every service) can speak for them.
        for (name, wrote) in [("lun.sweep", SWEEP_DESCRIPTION), ("keeper", "")] {
            assert_eq!(
                card(&registry, name).description,
                wrote,
                "`{name}` keeps the sentence it wrote, or draws no band for none",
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
        // nothing, because the engine's recipe has no description and no rendered cadence in
        // it.
        // The running service keeps running on the recipe it was armed with.
        let running = ["lun.refine"];
        for (what, old, new) in [
            (
                "an added description",
                cosmetic_fixture(None),
                cosmetic_fixture(Some(ADVERSARIAL_DESCRIPTION)),
            ),
            (
                "a re-worded description",
                cosmetic_fixture(Some("ships nightly")),
                cosmetic_fixture(Some(ADVERSARIAL_DESCRIPTION)),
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
                "{what} must restage nothing: a re-wording is not a recipe change; \
                 commands={commands:?}",
            );
            assert!(
                !log.iter().any(|l| l.contains("config changed;")),
                "{what} must restart nothing; log={log:?}",
            );
        }
        // The control: a genuine no-op still short-circuits, and says so — a phantom
        // wire drift for a config compared against a comment-only rewrite of itself would
        // break it.
        let src = cosmetic_fixture(None);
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
                format!(
                    "import \"ai:claude\"\n{main}\nspare :: agent(claude) {{ model \"opus\" }}\n"
                )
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
        std::fs::read_to_string(home.join(afkd_wire::paths::DAEMON_LOG_FILENAME))
            .expect("the daemon log exists")
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn a_socketless_daemon_tallies_every_completed_run() {
        // The base reporter alone, with no `SocketHost`: a daemon whose control socket did not
        // bind still records each completed run, a parked and a stopped one as no failure.
        let home = tempfile::TempDir::new().unwrap();
        let daemon = Arc::new(DaemonLog::start(
            home.path(),
            LogFormat::Console,
            Arc::new(SystemLogClock::new()),
        ));
        let reporter = HeadlessReporter::new(
            Arc::new(InterruptInbox::new()),
            Arc::new(SignalListener::install().expect("install")),
            daemon,
            Arc::new(NoDialer),
        );
        let path = home.path().join(afkd_wire::paths::RUN_TALLY_FILENAME);
        reporter.set_tally(Arc::new(FileRunTally::load(path.clone())));

        let before = afkd_wire::status::now_ms();
        reporter.run_ok("lunchbox.flaky", Duration::from_millis(100));
        reporter.run_failed("lunchbox.flaky", "exit 1", Duration::from_millis(200));
        reporter.run_parked("lunchbox.flaky", Duration::from_millis(300));
        reporter.run_stopped("lunchbox.flaky", Duration::from_millis(400));

        let tally = FileRunTally::load(path).snapshot()["lunchbox.flaky"];
        assert_eq!(
            tally.history,
            afkd_wire::backfill::RunHistory {
                runs_total: 4,
                run_failures_total: 1,
                run_time_total_ms: 1_000,
                ok_run_time_total_ms: 800,
            }
        );
        assert!(tally.last_activity_ms >= before, "{tally:?}");
    }

    #[test]
    fn service_abandoned_logs_a_distinct_verb_and_the_reclaim_clears_it() {
        // The missing override, through the **real** reporter over a real `DaemonLog` and a
        // real `StatusHandle` — no double. Without it, a force-abandon would take the trait's
        // no-op default, so daemon.log would say nothing at all and `afk status` would keep
        // showing the service on its last live value (`idle`) while it sat poisoned. The verb is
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
            Arc::new(NoDialer),
        );
        let status_path = home.path().join(afkd_wire::paths::STATUS_FILENAME);
        reporter.set_status(Arc::new(StatusHandle::new(
            status_path.clone(),
            &home.path().join("afkd.conf"),
            &["lunchbox.printouts".to_owned()],
        )));
        let state_of = || {
            let json: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&status_path).expect("status"))
                    .expect("valid json");
            json["services"][0]["state"].as_str().unwrap().to_owned()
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
            "`afk status` moves off its last live value onto the coarse `crashed` state the \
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
        assert_eq!(state_of(), "stopped", "…and `afk status` follows it");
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
            Reporter::draining,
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
    fn a_reload_discovers_plugins_from_the_root_it_is_handed() {
        // The reload's discovery reads the root the daemon resolved at boot, never the
        // anchors the shell exported: a broken manifest under the handed root refuses the
        // reload, naming that manifest, and the drift that would otherwise restage
        // `infra.mongo` sends no control.
        let (plugins_dir, manifest) = broken_plugins_root();
        let (commands, log) = reload_run_with(
            &PluginsRoot::at(plugins_dir.path()),
            &drift_fixture(false, OLD_INIT),
            &drift_fixture(false, NEW_INIT),
            &["infra.keeper"],
            |_| {},
        );
        assert_eq!(
            commands,
            Vec::<String>::new(),
            "a refused discovery reconciles nothing"
        );
        let shown = manifest.display().to_string();
        assert!(
            log.iter().any(|line| line.contains("Reload failed · ")
                && line.contains(&shown)
                && line.contains("with type `string`; a type is")
                && line.contains("previous config still active")),
            "the daemon log names the handed root's broken manifest: {log:?}",
        );
    }

    #[test]
    fn a_reload_sends_the_supervisor_exactly_these_commands() {
        // The whole bug each row guards is a *missing* (or extra) wire message, so the
        // assertion is over the drained control channel, not over `Reconcile`'s verdicts.
        type Names = &'static [&'static str];
        let renamed: Tree = drift_fixture(true, OLD_INIT)
            .into_iter()
            .map(|(rel, text)| (rel, text.replace("mongo ::", "discuss ::")))
            .collect();
        let rows: [(&str, Tree, Tree, Names, Names); 7] = [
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
            // A stopped service a reload changes stays stopped, `autostart` or not: it only
            // drifted while parked…
            (
                "a changed non-running autostart service",
                drift_fixture(true, OLD_INIT),
                drift_fixture(true, NEW_INIT),
                &["infra.keeper"],
                &["Restage:infra.mongo"],
            ),
            // …while an `added` one starts as its `autostart` says, as at boot: parked by an
            // `Insert`, then started, every `Start` after every other command, so after the
            // verdict that seeds it `starting`.
            (
                "an added autostart service",
                main_file("\n"),
                drift_fixture(true, OLD_INIT),
                &[],
                &[
                    "Insert:infra.keeper",
                    "Insert:infra.mongo",
                    "Start:infra.keeper",
                    "Start:infra.mongo",
                ],
            ),
            // A rename is a remove plus an add: an `Insert` and a `Start` for the new name and
            // one `Orphan` mark for the old, whose run is its own, so no restart re-arms it.
            // The orphan keeps running beside the started new name until the operator stops
            // it, a double instance the cold-reload decision accepts for boot parity.
            (
                "a rename of a running service",
                drift_fixture(true, OLD_INIT),
                renamed,
                &["infra.keeper", "infra.mongo"],
                &[
                    "Insert:infra.discuss",
                    "Orphan:infra.mongo",
                    "Start:infra.discuss",
                ],
            ),
            // One `Adopt`, which restarts it on the new recipe once no run is in flight, and
            // no `Stop`/`Start`/`Restart` that would cut a run short.
            (
                "a changed running service",
                drift_fixture(false, OLD_INIT),
                drift_fixture(false, NEW_INIT),
                &["infra.keeper", "infra.mongo"],
                &["Adopt:infra.mongo"],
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
            // A drop sends nothing: the parked entry stays, inert. A later reload that adds
            // the service back sends the `Insert` and `Start` the added row pins, and that
            // `Insert` replaces the parked recipe, so the `Start` arms the new definition
            // (`insert_on_a_parked_name_takes_its_new_recipe` in the supervisor).
            (
                "a dropped stopped service",
                drift_fixture(false, OLD_INIT),
                main_file("\n"),
                &[],
                &[],
            ),
        ];
        for (what, old, new, running, want) in rows {
            let (commands, _) = reload_run(&old, &new, running, |_| {});
            assert_eq!(commands, want, "{what}");
        }
    }

    #[test]
    fn a_returning_orphan_lifts_its_mark_by_a_restage() {
        // A reload removes the running `infra.mongo`, which marks it an orphan; a second reload
        // brings its definition back, which adopts it. Pasted back verbatim it is neither
        // changed nor stale, yet it is restaged, since that is what lifts the supervisor's
        // mark and lets `r` restart it again. Drifted, it is stale, and its one `Adopt` lifts
        // the mark too as it restarts it on the new recipe: never a `Restage` beside it.
        let removed: Tree = drift_fixture(false, OLD_INIT)
            .into_iter()
            .map(|(rel, text)| match text.find("mongo ::") {
                Some(at) => (rel, text[..at].to_owned()),
                None => (rel, text),
            })
            .collect();
        let running = ["infra.keeper", "infra.mongo"];
        for (what, back, verb, adopt) in [
            (
                "verbatim",
                drift_fixture(false, OLD_INIT),
                "Restage:infra.mongo",
                "adopted",
            ),
            (
                "drifted",
                drift_fixture(false, NEW_INIT),
                "Adopt:infra.mongo",
                "config changed; restarted on it",
            ),
        ] {
            let (commands, log) = reload_chain(
                &PluginsRoot::default(),
                &drift_fixture(false, OLD_INIT),
                &[&removed, &back],
                &running,
                |_| {},
            );
            assert_eq!(
                commands,
                vec![vec!["Orphan:infra.mongo".to_owned()], vec![verb.to_owned()]],
                "{what}",
            );
            assert!(
                log.iter().any(|line| line.contains(adopt)),
                "{what}: the second reload adopted the orphan; log={log:?}"
            );
        }
    }

    #[test]
    fn a_reload_tells_a_poisoned_service_it_adopts_when_its_thread_finishes() {
        // A restart the daemon refuses: a force-abandoned service refuses every re-arm, so
        // `restarted on it` would be false. Three legs over ONE drift fixture, so the wording
        // is read off the same input and only the service's lifecycle differs.
        const POISON_LINE: &str = "staged, but the service is force-abandoned — it adopts the \
                                   new config once its thread finishes";
        const RESTARTED: &str = "config changed; restarted on it";
        let (old, new) = (drift_fixture(true, OLD_INIT), drift_fixture(true, NEW_INIT));
        let running = ["infra.keeper", "infra.mongo"];

        // 1. Plainly running: the plain wording, the control.
        let (commands, log) = reload_run(&old, &new, &running, |_| {});
        assert_eq!(commands, vec!["Adopt:infra.mongo".to_owned()]);
        assert!(
            log.iter().any(|l| l.contains(RESTARTED)),
            "a re-armable running service is restarted on its new config; log={log:?}"
        );

        // 2. Force-abandoned: the verb is unchanged (and it landed in `stale` at all, which
        // proves the name stayed in `running_snapshot`), but the line names what actually
        // adopts it — the thread's end.
        let (commands, log) = reload_run(&old, &new, &running, |r| {
            r.service_abandoned("infra.mongo", FORCE_ABANDON_REASON);
        });
        assert_eq!(
            commands,
            vec!["Adopt:infra.mongo".to_owned()],
            "the poison changes the wording, never the verb",
        );
        assert!(
            log.iter().any(|l| l.contains(POISON_LINE)),
            "a poisoned service is told what actually adopts the recipe; log={log:?}"
        );
        assert!(
            !log.iter().any(|l| l.contains(RESTARTED)),
            "…and is not also told it restarted; log={log:?}"
        );

        // 3. Abandoned, then reclaimed by the thread's join: the reclaim parks the service, so
        // it leaves the running set and its verdict moves to the non-running `changed` arm —
        // whose ordinary wording is the honest one for a parked service.
        let (commands, log) = reload_run(&old, &new, &running, |r| {
            r.service_abandoned("infra.mongo", FORCE_ABANDON_REASON);
            r.service_paused("infra.mongo", true);
        });
        assert_eq!(commands, vec!["Restage:infra.mongo".to_owned()]);
        assert!(
            log.iter()
                .any(|l| l.contains("applied (takes effect on next start)")),
            "a reclaimed service is parked, so staging IS adoption; log={log:?}"
        );
        assert!(
            !log.iter().any(|l| l.contains(POISON_LINE))
                && !log.iter().any(|l| l.contains(RESTARTED)),
            "…and neither the poison line nor the running one survives the reclaim; log={log:?}"
        );
    }

    /// The parity fixture: the shape a reload-add actually takes in the wild — a
    /// packaged id (so it groups under its package), an emoji description, a long
    /// `||`-guarded `on_start` one-liner, a range cadence — with `autostart` left at its
    /// default (true), or written `false` when `autostart` is false.
    fn added_fixture(autostart: bool) -> Tree {
        let autostart = if autostart { "" } else { "autostart   false" };
        vec![
            ("daemon.afk", "\n\nimport \"lun\"\n".to_owned()),
            (
                "lun/lun.afk",
                format!(
                    r#"import "afkd"; import "svc:interval"

                refine :: service(interval) {{
                  every       1m~3m
                  work_dir    "/repo"
                  description "lunchbox の再起動 🛠️"
                  {autostart}
                  on_start proc() {{
                    $ docker start lunchbox-mongodb 2>/dev/null || docker run --name lunchbox-mongodb -p 27017:27017 -d mongo:7 --replSet rs0
                  }}
                  on_run proc(run: afkd.Run) {{
                    $ mongosh --quiet --eval 'db.serverStatus().uptime'
                  }}
                }}
                "#
                ),
            ),
        ]
    }

    /// Reloads an empty config-of-record onto `src` with a real status snapshot attached,
    /// and returns the coarse `state` `afk status` reads back for `name` — through the
    /// on-disk file, the way the reader gets it.
    fn reloaded_status_state(files: &Tree, name: &str) -> String {
        let (dir, config_path) = write_tree(files);
        let status_path = dir.path().join("status.json");
        let daemon = Arc::new(DaemonLog::disabled());
        let reporter = Arc::new(HeadlessReporter::new(
            Arc::new(InterruptInbox::new()),
            Arc::new(SignalListener::install().expect("install")),
            Arc::clone(&daemon),
            Arc::new(NoDialer),
        ));
        reporter.set_status(Arc::new(StatusHandle::new(
            status_path.clone(),
            &config_path,
            &[],
        )));
        let (control, control_rx) = control_channel();
        let _answered = answering(control_rx, |_| {});
        let mut cor = ConfigOfRecord {
            config: load_discovered(&main_file("\n")),
            ..ConfigOfRecord::default()
        };
        let observer = Arc::new(RecordingReporter::new().recording_next_run()) as Arc<dyn Reporter>;
        let _ = headless_reload(
            ConfigSource::Files(&config_path),
            &PluginsRoot::default(),
            None,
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
            .to_owned()
    }

    #[test]
    fn the_added_wire_seed_and_the_status_seed_agree() {
        // Parity: an added service's initial coarse state is ONE datum folded by two
        // surfaces — `status.json` (what `afk status` prints) and the `ServiceState` the
        // reload pushes onto the host registry (what a late-attaching `afk top` snapshots).
        // Assert they read the same value over one shared fixture, not two hand-written
        // strings, and that the value is boot's: `starting` for an add the reload starts,
        // whose own events settle it, and parked for one with `autostart false`, which no
        // event ever will.
        let name = "lun.refine";
        for (autostart, want) in [(true, "starting"), (false, PARKED_STATE)] {
            let config = load_tree(&added_fixture(autostart));
            let wire = added_service_states(
                &config,
                &[name.to_owned()],
                &sandbox_registry(&config.sandboxes),
                &ProviderRegistry::builtin(),
            );
            let seed = wire.first().expect("added seed built");
            assert_eq!(
                seed.state,
                reloaded_status_state(&added_fixture(autostart), name),
                "autostart {autostart}: the `afk top` wire seed and the `afk status` seed \
                 must agree on an added service's coarse state",
            );
            assert_eq!(seed.state, want, "autostart {autostart}");
            // The metadata crosses whole, not as a husk.
            assert_eq!(seed.name, name);
            assert_eq!(seed.description, "lunchbox の再起動 🛠️");
            assert_eq!(seed.group, "lun");
            assert_eq!(seed.trigger_label, "Every 1m~3m");
        }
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
                    vec!["Restage:infra.mongo".to_owned()],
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
