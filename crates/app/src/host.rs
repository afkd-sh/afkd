//! The daemon side of the `afk top` split (ADR-0060): the control listener a running
//! daemon always hosts, a broadcasting [`Reporter`] and [`LogSink`] fanning events and
//! child lines out to every attached client, and a mux funnelling every client's commands
//! into the one control receiver the supervisor selects on. Here, over the pure
//! [`afkd_wire::proto`] codec, whose mirror types keep the wire contract apart from the
//! engine's.
//!
//! Two transports, one [`handle_connection`]: the per-home `0600` socket trusts its
//! directory and welcomes with `auth: none`; the optional TCP listener requires a password,
//! compared with the constant-time [`ct_eq`]. No TLS: front TCP with an SSH tunnel.
//!
//! One mutex covers the client list and the per-service seed state ([`Inner`]), so an
//! attach's snapshot reflects every event up to its registration and it gets every event
//! after: no gap, no duplicate. Each client has a writer thread on a bounded queue; the
//! broadcaster `try_send`s under the lock and prunes a full or gone client, so a slow one
//! never back-pressures the supervisor.

use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use afkd_engine::control::{
    AckWaiter, ControlRequest, ControlScope, ControlSender, LifecycleOutcome, ServiceControl,
};
use afkd_engine::daemoncall::{DaemonReply, DaemonRequest, DaemonTarget};
use afkd_engine::log::{LogSink, LogStream as EngineLogStream};
use afkd_engine::queue::QueueRegistry;
use afkd_engine::report::Reporter;
use afkd_engine::secret::ct_eq;
use afkd_engine::sync::{lock, StopToken, STOP_POLL};
use afkd_engine::trace::{TraceEvent as EngineTraceEvent, TraceSink};
use afkd_lang::BindSetting;
use afkd_system::cgroup::MemoryCeilings;
use afkd_system::clock::SystemClock;
use afkd_system::tools::SOCKET_PATH_MAX;
use afkd_tui::config_order_rank;
use afkd_wire::backfill::{self, served_backfill_lines, RunBases, RunCorpus};
use afkd_wire::convert::trace_event_to_wire;
use afkd_wire::endpoint::{with_default_port, DEFAULT_TOP_PORT};
use afkd_wire::proto::{
    self, Auth, Command, ControlCopy, Event, Frame, Handshake, LaneState, Log, LogStream, Meta,
    ReloadOutcome, ServiceState, Trace, MAX_LINE, PROTO_VERSION,
};
use afkd_wire::transport::{framed, ControlStream};
use afkd_wire::verb::ControlVerb;

use crate::reconcile::OrphanStash;
use crate::DaemonLog;
use afkd_plugin_host::plugins::PluginsRoot;

/// How long a fresh connection has to send its `Hello`, so a silent peer cannot park a
/// thread and fd forever (slowloris). Cleared once the handshake succeeds.
const HANDSHAKE_READ_TIMEOUT: Duration = Duration::from_secs(2);

/// How long an ack thread parks on an awaited `start`/`stop`/`restart`. A `NoOp` resolves
/// synchronously long before this; the bound only caps a thread parked on a wedged stop.
const CONTROL_ACK_WAIT: Duration = Duration::from_secs(30);

/// The daemon-wide triggers a client's global commands call: `reload`, the SIGHUP
/// counterpart, and `quit`, the SIGTERM one. Bare `Fn()`s, since neither carries a service
/// or an ack.
#[derive(Clone)]
pub(crate) struct Triggers {
    pub(crate) reload: Arc<dyn Fn() + Send + Sync>,
    pub(crate) quit: Arc<dyn Fn() + Send + Sync>,
}

#[cfg(test)]
impl Triggers {
    /// Triggers that do nothing, for a host whose test sends neither command.
    pub(crate) fn inert() -> Self {
        Self {
            reload: Arc::new(|| {}),
            quit: Arc::new(|| {}),
        }
    }
}

/// How many runs the lane named `lane` admits at once, or `None` when nothing has minted
/// that lane.
fn lane_capacity(lanes: &QueueRegistry, lane: &str) -> Option<u32> {
    lanes.existing(lane).map(|slot| slot.capacity() as u32)
}

/// Every declared lane's reading as the wire carries it, sorted by name, with the capacity
/// its config declares.
fn lane_states(lanes: &QueueRegistry) -> Vec<LaneState> {
    let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    let declared = lanes.declared();
    lanes
        .readings()
        .into_iter()
        .map(|reading| LaneState {
            declared: declared
                .iter()
                .find(|queue| queue.name == reading.name)
                .map_or(count(reading.capacity), |queue| count(queue.capacity)),
            name: reading.name,
            capacity: count(reading.capacity),
            held: count(reading.held),
            waiting: count(reading.waiting),
        })
        .collect()
}

/// Sets the lane's capacity, clamped into `0..=MAX_QUEUE_CAPACITY`, and returns what it now
/// holds, or `None` with no such lane rather than minting a phantom. A joined machine's server
/// sets a lane through it too (`headless`'s `apply_lane_capacity`), so its frame does what this
/// socket's `QueueCapacity` command does.
pub(crate) fn set_lane_capacity(lanes: &QueueRegistry, lane: &str, want: u32) -> Option<u32> {
    let slot = lanes.existing(lane)?;
    // The one place the bound is applied: the client sends an absolute target, so a
    // request past the top settles there. No floor: `0` is a capacity, not silence.
    let want = (want as usize).min(afkd_lang::MAX_QUEUE_CAPACITY);
    slot.set_capacity(want);
    Some(slot.capacity() as u32)
}

/// A listener [`accept_loop`] accepts from, so the loop body is one for both transports.
trait AcceptStream {
    /// Accepts one connection.
    fn accept_stream(&self) -> io::Result<ControlStream>;
}

impl AcceptStream for UnixListener {
    fn accept_stream(&self) -> io::Result<ControlStream> {
        self.accept().map(|(stream, _)| ControlStream::Uds(stream))
    }
}

impl AcceptStream for TcpListener {
    fn accept_stream(&self) -> io::Result<ControlStream> {
        self.accept().map(|(stream, _)| {
            // The streaming loop clears its read timeout, so without keepalive a half-open
            // peer leaks its threads forever. Best-effort.
            let _ = afkd_wire::keepalive::arm_tcp_keepalive(&stream);
            ControlStream::Tcp(stream)
        })
    }
}

/// How an accept loop authenticates. Explicit rather than an `Option<Arc<str>>`, so "the
/// operator opted out" can never be read as "the password was absent".
#[derive(Clone)]
pub(crate) enum AuthPolicy {
    /// The local socket: no password, any carried one ignored.
    LocalTrust,
    /// A shared password gates TCP, compared with [`ct_eq`].
    Password(Arc<str>),
    /// An unauthenticated TCP endpoint: `password none`. Any carried password is ignored
    /// and the welcome says [`Auth::Open`].
    Open,
}

// Leaves out the password.
impl std::fmt::Debug for AuthPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LocalTrust => f.write_str("LocalTrust"),
            Self::Password(_) => f.debug_tuple("Password").finish_non_exhaustive(),
            Self::Open => f.write_str("Open"),
        }
    }
}

/// A resolved TCP endpoint from the `bind { }` block, parsed in the wiring layer so the
/// config core stays address-blind.
#[derive(Debug)]
pub(crate) struct TcpEndpoint {
    /// The address to bind the TCP listener on.
    pub listen: SocketAddr,
    /// The shared secret or the explicit opt-out.
    pub auth: AuthPolicy,
}

/// Parses the opaque `bind { }` block into a [`TcpEndpoint`], or a `path:line`-stamped
/// problem. Fail-closed: no `listen`, an unparseable one, or a missing password is `Err`
/// and the daemon stays socket-only, unless the block wrote the bare-word `password none`.
/// A typo or an `@`-reference expanding to `none` still fails closed.
pub(crate) fn parse_tcp_endpoint(
    bind: &BindSetting,
    config_path: &Path,
) -> Result<TcpEndpoint, String> {
    let settings = &bind.settings;
    let stamp = |key: &str, problem: String| {
        crate::setting_stamp(config_path, settings, bind.line, key, &problem)
    };
    let listen = settings.scalar("listen").map_err(|_| {
        stamp(
            "listen",
            "a `bind` block requires a `listen` address".to_owned(),
        )
    })?;
    // A portless address binds `DEFAULT_TOP_PORT`, as the client's does. The bind needs a
    // numeric address, so a hostname the client accepts is refused here.
    let listen: SocketAddr = with_default_port(listen).parse().map_err(|_| {
        stamp(
            "listen",
            format!(
                "`{listen}` is not a valid `host:port` address (the `:port` is optional and \
                 defaults to {DEFAULT_TOP_PORT})"
            ),
        )
    })?;
    // Set only by a bare-word `password none`, never a quoted or interpolated value.
    if bind.password_none {
        return Ok(TcpEndpoint {
            listen,
            auth: AuthPolicy::Open,
        });
    }
    let password = settings.opt_scalar("password").unwrap_or_default();
    if password.is_empty() {
        return Err(stamp(
            "password",
            "a TCP `bind` requires a non-empty `password` (the TCP endpoint stays disabled without one)".to_owned(),
        ));
    }
    Ok(TcpEndpoint {
        listen,
        auth: AuthPolicy::Password(Arc::from(password)),
    })
}

/// The bound depth of each client's outbound queue. A client that fills it is pruned, not
/// buffered: its card is a fold over the event stream, so a lost event would leave it
/// wrong until a reseed, while a reconnect rebuilds it correctly. The log and trace sinks
/// drop frames instead (see [`BroadcastLogSink`]). 4096 absorbs a ~680-service reconcile
/// burst; the ring pre-allocates ~64 KiB per client.
const CLIENT_QUEUE: usize = 4096;

/// One attached client: its id and its writer thread's queue of `\n`-terminated lines.
struct Client {
    /// A monotonic id, used to prune this client on EOF.
    id: u64,
    /// The bounded queue its dedicated writer thread drains to the socket.
    tx: SyncSender<Arc<str>>,
}

/// The shared registry: the attached clients plus the per-service seed. One lock covers
/// both, so attach is atomic w.r.t. an event.
struct Inner {
    /// The currently-attached clients, in attach order.
    clients: Vec<Client>,
    /// Each service's seed entry, in config order; only the coarse `state` is folded from
    /// events.
    services: Vec<ServiceState>,
    /// When each running service's run started, so a late client seeds its real start.
    run_started_at: HashMap<String, Instant>,
    /// Each armed service's next-run deadline on the daemon's clock, so the snapshot stamps a
    /// fresh `next_ms`. An `Instant`, not the remaining, so it stays current between reports.
    next_run_at: HashMap<String, Instant>,
    /// When each service last emitted output from a run: the only source of the activity
    /// column on either transport. Stamped only while [`run_started_at`](Self::run_started_at)
    /// holds the service, so boot narration and `init`/`cleanup` never re-anchor it. Boot-seeded
    /// from the run dirs and the run tally ([`boot_activity_seed`]), and pruned with its name,
    /// so a pool copy re-minted onto a reused index starts blank.
    last_activity_at: HashMap<String, Instant>,
    /// When each service entered its current coarse state, stamped on a real change only,
    /// so a late attach reads the true dwell.
    state_entered_at: HashMap<String, Instant>,
    /// When the daemon booted, on its own clock; crossed as `uptime_ms`.
    started_at: Instant,
    /// The next client id (monotonic, never reused).
    next_id: u64,
    /// When the daemon crossed its drain edge. Its presence gates the mux (a control
    /// arriving mid-drain is refused, not dropped) and its age stamps the snapshot.
    quitting_since: Option<Instant>,
    /// The last fold state any client pushed, replayed on attach. In memory only, stored
    /// opaquely, last-writer-wins (afkd has no client identity), and bounded by the codec's
    /// [`MAX_LINE`] cap.
    view_state: Option<proto::ViewState>,
    /// The daemon's `<state dir>/runs` and its live `<temp>/afkd/runs`, which a TCP backfill
    /// and a [`Command::Runs`] query read. Injected at [`SocketHost::start`] so the host's
    /// tests stay hermetic.
    run_bases: RunBases,
    /// The daemon log, when a daemon started one. Cloned out under the lock, emitted
    /// outside it.
    daemon_log: Option<Arc<DaemonLog>>,
    /// The status handle a [`Command::Status`] query is answered from; serialized outside
    /// the lock.
    status: Option<Arc<crate::status::StatusHandle>>,
    /// The live queue lanes a [`Command::QueueCapacity`] moves and the snapshot reads.
    lanes: Option<Arc<QueueRegistry>>,
    /// The lane table the last [`Meta::Lanes`] carried, so a tick that finds it unchanged
    /// sends nothing. `None` once an attach snapshot read another table, so the next tick
    /// re-sends the table to everyone.
    lanes_sent: Option<Vec<LaneState>>,
    /// The last host-load frame broadcast, already serialized, replayed after the attach
    /// `Snapshot` so a new client is not blank for a cadence. The very bytes the fan-out
    /// sent, so the seed cannot drift.
    host_load: Option<Arc<str>>,
    /// The config file this daemon loaded, which `doctor` and `validate` queries re-load,
    /// so they answer for the file as it stands now, as a reload would load it.
    config_path: Option<PathBuf>,
    /// The plugins root this daemon discovers from, which `doctor` and `validate` queries
    /// discover under again, as a reload would.
    plugins_root: PluginsRoot,
    /// The single-flight guard for a [`Command::Doctor`] pass, the one query that spawns.
    /// An `Arc<AtomicBool>` cleared by the pass's own RAII guard, so a panicking pass
    /// cannot leave the daemon refusing forever.
    doctor_running: Arc<AtomicBool>,
    /// What this daemon caps its runs with, which a [`Command::Doctor`] pass reports and
    /// judges each sandbox's ceiling against: the daemon's own verdict, not the pass's.
    memory_ceilings: Arc<MemoryCeilings>,
    /// Called after each [`Command::QueueCapacity`] that set a lane, outside the lock: how the
    /// machine hears of a capacity moved from the socket. Set once.
    lane_set: OnceLock<Arc<dyn Fn() + Send + Sync>>,
}

impl Inner {
    /// Fans one line out to every client, pruning any whose queue is full or gone.
    fn broadcast(&mut self, line: &Arc<str>) {
        self.clients
            .retain(|c| c.tx.try_send(Arc::clone(line)).is_ok());
    }

    /// Offers one line of `service`'s run output to every client, retaining them all: the
    /// lossy rule. Stamps the last-emit time first, even with no client attached, but only
    /// mid-run.
    fn offer_run_output(&mut self, service: &str, line: &Arc<str>) {
        if self.run_started_at.contains_key(service) {
            self.last_activity_at
                .insert(service.to_owned(), Instant::now());
        }
        for client in &self.clients {
            let _ = client.tx.try_send(Arc::clone(line));
        }
    }
}

/// Stamps `state`'s `queue_capacity` from the live lane on the way out of [`Inner`].
/// Unconditional: a lane-less service is stamped `None` too, or a card whose lane a
/// reload removed would cross with its old lane's capacity.
fn stamp_capacity(lanes: Option<&Arc<QueueRegistry>>, state: &mut ServiceState) {
    state.queue_capacity = lanes.and_then(|lanes| lane_capacity(lanes, &state.queue));
}

/// The registry, shared by the host, its connection handlers, and the reporter.
type Shared = Arc<Mutex<Inner>>;

/// The boot seed for [`Inner::last_activity_at`]: each service's last real run's last
/// write, re-anchored on the daemon's clock, so a restart does not blank the column. Uses the
/// backfill's own readers, so local and remote agree on which dir counts. Called before `Inner`
/// is built, outside the lock. Best-effort: no run means no key. A service that keeps every run
/// is dated off its newest kept or live dir alone, its tally never read, so one source dates
/// it. Any other service keeps only its failures, whose newest kept dir is its newest failure,
/// not its newest run, so it takes the newer of its tally's last activity and a run still in
/// its live dir.
fn boot_activity_seed(
    corpus: &RunCorpus,
    seed: &[ServiceState],
    boot: Instant,
) -> HashMap<String, Instant> {
    seed.iter()
        .filter_map(|s| {
            let recorded = backfill::newest_recorded_run_dir(&corpus.activity_runs(&s.name))
                .and_then(|run_dir| backfill::recorded_activity_age(&run_dir));
            // The smaller age is the newer activity.
            let age = match (recorded, corpus.tallied_activity_age(&s.name)) {
                (Some(recorded), Some(tallied)) => recorded.min(tallied),
                (recorded, tallied) => recorded.or(tallied)?,
            };
            Some((s.name.clone(), boot.checked_sub(age).unwrap_or(boot)))
        })
        .collect()
}

/// Binds a Unix socket that is `0600` from the first moment `socket_path` names it. It binds
/// in a private `0700` staging directory beside `socket_path`, `.s`, where no other user
/// reaches it, sets the socket `0600` there, and renames it onto `socket_path`, which
/// atomically replaces a stale socket a crashed daemon left. The staging directory is then
/// removed. The staging path is as long as `<parent>/sock`, so a path that binds directly
/// binds here.
///
/// # Errors
///
/// An `InvalidInput` error naming `socket_path` when it, or its staging socket, is longer than
/// a socket address holds, before anything is created; otherwise the error of the staging
/// directory's creation, the bind, the chmod or the rename, after the staging directory and its
/// socket are removed.
fn bind_private(socket_path: &Path) -> io::Result<UnixListener> {
    let staging = socket_path.parent().unwrap_or(Path::new("")).join(".s");
    let staged = staging.join("s");
    if staged.as_os_str().len() > SOCKET_PATH_MAX || socket_path.as_os_str().len() > SOCKET_PATH_MAX
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "the control socket path {} is longer than a socket address holds",
                socket_path.display()
            ),
        ));
    }
    // A crashed daemon may have left its staging directory behind.
    let _ = fs::remove_file(&staged);
    let _ = fs::remove_dir(&staging);
    fs::DirBuilder::new().mode(0o700).create(&staging)?;
    let bound = fs::set_permissions(&staging, fs::Permissions::from_mode(0o700))
        .and_then(|()| UnixListener::bind(&staged))
        .and_then(|listener| {
            fs::set_permissions(&staged, fs::Permissions::from_mode(0o600))?;
            fs::rename(&staged, socket_path)?;
            Ok(listener)
        })
        .and_then(|listener| fs::remove_dir(&staging).map(|()| listener));
    if bound.is_err() {
        let _ = fs::remove_file(&staged);
        let _ = fs::remove_dir(&staging);
    }
    bound
}

/// The per-home control-socket host. Constructed only in the run wiring, so the hermetic
/// build never binds.
pub(crate) struct SocketHost {
    /// The client + state registry the accept handlers and the broadcaster share.
    shared: Shared,
    /// Flipped on drop to wind the accept loops down.
    stop: Arc<AtomicBool>,
    /// The accept threads (the UDS loop plus the optional TCP loop), joined on drop.
    handles: Mutex<Vec<JoinHandle<()>>>,
    /// The bound socket path, unlinked on clean shutdown.
    socket_path: PathBuf,
    /// The bound TCP address, so a test can connect to a port-0 listener.
    #[cfg(test)]
    tcp_addr: Option<SocketAddr>,
}

impl SocketHost {
    /// Binds the control socket at `socket_path`, `0600`, and starts accepting clients, the
    /// registry seeded from `seed`. The socket is bound in a private staging directory and
    /// renamed into place, so its name first appears already `0600`. Commands funnel into
    /// `control`; a `reload` or `quit` runs its trigger in `triggers`. Replacing a stale socket
    /// is safe because `run_headless` already holds the run-lock. A `tcp` bind failure degrades
    /// to socket-only with a warning, never failing the run. `runs` is read once here to
    /// boot-seed the activity and run-history columns, and its bases then serve TCP backfills
    /// and run queries; its tally seeds the services that do not keep every run.
    pub(crate) fn start(
        socket_path: &Path,
        control: &ControlSender,
        triggers: &Triggers,
        seed: &[ServiceState],
        tcp: Option<TcpEndpoint>,
        runs: RunCorpus,
        daemon_log: Option<Arc<DaemonLog>>,
    ) -> io::Result<Self> {
        if let Some(parent) = socket_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let listener = bind_private(socket_path)?;
        listener.set_nonblocking(true)?;

        let boot = Instant::now();
        // Before `Inner` exists, so this walk never runs inside the registry lock.
        let last_activity_at = boot_activity_seed(&runs, seed, boot);
        // …and each service's run history, which no client-session fold can recover. This
        // generation's runs fold live (`emit_guarded`), so nothing counts twice.
        let history = backfill::run_history_seed(&runs, seed);
        let mut services = seed.to_vec();
        for entry in &mut services {
            if let Some(folded) = history.get(&entry.name) {
                entry.runs_total = folded.runs_total;
                entry.run_failures_total = folded.run_failures_total;
                entry.run_time_total_ms = folded.run_time_total_ms;
                entry.ok_run_time_total_ms = folded.ok_run_time_total_ms;
            }
        }
        let tcp_log = daemon_log.clone();
        let shared: Shared = Arc::new(Mutex::new(Inner {
            clients: Vec::new(),
            services,
            run_started_at: HashMap::new(),
            next_run_at: HashMap::new(),
            last_activity_at,
            // Nothing re-emits the boot seed states, so without this stamp a late attach
            // would fall back to the attach instant for exactly these badges.
            state_entered_at: seed
                .iter()
                .map(|s| (s.name.clone(), boot))
                .collect::<HashMap<_, _>>(),
            started_at: boot,
            next_id: 0,
            view_state: None,
            quitting_since: None,
            run_bases: runs.bases,
            daemon_log,
            status: None,
            lanes: None,
            lanes_sent: None,
            host_load: None,
            config_path: None,
            plugins_root: PluginsRoot::default(),
            doctor_running: Arc::new(AtomicBool::new(false)),
            memory_ceilings: MemoryCeilings::undetected(),
            lane_set: OnceLock::new(),
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let mut handles = Vec::new();

        // The UDS accept loop: local trust, welcomes with `auth: none`.
        {
            let shared = Arc::clone(&shared);
            let stop = Arc::clone(&stop);
            let control = control.clone();
            let triggers = triggers.clone();
            if let Ok(handle) =
                std::thread::Builder::new()
                    .name("afkd-host".into())
                    .spawn(move || {
                        accept_loop(
                            &listener,
                            &AuthPolicy::LocalTrust,
                            &shared,
                            &control,
                            &triggers,
                            &stop,
                            ENDPOINT_UDS,
                        );
                    })
            {
                handles.push(handle);
            }
        }

        // Password-gated unless the bind opted out. A bad address or bind error degrades
        // to socket-only with a warning, never aborting the daemon.
        #[cfg(test)]
        let mut tcp_addr = None;
        if let Some(ep) = tcp {
            match TcpListener::bind(ep.listen).and_then(|l| {
                l.set_nonblocking(true)?;
                Ok(l)
            }) {
                Ok(tcp_listener) => {
                    #[cfg(test)]
                    {
                        tcp_addr = tcp_listener.local_addr().ok();
                    }
                    let shared = Arc::clone(&shared);
                    let stop = Arc::clone(&stop);
                    let control = control.clone();
                    let triggers = triggers.clone();
                    // For an open endpoint, say anyone who can reach the address can attach.
                    // Here, where the parsed `SocketAddr` is, so the config warning stays
                    // address-blind.
                    let open = matches!(ep.auth, AuthPolicy::Open);
                    if let Some(daemon) = &tcp_log {
                        daemon.tcp_bound(ep.listen, open);
                    }
                    if open {
                        eprintln!(
                            "afkd: TCP endpoint {} is bound UNAUTHENTICATED (`password nil`); \
                             anyone who can reach {} can attach{}",
                            ep.listen,
                            ep.listen,
                            if ep.listen.ip().is_loopback() {
                                ""
                            } else {
                                " — this address is not loopback"
                            }
                        );
                    }
                    if let Ok(handle) = std::thread::Builder::new()
                        .name("afkd-host-tcp".into())
                        .spawn(move || {
                            accept_loop(
                                &tcp_listener,
                                &ep.auth,
                                &shared,
                                &control,
                                &triggers,
                                &stop,
                                ENDPOINT_TCP,
                            );
                        })
                    {
                        handles.push(handle);
                    }
                }
                Err(err) => eprintln!(
                    "afkd: cannot bind the TCP endpoint {}: {err}; afk top TCP endpoint disabled",
                    ep.listen
                ),
            }
        }

        Ok(Self {
            shared,
            stop,
            handles: Mutex::new(handles),
            socket_path: socket_path.to_path_buf(),
            #[cfg(test)]
            tcp_addr,
        })
    }

    /// Wraps `inner` in a [`BroadcastReporter`] that forwards every event to `inner` and
    /// fans it out to every client: the one reporter the run wires to both `build_first`
    /// and the supervisor. `orphans` is passed per reporter so the host stays
    /// reload-agnostic.
    pub(crate) fn reporter(
        &self,
        inner: Arc<dyn Reporter>,
        orphans: Arc<OrphanStash>,
    ) -> Arc<dyn Reporter> {
        Arc::new(BroadcastReporter {
            inner,
            shared: Arc::clone(&self.shared),
            orphans,
        })
    }

    /// Broadcasts a reload outcome as [`Meta::Reloaded`] with no verdicts: the failure and
    /// no-change arms. A pure relay that folds no per-service state, so it cannot desync a
    /// client's cards.
    pub(crate) fn broadcast_reload(&self, outcome: ReloadOutcome, message: String) {
        let line = framed(&Frame::Meta(Meta::reloaded(outcome, message)));
        lock(&self.shared).broadcast(&line);
    }

    /// Broadcasts one host-load reading as [`Meta::HostLoad`] and retains it as the seed for
    /// a client attaching before the next tick. Store and fan-out share one lock, and a
    /// duplicate load frame is idempotent anyway.
    pub(crate) fn broadcast_host_load(&self, load: afkd_system::hostload::HostLoad) {
        let line = framed(&Frame::Meta(Meta::HostLoad {
            cpu_pct: load.cpu_pct,
            mem_used: load.mem_used,
            mem_total: load.mem_total,
            rx_bps: load.rx_bps,
            tx_bps: load.tx_bps,
        }));
        let mut inner = lock(&self.shared);
        inner.host_load = Some(Arc::clone(&line));
        inner.broadcast(&line);
    }

    /// Broadcasts an applied reload's outcome and reconcile verdicts, and folds each into
    /// the seed registry under the same lock, so a late attach snapshots what the broadcast
    /// said: added services upsert (no blank husk), changed ones merge metadata only (never
    /// live state), dropped ones are pruned, the `orphan` bit sets or clears, and the
    /// registry re-sorts to `order`. `stale` is narrowed to the entries whose `stale` bit is
    /// still lit: the restart the reload sent lights it when it waits for a run, and the
    /// re-arm clears it, so a restart that already happened is not named. The outcome is
    /// always `Applied`: reaching here means the config swapped.
    #[expect(
        clippy::too_many_arguments,
        reason = "one argument per field of the reload result it broadcasts"
    )]
    pub(crate) fn broadcast_reload_result(
        &self,
        message: String,
        mut added: Vec<ServiceState>,
        mut changed: Vec<ServiceState>,
        orphaned: Vec<String>,
        adopted: Vec<String>,
        dropped: &[String],
        mut stale: Vec<String>,
        order: &[String],
    ) {
        // From the live registry; the reload has already re-asserted declared capacities.
        let lanes = lock(&self.shared).lanes.clone();
        for svc in added.iter_mut().chain(changed.iter_mut()) {
            stamp_capacity(lanes.as_ref(), svc);
        }
        let mut inner = lock(&self.shared);
        // Read under the lock the broadcast goes out under, so a re-arm's own frame cannot
        // land between the read and the verdict that would relight the marker.
        stale.retain(|name| inner.services.iter().any(|s| &s.name == name && s.stale));
        let line = framed(&Frame::Meta(Meta::Reloaded {
            message,
            outcome: ReloadOutcome::Applied,
            added: added.clone(),
            changed: changed.clone(),
            orphaned: orphaned.clone(),
            adopted: adopted.clone(),
            dropped: dropped.to_vec(),
            stale,
            order: order.to_vec(),
        }));
        // Overwrite a husk entry on a name match, else push.
        for svc in added {
            // The upsert replaces any husk's state wholesale, so re-stamp the dwell.
            inner
                .state_entered_at
                .insert(svc.name.clone(), Instant::now());
            match inner.services.iter_mut().find(|s| s.name == svc.name) {
                Some(entry) => *entry = carry_run_history(entry, svc),
                None => inner.services.push(svc),
            }
        }
        // Metadata only, leaving live `state`/`busy_ms` and the dwell: a merge is not a
        // transition.
        for svc in changed {
            match inner.services.iter_mut().find(|s| s.name == svc.name) {
                Some(entry) => {
                    entry.trigger_label = svc.trigger_label;
                    entry.trigger_detail = svc.trigger_detail;
                    entry.trigger_fields = svc.trigger_fields;
                    entry.confined = svc.confined;
                    entry.group = svc.group;
                    entry.description = svc.description;
                    entry.queue = svc.queue;
                    entry.queue_priority = svc.queue_priority;
                    entry.is_poller = svc.is_poller;
                }
                None => inner.services.push(svc),
            }
        }
        // The same prune the stop-edge drop performs, so the two paths cannot drift. The
        // name sets are disjoint, so order is safe.
        for name in dropped {
            prune_service(&mut inner, name);
        }
        // Orphaned and adopted names are still running, disjoint from the rest.
        for name in orphaned {
            if let Some(entry) = inner.services.iter_mut().find(|s| s.name == name) {
                entry.orphan = true;
            }
        }
        for name in adopted {
            if let Some(entry) = inner.services.iter_mut().find(|s| s.name == name) {
                entry.orphan = false;
            }
        }
        // The same stable sort the client's live fold runs.
        if !order.is_empty() {
            inner
                .services
                .sort_by_key(|svc| config_order_rank(order, &svc.name));
        }
        inner.broadcast(&line);
    }

    /// Broadcasts a minted pool copy as [`Meta::Spawned`], and upserts and
    /// re-sorts it in the registry under one lock, so a late attach snapshots the same card
    /// at the same position.
    pub(crate) fn broadcast_spawned(&self, mut service: ServiceState, order: &[String]) {
        // The copy shares its base's lane, so it crosses with that lane's live capacity.
        stamp_capacity(lock(&self.shared).lanes.clone().as_ref(), &mut service);
        let line = framed(&Frame::Meta(Meta::Spawned {
            service: Box::new(service.clone()),
            order: order.to_vec(),
        }));
        let mut inner = lock(&self.shared);
        inner
            .state_entered_at
            .insert(service.name.clone(), Instant::now());
        match inner.services.iter_mut().find(|s| s.name == service.name) {
            Some(entry) => *entry = carry_run_history(entry, service),
            None => inner.services.push(service),
        }
        if !order.is_empty() {
            inner
                .services
                .sort_by_key(|svc| config_order_rank(order, &svc.name));
        }
        inner.broadcast(&line);
    }

    /// Pulls a retired pool copy's card through the same [`drop_card`] seam the orphan stop
    /// uses; `reason` goes to the daemon log.
    pub(crate) fn drop_service(&self, service: &str, reason: &str) {
        drop_card(&self.shared, service, reason);
    }

    /// Publishes this registry as the process-global log-broadcast target that
    /// [`tap_log_broadcast`] fans to. Set once by the daemon, never by the hermetic build.
    pub(crate) fn install_log_broadcast(&self) {
        let _ = LOG_BROADCAST.set(Arc::clone(&self.shared));
    }

    /// Hands the registry the status handle, so a [`Command::Status`] query reads the live
    /// model rather than the last flush.
    pub(crate) fn set_status(&self, status: Arc<crate::status::StatusHandle>) {
        lock(&self.shared).status = Some(status);
    }

    /// Hands the registry the config file this daemon loaded and the plugins root it
    /// discovers from, for `doctor` and `validate` queries. A setter, like its siblings, since
    /// `start` sits at clippy's argument limit.
    pub(crate) fn set_config(&self, path: &Path, plugins: &PluginsRoot) {
        let mut inner = lock(&self.shared);
        inner.config_path = Some(path.to_path_buf());
        inner.plugins_root = plugins.clone();
    }

    /// Hands the host the daemon's memory ceilings, so `afk @host doctor` answers for them.
    pub(crate) fn set_memory_ceilings(&self, ceilings: Arc<MemoryCeilings>) {
        lock(&self.shared).memory_ceilings = ceilings;
    }

    /// Hands the registry the live queue lanes, so a [`Command::QueueCapacity`] moves the
    /// lane the runs wait on.
    pub(crate) fn set_lanes(&self, lanes: Arc<QueueRegistry>) {
        lock(&self.shared).lanes = Some(lanes);
    }

    /// Calls `set` after each [`Command::QueueCapacity`] that set a lane, from a connection's
    /// thread, once the new capacity is broadcast. The first call holds for the host's life.
    pub(crate) fn on_lane_set(&self, set: impl Fn() + Send + Sync + 'static) {
        let _ = lock(&self.shared).lane_set.set(Arc::new(set));
    }

    /// Broadcasts the declared lanes' readings as [`Meta::Lanes`] when they differ from the
    /// last table sent, and nothing without a registry. Read under the host lock, so it is
    /// ordered against every attach snapshot.
    pub(crate) fn broadcast_lanes(&self) {
        let mut inner = lock(&self.shared);
        let Some(lanes) = inner.lanes.as_deref().map(lane_states) else {
            return;
        };
        if inner.lanes_sent.as_ref() == Some(&lanes) {
            return;
        }
        let line = framed(&Frame::Meta(Meta::Lanes {
            lanes: lanes.clone(),
        }));
        inner.broadcast(&line);
        inner.lanes_sent = Some(lanes);
    }

    /// Broadcasts one lane's effective capacity as [`Meta::QueueCapacity`], so every
    /// dashboard's next `+`/`-` starts from the same number.
    pub(crate) fn broadcast_queue_capacity(&self, queue: &str, capacity: u32) {
        broadcast_lane(&self.shared, queue, capacity);
    }

    /// The seed registry's service names, in registry order (test observability).
    #[cfg(test)]
    pub(crate) fn registry_order(&self) -> Vec<String> {
        lock(&self.shared)
            .services
            .iter()
            .map(|s| s.name.clone())
            .collect()
    }

    /// The seed registry's cards, in registry order (test observability).
    #[cfg(test)]
    pub(crate) fn registry_cards(&self) -> Vec<ServiceState> {
        lock(&self.shared).services.clone()
    }

    /// The number of currently-attached clients (test observability).
    #[cfg(test)]
    fn client_count(&self) -> usize {
        lock(&self.shared).clients.len()
    }

    /// The TCP listener's bound address (test observability).
    #[cfg(test)]
    pub(crate) fn tcp_addr(&self) -> Option<SocketAddr> {
        self.tcp_addr
    }
}

impl Drop for SocketHost {
    /// Winds the accept loops down, joins them, and unlinks the socket. Connection handlers
    /// are detached and die on client EOF.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        for handle in lock(&self.handles).drain(..) {
            let _ = handle.join();
        }
        let _ = fs::remove_file(&self.socket_path);
    }
}

/// The broadcasting [`Reporter`]: each call forwards to the daemon's reporter, folds the
/// coarse state onto the seed entry, and broadcasts the event to every client.
struct BroadcastReporter {
    /// The daemon's base reporter (the `HeadlessReporter`), forwarded to untouched.
    inner: Arc<dyn Reporter>,
    /// The shared client + state registry.
    shared: Shared,
    /// The daemon's orphan stash: an orphan's stop edge releases its entry and drops its
    /// card in one act.
    orphans: Arc<OrphanStash>,
}

impl BroadcastReporter {
    /// Frames `event` (before the lock), then under the one lock folds the coarse state and
    /// broadcasts.
    fn emit(&self, service: &str, state: Option<&str>, event: Event) {
        self.emit_guarded(service, None, state, event);
    }

    /// [`emit`](Self::emit) under a compare-and-set: with `only_if`, nothing happens unless
    /// the stored state still reads it. For a signal closing a window the service may have
    /// left, as a poller's late `check_finished`.
    fn emit_guarded(
        &self,
        service: &str,
        only_if: Option<&str>,
        state: Option<&str>,
        event: Event,
    ) {
        // Taken before `event` moves, and folded under the lock that guards the attach
        // snapshot: a concurrent attach sees the delta or the broadcast, never both.
        let usage = match &event {
            Event::AgentFinished {
                turns,
                tokens,
                cost,
                ..
            } => Some((
                u64::from(turns.unwrap_or(0)),
                tokens.unwrap_or(0),
                cost.unwrap_or(0.0),
            )),
            _ => None,
        };
        // A completed run extends the boot-seeded history, under the same exactly-once
        // argument.
        let completed = match &event {
            Event::RunOk { elapsed_ms, .. } => Some((true, *elapsed_ms)),
            Event::RunFailed { elapsed_ms, .. } => Some((false, *elapsed_ms)),
            _ => None,
        };
        // The poison bit is made durable on the entry, so a reconnect reads it.
        let poison = matches!(&event, Event::ServiceCrashed { poisoned: true, .. });
        // …and lifted on the reclaim, the one route a poisoned service takes to `stopped`.
        let reclaim = matches!(&event, Event::ServicePaused { paused: true, .. });
        // A failed run's troubled mark is lifted on the re-arm, as the client's own fold
        // lifts it. Not on the `"armed"` fold, which a finished run also takes.
        let rearm = matches!(&event, Event::ServiceArmed { .. });
        // A block's lane wait is made durable on the entry, so a late attach reads it.
        let waiting_on = match &event {
            Event::RunQueueWaiting { queue, .. } => Some(Some(queue.clone())),
            Event::RunQueueEntered { .. } => Some(None),
            _ => None,
        };
        let line = framed(&Frame::Event(event));
        let mut inner = lock(&self.shared);
        if let Some(only_if) = only_if {
            // A service that moved on, or was never registered, closes nothing.
            if !inner
                .services
                .iter()
                .any(|s| s.name == service && s.state == only_if)
            {
                return;
            }
        }
        let state = match waiting_on {
            // A block waits mid-run only in a run: an `on_start` block's wait moves no state.
            Some(Some(_)) if !inner.run_started_at.contains_key(service) => None,
            // Its close ends only the wait it opened, never a stop that moved the service on.
            Some(None)
                if !inner
                    .services
                    .iter()
                    .any(|s| s.name == service && s.state == "queued") =>
            {
                None
            }
            _ => state,
        };
        if let (Some(waiting_on), Some(entry)) = (
            waiting_on,
            inner.services.iter_mut().find(|s| s.name == service),
        ) {
            if waiting_on.is_none() || state.is_some() {
                entry.waiting_on = waiting_on;
            }
        }
        if let Some((turns, tokens, cost)) = usage {
            // Usage folds independently of the state machine.
            if let Some(entry) = inner.services.iter_mut().find(|s| s.name == service) {
                entry.turns += turns;
                entry.tokens += tokens;
                entry.cost += cost;
            }
        }
        if let Some(state) = state {
            // Only on a real change, or a long `Stopping` would read as freshly entered.
            let changed = inner
                .services
                .iter()
                .find(|s| s.name == service)
                .is_none_or(|entry| entry.state != state);
            if changed {
                inner
                    .state_entered_at
                    .insert(service.to_owned(), Instant::now());
            }
            // A reload-added service the seed never saw is appended name-and-state only.
            match inner.services.iter_mut().find(|s| s.name == service) {
                Some(entry) => {
                    state.clone_into(&mut entry.state);
                    // The poison lasts exactly as long as the abandoned thread.
                    if poison {
                        entry.poisoned = true;
                    } else if reclaim {
                        entry.poisoned = false;
                    }
                    if rearm {
                        entry.faulted_since_arm = false;
                    }
                }
                // A husk has no config metadata and no run history; its runs count from
                // here.
                None => inner.services.push(ServiceState {
                    name: service.to_owned(),
                    state: state.to_owned(),
                    poisoned: poison,
                    ..ServiceState::default()
                }),
            }
            // A run begins at `busy` and settles at `armed`/`stopped`/`crashed`, or is
            // discarded at `starting` (else a restart would leave a growing `busy_ms` under a
            // `Starting` badge). A drain keeps it: the run may still be going. `queued` and
            // `checking` touch it in neither direction, keeping the wait out of `busy_ms`.
            match state {
                "busy" => {
                    inner
                        .run_started_at
                        .entry(service.to_owned())
                        .or_insert_with(Instant::now);
                }
                "armed" | "starting" | "stopped" | "crashed" => {
                    inner.run_started_at.remove(service);
                    // A run that ended mid-wait waits on nothing.
                    if let Some(entry) = inner.services.iter_mut().find(|s| s.name == service) {
                        entry.waiting_on = None;
                    }
                }
                _ => {}
            }
            // Exactly one timing cell live: every non-armed state clears the deadline;
            // `armed` waits for the drive loop's next report.
            match state {
                "busy" | "queued" | "checking" | "starting" | "stopped" | "crashed" => {
                    inner.next_run_at.remove(service);
                }
                _ => {}
            }
        }
        // After the state block, which appends a husk, so a husk's first run counts.
        if let Some((succeeded, elapsed_ms)) = completed {
            if let Some(entry) = inner.services.iter_mut().find(|s| s.name == service) {
                entry.runs_total += 1;
                entry.run_time_total_ms += elapsed_ms;
                if succeeded {
                    entry.ok_run_time_total_ms += elapsed_ms;
                } else {
                    entry.run_failures_total += 1;
                    // Made durable on the entry, so a late attach wears the troubled mark.
                    entry.faulted_since_arm = true;
                }
            }
        }
        inner.broadcast(&line);
    }
}

impl Reporter for BroadcastReporter {
    fn service_armed(&self, service: &str) {
        self.orphans.unmark(service);
        self.inner.service_armed(service);
        // A re-arm adopts the staged recipe, so clear `stale`. Here, not on the `"armed"`
        // fold, which a finished run also takes.
        if let Some(entry) = lock(&self.shared)
            .services
            .iter_mut()
            .find(|s| s.name == service)
        {
            entry.stale = false;
        }
        self.emit(
            service,
            Some("armed"),
            Event::ServiceArmed {
                service: service.to_owned(),
            },
        );
    }

    fn service_paused(&self, service: &str, paused: bool) {
        // A stop edge is held whole, from the status fold to the card drop, so the reload's
        // read of the running set sees it complete or not begun, never between leaving the
        // running set and `release`. A re-arm holds nothing: it only clears its name's mark.
        let _edge = paused.then(|| self.orphans.stop_edge());
        if !paused {
            self.orphans.unmark(service);
        }
        self.inner.service_paused(service, paused);
        // `rearm` emits this before `init` runs, so the resume mirror is `starting`; the
        // engine's post-`init` `service_armed` lands `armed`.
        let state = if paused { "stopped" } else { "starting" };
        self.emit(
            service,
            Some(state),
            Event::ServicePaused {
                service: service.to_owned(),
                paused,
            },
        );
        // A stopped orphan has nothing left to show, so its card and its status entry go
        // now. `release` is both test and act: only a removed-but-running name is stashed, so
        // every other `paused(true)` emitter takes the false branch. After `inner`, whose fold
        // has just written the status entry `stopped`, and after `emit`, whose husk-append
        // would re-create the card the drop prunes. A miss leaves a mark for a reload that has
        // read the running set but not installed its stash; the edge guard above is released
        // only after the drop.
        if paused && self.orphans.release(service) {
            drop_card(&self.shared, service, "orphan stopped");
        }
    }

    fn service_stopping(&self, service: &str) {
        self.inner.service_stopping(service);
        self.emit(
            service,
            Some("stopping"),
            Event::ServiceStopping {
                service: service.to_owned(),
            },
        );
    }

    fn restart_after_run(&self, service: &str) {
        // Lit here, before the reload's verdict reads it, and cleared by the re-arm: the
        // verdict's `stale` list names only the entries still marked.
        if let Some(entry) = lock(&self.shared)
            .services
            .iter_mut()
            .find(|s| s.name == service)
        {
            entry.stale = true;
        }
        self.inner.restart_after_run(service);
    }

    fn queue_waiting(&self, service: &str, queue: &str) {
        self.inner.queue_waiting(service, queue);
        // A wait is not a run: its own `queued` state, so `busy_ms` stays free of it.
        self.emit(
            service,
            Some("queued"),
            Event::ServiceQueued {
                service: service.to_owned(),
                queue: queue.to_owned(),
            },
        );
    }

    fn run_queue_waiting(&self, service: &str, queue: &str) {
        self.inner.run_queue_waiting(service, queue);
        // `queued` leaves `run_started_at` alone, so the run's clock runs on through the wait.
        self.emit(
            service,
            Some("queued"),
            Event::RunQueueWaiting {
                service: service.to_owned(),
                queue: queue.to_owned(),
            },
        );
    }

    fn run_queue_entered(&self, service: &str) {
        self.inner.run_queue_entered(service);
        // Back to `busy`, whose `or_insert_with` keeps the run's first start.
        self.emit(
            service,
            Some("busy"),
            Event::RunQueueEntered {
                service: service.to_owned(),
            },
        );
    }

    fn check_started(&self, service: &str) {
        self.inner.check_started(service);
        // Not a run either, folded as `queued` is, so a board read never enters `busy_ms`.
        self.emit(
            service,
            Some("checking"),
            Event::ServiceChecking {
                service: service.to_owned(),
            },
        );
    }

    fn check_finished(&self, service: &str) {
        self.inner.check_finished(service);
        // Back to `armed` only if the check is still what the service is doing: the close
        // lands after whatever the check started. Not via `service_armed`, whose re-arm hook
        // clears `stale`, which looking at a board says nothing about.
        self.emit_guarded(
            service,
            Some("checking"),
            Some("armed"),
            Event::ServiceCheckDone {
                service: service.to_owned(),
            },
        );
    }

    fn run_started(&self, service: &str) {
        self.inner.run_started(service);
        self.emit(
            service,
            Some("busy"),
            Event::RunStarted {
                service: service.to_owned(),
            },
        );
    }

    fn step_entered(&self, service: &str, breadcrumb: &str) {
        self.inner.step_entered(service, breadcrumb);
        self.emit(
            service,
            None,
            Event::StepEntered {
                service: service.to_owned(),
                breadcrumb: breadcrumb.to_owned(),
            },
        );
    }

    fn run_ok(&self, service: &str, elapsed: Duration) {
        self.inner.run_ok(service, elapsed);
        self.emit(
            service,
            Some("armed"),
            Event::RunOk {
                service: service.to_owned(),
                elapsed_ms: elapsed.as_millis() as u64,
            },
        );
    }

    fn run_failed(&self, service: &str, reason: &str, elapsed: Duration) {
        self.inner.run_failed(service, reason, elapsed);
        self.emit(
            service,
            Some("armed"),
            Event::RunFailed {
                service: service.to_owned(),
                reason: reason.to_owned(),
                elapsed_ms: elapsed.as_millis() as u64,
            },
        );
    }

    /// The wire has no parked event: a parked run is no failure, so it goes out as the ok
    /// run it counts as, and the card idles without a failure.
    fn run_parked(&self, service: &str, elapsed: Duration) {
        self.inner.run_parked(service, elapsed);
        self.emit(
            service,
            Some("armed"),
            Event::RunOk {
                service: service.to_owned(),
                elapsed_ms: elapsed.as_millis() as u64,
            },
        );
    }

    /// The wire has no stopped event either: a run a stop cut while it waited is no failure,
    /// so it goes out as the ok run it counts as, and the card idles without a failure.
    fn run_stopped(&self, service: &str, elapsed: Duration) {
        self.inner.run_stopped(service, elapsed);
        self.emit(
            service,
            Some("armed"),
            Event::RunOk {
                service: service.to_owned(),
                elapsed_ms: elapsed.as_millis() as u64,
            },
        );
    }

    fn agent_finished(
        &self,
        service: &str,
        turns: Option<u32>,
        tokens: Option<u64>,
        cost: Option<f64>,
    ) {
        self.inner.agent_finished(service, turns, tokens, cost);
        self.emit(
            service,
            None,
            Event::AgentFinished {
                service: service.to_owned(),
                turns,
                tokens,
                cost,
            },
        );
    }

    fn service_error(&self, service: &str, reason: &str) {
        self.inner.service_error(service, reason);
        self.emit(
            service,
            None,
            Event::ServiceError {
                service: service.to_owned(),
                reason: reason.to_owned(),
            },
        );
    }

    fn service_crashed(&self, service: &str, reason: &str) {
        self.inner.service_crashed(service, reason);
        self.emit(
            service,
            Some("crashed"),
            Event::ServiceCrashed {
                service: service.to_owned(),
                reason: reason.to_owned(),
                poisoned: false,
            },
        );
    }

    fn service_abandoned(&self, service: &str, reason: &str) {
        self.inner.service_abandoned(service, reason);
        // The plain crash's state and event, with `poisoned: true`.
        self.emit(
            service,
            Some("crashed"),
            Event::ServiceCrashed {
                service: service.to_owned(),
                reason: reason.to_owned(),
                poisoned: true,
            },
        );
    }

    fn quit_requested(&self, service: &str) -> Result<(), String> {
        // Forward only: the drain announces itself once via `draining`.
        self.inner.quit_requested(service)
    }

    fn daemon_call(
        &self,
        service: &str,
        target: DaemonTarget<'_>,
        request: &DaemonRequest,
        stop: &StopToken,
    ) -> DaemonReply {
        self.inner.daemon_call(service, target, request, stop)
    }

    fn reload_requested(&self, service: &str) -> Result<(), String> {
        // Forward only: the verdicts reach clients via `broadcast_reload_result`.
        self.inner.reload_requested(service)
    }

    fn queue_capacity_requested(&self, service: &str, queue: &str, capacity: usize) {
        // Unlike the two above, broadcast: a capacity set from a config body must reach
        // every dashboard as a `+` does. Read back off the registry, where the clamp is.
        self.inner
            .queue_capacity_requested(service, queue, capacity);
        let lanes = lock(&self.shared).lanes.clone();
        if let Some(effective) = lanes.and_then(|lanes| lane_capacity(&lanes, queue)) {
            broadcast_lane(&self.shared, queue, effective);
        }
    }

    fn draining(&self) {
        self.inner.draining();
        // Stamped so a late attach seeds `Quitting`, and announced once.
        let line = framed(&Frame::Meta(Meta::Quitting));
        let mut inner = lock(&self.shared);
        inner.quitting_since = Some(Instant::now());
        inner.broadcast(&line);
    }

    fn service_next_run(&self, service: &str, remaining: Option<Duration>) {
        self.inner.service_next_run(service, remaining);
        // Store the deadline for a late attach's snapshot, and push the remaining live so an
        // attached client re-anchors each beat rather than decaying to `0s`.
        let next_ms = remaining.map(|d| d.as_millis() as u64);
        let line = framed(&Frame::Event(Event::ServiceNextRun {
            service: service.to_owned(),
            next_ms,
        }));
        let mut inner = lock(&self.shared);
        match remaining {
            Some(d) => {
                inner
                    .next_run_at
                    .insert(service.to_owned(), Instant::now() + d);
            }
            None => {
                inner.next_run_at.remove(service);
            }
        }
        inner.broadcast(&line);
    }
}

/// The process-global log-broadcast target, read deep in the build path by
/// [`tap_log_broadcast`]: `LogSink::write_line` carries no service, so the sink is minted
/// per service where the base is. Unset off the daemon path, so taps pass through.
static LOG_BROADCAST: OnceLock<Shared> = OnceLock::new();

/// Wraps `inner` in a [`BroadcastLogSink`] over the installed registry, or returns it
/// unchanged when none is installed.
pub(crate) fn tap_log_broadcast(service: &str, inner: Arc<dyn LogSink>) -> Arc<dyn LogSink> {
    match LOG_BROADCAST.get() {
        Some(shared) => Arc::new(BroadcastLogSink {
            service: service.to_owned(),
            inner,
            shared: Arc::clone(shared),
        }),
        None => inner,
    }
}

/// The broadcasting [`LogSink`]: forward to `inner` byte-for-byte, then fan each physical
/// line out as a [`Frame::Log`]. Unlike the reporter it retains every client: a dropped log
/// frame is fine, so the frame goes, not the client.
struct BroadcastLogSink {
    /// The service whose lines this sink tags.
    service: String,
    /// The base sink, handed the line byte-for-byte.
    inner: Arc<dyn LogSink>,
    /// The shared client + state registry.
    shared: Shared,
}

impl BroadcastLogSink {
    /// Frames one physical `chunk` as a [`Frame::Log`] (lossy-decoded, trailing newline
    /// trimmed, unsanitized: that is the client's) and offers it to every client.
    fn broadcast(&self, stream: LogStream, chunk: &[u8], node: Option<u64>) {
        let text = String::from_utf8_lossy(chunk);
        let trimmed = text.trim_end_matches('\n').trim_end_matches('\r');
        let line = framed(&Frame::Log(Log {
            service: self.service.clone(),
            stream,
            line: trimmed.to_owned(),
            node,
        }));
        lock(&self.shared).offer_run_output(&self.service, &line);
    }

    /// Forwards to the base sink, then fans each physical line out carrying `node`.
    fn fan_out(&self, stream: EngineLogStream, line: &[u8], node: Option<u64>) {
        self.inner.write_line(stream, line);
        // `split_inclusive`, as the other sinks split, so no frame holds a newline.
        let stream = match stream {
            EngineLogStream::Stdout => LogStream::Stdout,
            EngineLogStream::Stderr => LogStream::Stderr,
        };
        if line.is_empty() {
            self.broadcast(stream, b"", node);
            return;
        }
        for chunk in line.split_inclusive(|&b| b == b'\n') {
            self.broadcast(stream, chunk, node);
        }
    }
}

impl LogSink for BroadcastLogSink {
    fn write_line(&self, stream: EngineLogStream, line: &[u8]) {
        self.fan_out(stream, line, None);
    }

    fn write_line_tagged(&self, stream: EngineLogStream, line: &[u8], node: Option<u64>) {
        // The base sink, the `run.log` half, records the line node-blind.
        self.fan_out(stream, line, node);
    }
}

/// Wraps `inner` in a [`BroadcastTraceSink`] over the same registry the log tap uses, or
/// returns it unchanged when none is installed.
pub(crate) fn tap_trace_broadcast(service: &str, inner: Arc<dyn TraceSink>) -> Arc<dyn TraceSink> {
    match LOG_BROADCAST.get() {
        Some(shared) => Arc::new(BroadcastTraceSink {
            service: service.to_owned(),
            inner,
            shared: Arc::clone(shared),
        }),
        None => inner,
    }
}

/// The broadcasting [`TraceSink`]: forward to `inner` first (so `trace.jsonl` is
/// unchanged), then offer each event as a [`Frame::Trace`]. Lossy like the log sink: a busy
/// agent bursts nodes and the client's fold reconciles the loss.
struct BroadcastTraceSink {
    /// The service whose events this sink tags.
    service: String,
    /// The base on-disk sink, forwarded to first.
    inner: Arc<dyn TraceSink>,
    /// The shared client + state registry.
    shared: Shared,
}

impl TraceSink for BroadcastTraceSink {
    fn emit(&self, ev: EngineTraceEvent) {
        // The on-disk surface first; the wire fan-out is purely additive.
        self.inner.emit(ev.clone());
        // An agent's text and a step's failure are in `trace.jsonl` alone.
        let Some(event) = trace_event_to_wire(ev) else {
            return;
        };
        let line = framed(&Frame::Trace(Trace {
            service: self.service.clone(),
            event,
        }));
        lock(&self.shared).offer_run_output(&self.service, &line);
    }
}

/// The endpoint name an accept loop writes into its daemon-log lines.
const ENDPOINT_UDS: &str = "uds";
/// The TCP endpoint's counterpart to [`ENDPOINT_UDS`].
const ENDPOINT_TCP: &str = "tcp";

/// How long an accept loop must go without a transient error before a success writes its
/// `recovered` line. At the fd ceiling a loop flaps (one fd freed, one served, the next
/// failing), which without this wrote 40 lines a second under `ulimit -n 64`.
const ACCEPT_RECOVERY_QUIET: Duration = Duration::from_secs(1);

/// Whether an `accept` error ends the loop: only a gone listener, since losing the control
/// plane silently is worse than a 50ms retry. Reads the errno, because `ENOBUFS` shares its
/// `ErrorKind` with the fatal `EBADF`.
fn accept_is_fatal(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::EBADF | libc::EINVAL | libc::ENOTSOCK | libc::EOPNOTSUPP | libc::EFAULT)
    )
}

/// The accept loop: spawn a detached handler per connection, waking every `STOP_POLL` to
/// honour the stop flag. Every non-fatal error, `EMFILE` above all, backs off and keeps
/// accepting, since the pending connection waits in the backlog. Transient errors are
/// edge-logged, once per run and once on recovery.
fn accept_loop<L: AcceptStream>(
    listener: &L,
    auth: &AuthPolicy,
    shared: &Shared,
    control: &ControlSender,
    triggers: &Triggers,
    stop: &AtomicBool,
    endpoint: &'static str,
) {
    // `None` off the daemon path, so every write below is best-effort.
    let daemon = lock(shared).daemon_log.clone();
    // The edge trigger: the count gates the `deferred` line, the stamp decides a run ended.
    let mut deferred: u64 = 0;
    let mut last_deferral: Option<Instant> = None;
    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        match listener.accept_stream() {
            Ok(stream) => {
                // A single success mid-storm is the flap, not the recovery.
                if deferred > 0
                    && last_deferral.is_none_or(|at| at.elapsed() >= ACCEPT_RECOVERY_QUIET)
                {
                    if let Some(daemon) = &daemon {
                        daemon.accept(
                            endpoint,
                            "recovered",
                            Some(&format!("{deferred} accepts deferred")),
                        );
                    }
                    deferred = 0;
                    last_deferral = None;
                }
                let shared = Arc::clone(shared);
                let control = control.clone();
                let triggers = triggers.clone();
                let auth = auth.clone();
                if std::thread::Builder::new()
                    .name("afkd-host-conn".into())
                    // It may answer `validate` by loading a config, which needs more than
                    // a debug build's default stack at the nesting bound.
                    .stack_size(afkd_lang::parser::LOAD_STACK)
                    .spawn(move || handle_connection(stream, &auth, &shared, &control, &triggers))
                    .is_err()
                {
                    if let Some(daemon) = &daemon {
                        daemon.accept(endpoint, "dropped", Some("cannot spawn a handler thread"));
                    }
                }
            }
            // `WouldBlock` is not a stumble.
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(STOP_POLL),
            Err(e) if accept_is_fatal(&e) => {
                if let Some(daemon) = &daemon {
                    daemon.accept(endpoint, "stopped", Some(&e.to_string()));
                }
                return;
            }
            // Everything else, an errno-less error included, is transient.
            Err(e) => {
                if deferred == 0 {
                    if let Some(daemon) = &daemon {
                        daemon.accept(endpoint, "deferred", Some(&e.to_string()));
                    }
                }
                deferred += 1;
                last_deferral = Some(Instant::now());
                std::thread::sleep(STOP_POLL);
            }
        }
    }
}

/// Serves one client: handshakes, authenticates, registers and seeds atomically, then muxes its
/// commands into `control` until it disconnects.
fn handle_connection(
    stream: ControlStream,
    auth: &AuthPolicy,
    shared: &Shared,
    control: &ControlSender,
    triggers: &Triggers,
) {
    let Ok(mut write_half) = stream.try_clone() else {
        return;
    };
    // Only a TCP client is served the backfill: a local one reads the same run dirs itself.
    let remote = matches!(stream, ControlStream::Tcp(_));
    let mut reader = BufReader::new(stream);

    let daemon = lock(shared).daemon_log.clone();

    // Bound the handshake read so a silent peer cannot park this thread (slowloris);
    // cleared on success. The writer's cloned fd is not timed out.
    let _ = reader
        .get_ref()
        .set_read_timeout(Some(HANDSHAKE_READ_TIMEOUT));

    // 1. Handshake: anything but a matching `Hello` gets a `Reject` and the stream closes.
    //    The read is capped at `MAX_LINE`.
    let mut line = String::new();
    if reader
        .by_ref()
        .take(MAX_LINE as u64)
        .read_line(&mut line)
        .unwrap_or(0)
        == 0
    {
        return; // EOF, or the handshake timed out before a `Hello` arrived
    }
    let Ok(Handshake::Hello {
        proto: their_proto,
        password,
        oneshot,
    }) = proto::from_line::<Handshake>(line.trim_end())
    else {
        refuse(
            &mut write_half,
            daemon.as_deref(),
            "expected a hello handshake",
        );
        return;
    };
    if let Err(err) = proto::check_proto(their_proto) {
        refuse(&mut write_half, daemon.as_deref(), &err.to_string());
        return;
    }

    // 2. Authenticate. The local socket and an opted-out TCP endpoint ignore any carried
    //    password; otherwise TCP needs the secret, constant-time matched. A wrong password
    //    gets one generic refusal (no missing-vs-wrong oracle); an absent one a `Challenge`,
    //    so a client that dialled first can prompt and redial.
    let (auth_used, auth_label) = match &auth {
        AuthPolicy::LocalTrust => (Auth::None, "none"),
        AuthPolicy::Open => (Auth::Open, "open"),
        AuthPolicy::Password(expected) => match &password {
            None => {
                if let Some(daemon) = &daemon {
                    daemon.client(
                        None,
                        "challenged",
                        Some("this endpoint requires a password"),
                    );
                }
                // Not a refusal: the client has a password and has not been asked yet.
                let _ = afkd_wire::transport::write_frame(
                    &mut write_half,
                    &Handshake::Challenge {
                        proto: PROTO_VERSION,
                    },
                );
                return;
            }
            Some(sent) if ct_eq(sent.as_bytes(), expected.as_bytes()) => {
                (Auth::Password, "password")
            }
            Some(_) => {
                refuse(&mut write_half, daemon.as_deref(), "authentication failed");
                return;
            }
        },
    };
    // …and whether this connection may ask for a readiness pass, the one query that forks:
    // an endpoint declared public must not make the daemon spawn processes.
    let doctor_gated = matches!(auth_used, Auth::Open);

    // 3. Register and seed. Under the one lock, enqueue the `Snapshot` and register, so no
    //    event slips between them. Two queues, one writer: the seed queue (Welcome,
    //    Snapshot, a TCP backfill) drains fully before the live one, so backfill precedes
    //    live content even though the disk read happens after registration (the inverse
    //    order leaves a window where an event is on neither path). Seed sends block, so no
    //    backfill frame is lossy.
    let (seed_tx, seed_rx) = sync_channel::<Arc<str>>(CLIENT_QUEUE);
    let (tx, rx) = sync_channel::<Arc<str>>(CLIENT_QUEUE);
    std::thread::Builder::new()
        .name("afkd-host-write".into())
        .spawn(move || writer_loop(write_half, seed_rx, rx))
        .ok();

    let welcome = framed(&Handshake::Welcome {
        proto: PROTO_VERSION,
        // Test-only seam: e2e runs daemon and client from one binary, so this forces a
        // version skew it can observe.
        daemon: std::env::var("AFKD_DAEMON_VERSION")
            .unwrap_or_else(|_| env!("CARGO_PKG_VERSION").to_owned()),
        auth: auth_used,
    });
    if seed_tx.try_send(welcome).is_err() {
        return; // the writer already went away — abandon this connection
    }

    // A sender to this client alone, for the mux's own replies; cloned from the live
    // sender, since `seed_tx` drops once the seed is written.
    let reply_tx: SyncSender<Arc<str>>;
    // Each seeded service's name and busy bit, cloned out under the lock so the served
    // backfill never retakes it; the busy bit flags which log seams the client must arm.
    let backfill_targets: Vec<(String, bool)>;
    let run_bases: RunBases;
    let id = {
        let mut inner = lock(shared);
        // A one-shot client reads no dashboard: no snapshot (whose size no cap bounds), no
        // host-load seed, no `lanes_sent` reset (that exists for a client holding the
        // snapshot's table), and no backfill. It is registered below all the same, so the
        // live frames reach it.
        if oneshot {
            backfill_targets = Vec::new();
        } else {
            let now = Instant::now();
            let services: Vec<ServiceState> = inner
                .services
                .iter()
                .map(|s| {
                    let busy_ms = inner.run_started_at.get(&s.name).map_or(0, |start| {
                        now.saturating_duration_since(*start).as_millis() as u64
                    });
                    // Fresh from the stored deadline, so the countdown is current; a past one
                    // reads `0`.
                    let next_ms = inner
                        .next_run_at
                        .get(&s.name)
                        .map(|dl| dl.saturating_duration_since(now).as_millis() as u64);
                    // Off the same `now`, one clock, so a late attach seeds busy and idle alike.
                    let last_activity_ms = inner
                        .last_activity_at
                        .get(&s.name)
                        .map(|at| now.saturating_duration_since(*at).as_millis() as u64);
                    // Off the same `now`, so a late attach anchors the badge at the transition.
                    let state_ms = inner
                        .state_entered_at
                        .get(&s.name)
                        .map(|at| now.saturating_duration_since(*at).as_millis() as u64);
                    let mut state = ServiceState {
                        busy_ms,
                        next_ms,
                        last_activity_ms,
                        state_ms,
                        ..s.clone()
                    };
                    // On the way out, so a client attaching after a `+` seeds the runtime number.
                    stamp_capacity(inner.lanes.as_ref(), &mut state);
                    state
                })
                .collect();
            // The `Meta::Quitting` broadcast is transient, so a late attacher reads the drain
            // here, as an age off the same `now`.
            let quitting_ms = inner
                .quitting_since
                .map(|at| now.saturating_duration_since(at).as_millis() as u64);
            // A duration on the daemon's own clock, the same `now`.
            let uptime_ms = now.saturating_duration_since(inner.started_at).as_millis() as u64;
            let view = inner.view_state.clone();
            // Under the host lock, as every lanes broadcast is, so no broadcast this client sees
            // can carry an older table. A reading the last broadcast did not carry is caught
            // mid-change, so the next tick re-sends the table rather than let it outlive the
            // change.
            let lanes = inner.lanes.as_deref().map(lane_states);
            if inner.lanes_sent != lanes {
                inner.lanes_sent = None;
            }
            // Cloned before `services` moves into the frame.
            backfill_targets = services
                .iter()
                .map(|s| (s.name.clone(), s.busy_ms != 0))
                .collect();
            let snapshot = framed(&Frame::Meta(Meta::Snapshot {
                services,
                quitting_ms,
                uptime_ms,
                view,
                lanes,
            }));
            if seed_tx.try_send(snapshot).is_err() {
                return; // the writer already went away — do not register
            }
            // After the snapshot, which `classify_snapshot` requires next after `Welcome`. A
            // failed send is not fatal: the next second's broadcast covers it.
            if let Some(load) = &inner.host_load {
                let _ = seed_tx.try_send(Arc::clone(load));
            }
        }
        run_bases = inner.run_bases.clone();
        let id = inner.next_id;
        inner.next_id += 1;
        // A refusal or an answer must reach this client and no other.
        reply_tx = tx.clone();
        inner.clients.push(Client { id, tx });
        id
    };
    if let Some(daemon) = &daemon {
        daemon.client(Some(id), "attached", Some(auth_label));
    }

    // 3b. Serve a TCP client its run-tree backfill: outside the registry lock, so disk I/O
    //     never back-pressures the fan-out, and after registration, so a racing event is
    //     queued live, a duplicate `TraceTree::open` folds once. The send blocks, since a
    //     dropped ancestor would orphan its live children; a client that never reads parks
    //     only its own thread until keepalive faults the socket.
    if remote && !oneshot {
        for line in served_backfill_lines(&run_bases, &backfill_targets) {
            if seed_tx.send(line).is_err() {
                break;
            }
        }
    }
    // Dropping the seed sender lets the writer move on to the live queue.
    drop(seed_tx);

    // An idle attached client is legitimately silent; the `MAX_LINE` cap stays.
    let _ = reader.get_ref().set_read_timeout(None);

    // 4. Mux loop: `reload`, `quit` and lane capacity are handled here; every other command maps
    //    to a `ServiceControl` funnelled into the shared receiver; anything else is
    //    ignored. Each operator verb's ack waits hang off this connection's stop token.
    let conn_stop = StopToken::new();
    loop {
        let mut line = String::new();
        match reader.by_ref().take(MAX_LINE as u64).read_line(&mut line) {
            // EOF: the client disconnected, or the read failed.
            Ok(0) | Err(_) => break,
            Ok(_) => match proto::from_line::<Frame>(line.trim_end()) {
                Ok(Frame::Command(command)) => {
                    // An operator verb on a one-shot connection is logged per copy it
                    // dispatches, and not at all for a name the daemon does not have, by
                    // `serve_family_control`.
                    let family_verb = oneshot && ControlVerb::of(&command).is_some();
                    // An unrecognised tag is not logged: nothing was acted on.
                    if let Some(daemon) = daemon.as_ref().filter(|_| !family_verb) {
                        if let Some(label) = command_label(&command) {
                            daemon.control(id, &label);
                        }
                    }
                    match command {
                        Command::Unknown => {}
                        // The read-only queries come before the drain guard: it exists so a
                        // mutating command is not silently dropped, and "what is it doing?"
                        // is exactly the question asked of a daemon winding down.
                        Command::Status => {
                            let _ = reply_tx.try_send(status_answer(shared));
                        }
                        Command::Runs { service } => {
                            let _ = reply_tx.try_send(runs_answer(shared, service.as_deref()));
                        }
                        // `Doctor` mutates nothing, but executes: `doctor_gated` and the
                        // single-flight guard bound it.
                        Command::Doctor => {
                            let _ = reply_tx.try_send(doctor_answer(shared, doctor_gated));
                        }
                        // `Validate` applies nothing and spawns nothing, so no gate is needed.
                        Command::Validate => {
                            let _ = reply_tx.try_send(validate_answer(shared));
                        }
                        // Served during a quit too, where it changes nothing: the drain
                        // is already under way, and the answer is its `Quitting`.
                        // A quit already under way broadcasts nothing more, so the asker is
                        // told alone: a script's quit call reads its answer off this.
                        Command::Quit => {
                            let draining = lock(shared).quitting_since.is_some();
                            if draining {
                                let _ = reply_tx.try_send(framed(&Frame::Meta(Meta::Quitting)));
                            }
                            (triggers.quit)();
                        }
                        // The lane table to the asker alone, so `afk queue` reads it
                        // without the snapshot. A daemon with no registry has none to give.
                        Command::Lanes => {
                            let lanes = lock(shared).lanes.clone();
                            let answer = match lanes {
                                Some(lanes) => framed(&Frame::Meta(Meta::Lanes {
                                    lanes: lane_states(&lanes),
                                })),
                                None => {
                                    error_answer("this daemon does not report queue capacities")
                                }
                            };
                            let _ = reply_tx.try_send(answer);
                        }
                        // A one-shot client's verb is resolved here, off the registry, rather
                        // than off a snapshot it would have to read first.
                        other if family_verb => {
                            if let Some((verb, operand)) = ControlVerb::of(&other) {
                                serve_family_control(
                                    verb,
                                    operand,
                                    &FamilyClient {
                                        id,
                                        daemon: daemon.as_deref(),
                                        reply_tx: &reply_tx,
                                        conn_stop: &conn_stop,
                                    },
                                    shared,
                                    control,
                                );
                            }
                        }
                        // A draining daemon refuses `reload` (the restart reads the config
                        // anyway), with a reason. The operator verbs and lane capacity are
                        // served per service by the quit.
                        Command::Reload if lock(shared).quitting_since.is_some() => {
                            let _ = reply_tx.try_send(error_answer(DRAINING_REFUSAL));
                        }
                        Command::Reload => (triggers.reload)(),
                        // Applied straight to the live registry, like `reload` not a
                        // `ServiceControl`, and served during a quit. The effective capacity
                        // is broadcast; an unknown lane is refused to the asker alone.
                        Command::QueueCapacity { queue, capacity } => {
                            // Cloned out so the slot's lock is never taken under the
                            // registry's.
                            let lanes = lock(shared).lanes.clone();
                            let effective =
                                lanes.and_then(|l| set_lane_capacity(&l, &queue, capacity));
                            match effective {
                                Some(effective) => {
                                    broadcast_lane(shared, &queue, effective);
                                    // Cloned out, so the hook runs outside the registry's lock.
                                    let set = lock(shared).lane_set.get().cloned();
                                    if let Some(set) = set {
                                        set();
                                    }
                                }
                                None => {
                                    let _ = reply_tx.try_send(error_answer(format!(
                                        "Queue {queue} does not exist"
                                    )));
                                }
                            }
                        }
                        // Await the outcome, so a `NoOp`, which emits no event, is reported
                        // back to this client.
                        other => {
                            if let Some((service, control_command)) = to_service_control(other) {
                                spawn_ack_watch(
                                    control_command,
                                    service,
                                    control,
                                    &conn_stop,
                                    reply_tx.clone(),
                                );
                            }
                        }
                    }
                }
                // Client view state, not a verb: stored while draining too, and never
                // recorded to the daemon log, which stays a log of controls.
                Ok(Frame::View(view)) => lock(shared).view_state = Some(view),
                // Everything else, and a malformed line, is ignored.
                Ok(_) | Err(_) => {}
            },
        }
    }

    // Stop first, so an ack thread parked on a slow command exits rather than outliving
    // the client. Dropping its `tx` ends the writer thread.
    conn_stop.stop();
    lock(shared).clients.retain(|c| c.id != id);
    if let Some(daemon) = &daemon {
        daemon.client(Some(id), "detached", None);
    }
}

/// Drains a client's line queues to its socket on its own thread: `seed_rx` to completion,
/// then `live_rx`. Draining in sequence rather than selecting is what puts backfill before
/// live content on the wire.
fn writer_loop(
    mut socket: ControlStream,
    seed_rx: std::sync::mpsc::Receiver<Arc<str>>,
    live_rx: std::sync::mpsc::Receiver<Arc<str>>,
) {
    for line in seed_rx.into_iter().chain(live_rx) {
        if socket.write_all(line.as_bytes()).is_err() || socket.flush().is_err() {
            break;
        }
    }
}

/// Refuses a connection: records it in the daemon log, then writes a `Reject`, best-effort.
fn refuse(stream: &mut ControlStream, daemon: Option<&DaemonLog>, message: &str) {
    if let Some(daemon) = daemon {
        daemon.client(None, "refused", Some(message));
    }
    let _ = afkd_wire::transport::write_frame(
        stream,
        &Handshake::Reject {
            proto: PROTO_VERSION,
            message: message.to_owned(),
        },
    );
}

/// A framed [`Meta::Error`] carrying `message`.
fn error_answer(message: impl Into<String>) -> Arc<str> {
    framed(&Frame::Meta(Meta::Error {
        message: message.into(),
    }))
}

/// Frames a served query's `meta`, refusing (never truncating) a framed line over
/// [`MAX_LINE`]; the message names the document's own size, the number an operator can act
/// on.
fn document_answer(meta: Meta, document: usize, what: &str) -> Arc<str> {
    let line = framed(&Frame::Meta(meta));
    if line.len() > MAX_LINE {
        return error_answer(format!(
            "the {what} is {document} bytes, over the wire's {MAX_LINE}-byte frame limit"
        ));
    }
    line
}

/// The answer to one [`Command::Status`] query: the daemon's status document, stamped with
/// its wall clock so every age is computed in this machine's clock domain. A `Meta::Error`
/// for no status handle or an over-cap document (past ~150 services). Serialized outside
/// the registry lock.
fn status_answer(shared: &Shared) -> Arc<str> {
    let Some(handle) = lock(shared).status.clone() else {
        return error_answer("this daemon has no status snapshot");
    };
    let json = handle.compact_json();
    let document = json.len();
    let status = Meta::Status {
        json,
        now_ms: afkd_wire::status::now_ms(),
    };
    document_answer(status, document, "status document")
}

/// The answer to one [`Command::Runs`] query: the newest
/// [`RUNS_LIMIT`](afkd_wire::runs::RUNS_LIMIT) runs per service off this daemon's own runs, kept
/// and in flight, stamped with its wall clock. Refusals carry
/// [`RunsError`](afkd_wire::runs::RunsError)'s sentence, or the size of an over-cap listing. The
/// disk walk runs outside the registry lock.
fn runs_answer(shared: &Shared, service: Option<&str>) -> Arc<str> {
    let run_bases = lock(shared).run_bases.clone();
    let rows = match afkd_wire::runs::collect(&run_bases, service, afkd_wire::runs::RUNS_LIMIT) {
        Ok(rows) => rows,
        Err(err) => return error_answer(err.to_string()),
    };
    let json = afkd_wire::runs::to_document(&rows);
    let document = json.len();
    let runs = Meta::Runs {
        json,
        now_ms: afkd_wire::status::now_ms(),
    };
    document_answer(runs, document, "run listing")
}

/// How long the daemon gives its own readiness pass. Each probe is already bounded; this
/// catches a pass whose probes are all wedged, and sits under the client's `ANSWER_WAIT`
/// so a slow daemon reads as "could not finish", never as silence.
const DOCTOR_DEADLINE: Duration = Duration::from_secs(20);

/// The answer to one [`Command::Doctor`] query: the readiness pass on this daemon's host,
/// against its config. The one query that executes, so it refuses in turn: a `gated`
/// ([`Auth::Open`]) connection, before any work, since a public endpoint must not make the
/// daemon fork; a host with no config path; a pass already in flight (immediate, not
/// queued); and, in [`pass_answer`], the deadline. The pass runs on its own thread, which
/// clears the guard before it sends the answer, and an RAII drop clears it even on panic;
/// blocking this reader thread is safe, since every connection has its own reader and writer.
fn doctor_answer(shared: &Shared, gated: bool) -> Arc<str> {
    if gated {
        return error_answer(
            "this endpoint is unauthenticated (`password nil`), so it does not run \
             readiness passes - gate it with a `bind { password }`",
        );
    }
    let (config_path, plugins, running, ceilings) = {
        let inner = lock(shared);
        (
            inner.config_path.clone(),
            inner.plugins_root.clone(),
            Arc::clone(&inner.doctor_running),
            Arc::clone(&inner.memory_ceilings),
        )
    };
    let Some(path) = config_path else {
        return error_answer("this daemon has no config to check");
    };
    if running
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return error_answer("a readiness pass is already running on this daemon");
    }
    let (tx, rx) = sync_channel(1);
    let clear = Arc::clone(&running);
    let spawned = std::thread::Builder::new()
        .name("afkd-doctor-pass".into())
        // A pass loads the config, which needs more than a debug build's default stack at
        // the nesting bound.
        .stack_size(afkd_lang::parser::LOAD_STACK)
        .spawn(move || {
            finish_pass(
                ClearOnDrop(clear),
                // Discovery runs on this thread, so a remote and a local `doctor` see the
                // same registry; a broken manifest is the answer.
                || {
                    // Whether this machine is joined to afkd.sh, as the daemon reads it: the
                    // services of `on` run only where it is.
                    let joined =
                        afkd_wire::cloud::read().is_ok_and(|membership| membership.is_some());
                    crate::ProviderRegistry::from_root_strict(&plugins)
                        .and_then(|providers| crate::doctor(&path, &providers, &ceilings, joined))
                },
                // The receiver may already have given up on the deadline, so the send is
                // best-effort.
                |answer| {
                    let _ = tx.send(answer);
                },
            );
        });
    if spawned.is_err() {
        // No thread means no RAII clear, so release the guard here.
        running.store(false, Ordering::SeqCst);
        return error_answer("this daemon could not start a readiness pass");
    }
    pass_answer(rx.recv_timeout(DOCTOR_DEADLINE))
}

/// Runs one readiness pass on its thread's behalf: computes the answer, releases the
/// single-flight guard, then hands the answer to `deliver`. The guard goes first, so a query
/// the reader serves right after this answer finds no pass in flight; it is owned here, so a
/// `pass` that panics still releases it as it unwinds.
fn finish_pass<T>(guard: ClearOnDrop, pass: impl FnOnce() -> T, deliver: impl FnOnce(T)) {
    let answer = pass();
    drop(guard);
    deliver(answer);
}

/// Clears the single-flight guard when it is dropped: by [`finish_pass`] before the answer is
/// handed on, or as the pass's thread unwinds, so a probe that panics past `catch_unwind`
/// still releases it.
struct ClearOnDrop(Arc<AtomicBool>);

impl Drop for ClearOnDrop {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// The pure half of [`doctor_answer`]: a report frames; a config fault carries the config's
/// own sentence, since the file is re-read; a deadline names itself, and the orphaned pass
/// keeps refusing concurrent queries until it finishes.
fn pass_answer(
    outcome: Result<
        Result<crate::ReadinessReport, afkd_lang::ConfigError>,
        std::sync::mpsc::RecvTimeoutError,
    >,
) -> Arc<str> {
    match outcome {
        Ok(Ok(report)) => report_answer(&report),
        Ok(Err(err)) => error_answer(err.to_string()),
        Err(_) => error_answer(format!(
            "the readiness pass did not finish within {}s",
            DOCTOR_DEADLINE.as_secs()
        )),
    }
}

/// Frames one finished [`ReadinessReport`](crate::ReadinessReport) as [`Meta::Doctor`],
/// refusing an over-cap one. `pub(crate)` so the parity assertion drives the real framing.
pub(crate) fn report_answer(report: &crate::ReadinessReport) -> Arc<str> {
    let json = afkd_wire::doctor::to_document(report);
    let document = json.len();
    document_answer(Meta::Doctor { json }, document, "readiness report")
}

/// The answer to one [`Command::Validate`] query: the findings card for the config this
/// daemon loaded, re-read now under the plugins its root holds now. It applies and spawns
/// nothing, so it needs no gate, guard or deadline; a host with no config path refuses. The
/// walk runs outside the lock.
fn validate_answer(shared: &Shared) -> Arc<str> {
    let (config_path, plugins) = {
        let inner = lock(shared);
        (inner.config_path.clone(), inner.plugins_root.clone())
    };
    let Some(path) = config_path else {
        return error_answer("this daemon has no config to check");
    };
    // The same surface the CLI's local arm calls, so a remote card cannot carry
    // different rows.
    let (report, _providers) = crate::validate_from_root(
        &path,
        &plugins,
        afkd_plugin_host::configload::Reading::Daemon,
    );
    card_answer(&afkd_wire::card::validate_card(
        &path.display().to_string(),
        &report,
    ))
}

/// Frames one composed [`ValidateCard`](afkd_wire::card::ValidateCard) as [`Meta::Validate`],
/// refusing an over-cap one. `pub(crate)` so the parity assertion drives the real framing.
pub(crate) fn card_answer(card: &afkd_wire::card::ValidateCard) -> Arc<str> {
    let json = afkd_wire::card::to_document(card);
    let document = json.len();
    document_answer(Meta::Validate { json }, document, "findings card")
}

/// A stable label for a control [`Command`], for the daemon log. `None` for `Unknown` and
/// the read-only queries: nothing was acted on, and the attach is already on record.
fn command_label(command: &Command) -> Option<String> {
    Some(match command {
        Command::Start { service } => format!("start {service}"),
        Command::Stop { service } => format!("stop {service}"),
        Command::Restart { service } => format!("restart {service}"),
        Command::Run { service } => format!("run {service}"),
        Command::Abandon { service } => format!("abandon {service}"),
        Command::Reload => "reload".to_owned(),
        Command::Quit => "quit".to_owned(),
        // On the transcript, since the change lives only in memory: the line that widened a
        // lane is its only explanation the next morning.
        Command::QueueCapacity { queue, capacity } => queue_capacity_label(queue, *capacity),
        Command::Status
        | Command::Runs { .. }
        | Command::Doctor
        | Command::Validate
        | Command::Lanes
        | Command::Unknown => return None,
    })
}

/// The transcript wording for a lane's new capacity, shared by `+`/`-` and an
/// `afkd_queue` step, so the change reads the same whoever made it.
pub(crate) fn queue_capacity_label(queue: &str, capacity: u32) -> String {
    format!("queue {queue} capacity {capacity}")
}

/// Maps an inbound wire [`Command`] to the engine's [`ServiceControl`] and the service it
/// names; `Start` carries no recipe. Every verb mapped is awaited, `run` and `abandon`
/// included: a scripted client reads its whole verdict off this connection, so a declined
/// verb that sent nothing would read as a timeout. The cross-verb revert that risks on a
/// dashboard already exists for the edge-minting verbs and is transient. A joined machine maps
/// its server's start, stop and restart through it too (`headless`'s `MachineSide::control`), so
/// a call does what the verb does on this socket.
pub(crate) fn to_service_control(command: Command) -> Option<(String, ServiceControl)> {
    Some(match command {
        Command::Start { service } => (
            service.clone(),
            ServiceControl::Start {
                name: service,
                recipe: None,
            },
        ),
        Command::Stop { service } => (service.clone(), ServiceControl::Stop(service)),
        Command::Restart { service } => {
            (service.clone(), ServiceControl::Restart { name: service })
        }
        Command::Run { service } => (service.clone(), ServiceControl::Run { name: service }),
        Command::Abandon { service } => (service.clone(), ServiceControl::Force(service)),
        // Intercepted by the mux before this maps; the arms keep the match total.
        Command::Reload
        | Command::Quit
        | Command::Status
        | Command::Runs { .. }
        | Command::Doctor
        | Command::Validate
        | Command::Lanes
        | Command::QueueCapacity { .. }
        | Command::Unknown => return None,
    })
}

/// The sentence a quitting daemon refuses a command with, on every wire surface.
const DRAINING_REFUSAL: &str = "The daemon is shutting down";

/// The one-shot connection a family verb is answered on.
struct FamilyClient<'a> {
    /// Its id in the daemon log.
    id: u64,
    /// The daemon log, when the daemon keeps one.
    daemon: Option<&'a DaemonLog>,
    /// A sender to this client alone.
    reply_tx: &'a SyncSender<Arc<str>>,
    /// The connection's stop token, which its ack waits hang off.
    conn_stop: &'a StopToken,
}

/// Serves one operator verb a one-shot client sent: resolves `operand` to its live copies
/// (the base name and every `.N` copy, by `instance_family` over the registry), answers the
/// asker [`Meta::UnknownService`] or [`Meta::ControlTaken`], then dispatches the verb to each
/// copy, the ones already in the asked state included, as a dashboard's per-card commands do.
///
/// The answer is queued under the same lock the copies are read under, so it precedes every
/// frame the dispatch causes and describes the states the verb acts on. A dashboard
/// connection never comes here: it keeps its per-card [`Meta::ControlNoOp`] protocol.
fn serve_family_control(
    verb: ControlVerb,
    operand: &str,
    client: &FamilyClient<'_>,
    shared: &Shared,
    control: &ControlSender,
) {
    let (queued, copies) = {
        let inner = lock(shared);
        let family =
            afkd_lang::instance_family(operand, inner.services.iter().map(|s| s.name.as_str()));
        let copies: Vec<ControlCopy> = family
            .iter()
            .filter_map(|name| {
                let entry = inner.services.iter().find(|s| &s.name == name)?;
                Some(ControlCopy {
                    name: name.clone(),
                    state: entry.state.clone(),
                    poisoned: entry.poisoned,
                    orphan: entry.orphan,
                    already: verb.already_in(&entry.state),
                })
            })
            .collect();
        let answer = if copies.is_empty() {
            Meta::UnknownService {
                service: operand.to_owned(),
            }
        } else {
            Meta::ControlTaken {
                service: operand.to_owned(),
                copies: copies.clone(),
            }
        };
        let queued = client
            .reply_tx
            .try_send(framed(&Frame::Meta(answer)))
            .is_ok();
        (queued, copies)
    };
    // An unqueued answer means the client is gone or not reading: nothing is dispatched on
    // its behalf, since it could never read what came of it.
    if !queued {
        return;
    }
    for copy in copies {
        if let (Some(daemon), Some(label)) =
            (client.daemon, command_label(&verb.command(&copy.name)))
        {
            daemon.control(client.id, &label);
        }
        if let Some((service, command)) = to_service_control(verb.command(&copy.name)) {
            spawn_ack_watch(
                command,
                service,
                control,
                client.conn_stop,
                client.reply_tx.clone(),
            );
        }
    }
}

/// Sends one awaited command and watches its outcome on a detached thread, writing
/// `Meta::ControlNoOp` or `Meta::ControlRefused` back to the issuing client only, the one
/// that applied an optimistic badge. Off the mux thread, since a `Stop` parks until the
/// service joins. Always [`ControlScope::One`]: each copy is its own row in `afk top`, and
/// a one-shot client's family is resolved by [`serve_family_control`], which dispatches
/// every copy by name.
fn spawn_ack_watch(
    command: ServiceControl,
    service: String,
    control: &ControlSender,
    conn_stop: &StopToken,
    tx: SyncSender<Arc<str>>,
) {
    let (ack, waiter) = AckWaiter::pair(conn_stop);
    control.send_request(ControlRequest {
        command,
        ack: Some(ack),
        scope: ControlScope::One,
    });
    let stop = conn_stop.clone();
    std::thread::Builder::new()
        .name("afkd-host-ack".into())
        .spawn(move || {
            // Every other outcome settles the card through the event stream or says nothing.
            let meta = match waiter.wait(&SystemClock, &stop, Some(CONTROL_ACK_WAIT)) {
                LifecycleOutcome::NoOp => Meta::ControlNoOp { service },
                LifecycleOutcome::Refused => Meta::ControlRefused {
                    service,
                    message: DRAINING_REFUSAL.to_owned(),
                },
                _ => return,
            };
            let frame = framed(&Frame::Meta(meta));
            // A full queue drops the frame rather than back-pressuring.
            let _ = tx.try_send(frame);
        })
        .ok();
}

/// Drops `name`'s entry, dwell and last-emit stamps from the seed registry: the one prune
/// both drop paths run. The activity stamp goes too, since a pool index is reused.
/// `run_started_at`/`next_run_at` are already cleared by `emit`'s `"stopped"` arm.
fn prune_service(inner: &mut Inner, name: &str) {
    inner.services.retain(|s| s.name != name);
    inner.state_entered_at.remove(name);
    inner.last_activity_at.remove(name);
}

/// `fresh`, a reload-added or spawned service's seed, carrying over the run history the
/// replaced entry folded: the wholesale upsert would zero it. `tokens`/`cost`/`turns` keep
/// their reload reset, deliberately.
fn carry_run_history(entry: &ServiceState, fresh: ServiceState) -> ServiceState {
    ServiceState {
        runs_total: entry.runs_total,
        run_failures_total: entry.run_failures_total,
        run_time_total_ms: entry.run_time_total_ms,
        ok_run_time_total_ms: entry.ok_run_time_total_ms,
        ..fresh
    }
}

/// Pulls `service`'s entry from the status snapshot, then its card from every client and the
/// seed registry under one lock, and narrates the drop with `reason`. One path for the orphan
/// stop and the pool retire.
fn drop_card(shared: &Shared, service: &str, reason: &str) {
    // Remove the status entry first, outside the lock, since it rewrites the file: whoever has
    // seen the drop finds the service gone from `afk status` too.
    let status = lock(shared).status.clone();
    if let Some(status) = status {
        status.remove_service(service);
    }
    let line = framed(&Frame::Meta(Meta::Dropped {
        service: service.to_owned(),
    }));
    let daemon = {
        let mut inner = lock(shared);
        prune_service(&mut inner, service);
        inner.broadcast(&line);
        inner.daemon_log.clone()
    };
    if let Some(daemon) = daemon {
        daemon.service(service, "dropped", Some(reason));
    }
}

/// Fans one lane's effective capacity out to every client: a free function so the mux, which
/// holds a `Shared`, reaches the same broadcaster.
fn broadcast_lane(shared: &Shared, queue: &str, capacity: u32) {
    let line = framed(&Frame::Meta(Meta::QueueCapacity {
        queue: queue.to_owned(),
        capacity,
    }));
    lock(shared).broadcast(&line);
}

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_engine::control::{control_channel, ControlRequest};
    use afkd_engine::log::RUN_LOG_FILE;
    use afkd_engine::logclock::StampTime;
    use afkd_engine::report::NoopReporter;
    use afkd_engine::testutil::RecordingSink;
    use afkd_engine::trace::{
        NodeKind as EngineNodeKind, NodeStatus as EngineNodeStatus, TraceNode as EngineTraceNode,
    };
    use afkd_wire::endpoint::resolve_target;
    use afkd_wire::proto::{BackfillLog, NodeKind, TraceEvent, TraceNode, TraceStamp};
    use afkd_wire::testutil::STOPPED_ORPHAN;
    use serde::Serialize;
    use std::net::TcpStream;
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc::Receiver;
    use std::time::Instant;

    /// A seed [`ServiceState`] for `name`: default metadata + the `stopped` coarse state.
    /// The one place the test hosts' seed
    /// entries are spelled; tests needing real metadata override the fields they care about
    /// through a `..service_state_seed(..)` spread.
    fn service_state_seed(name: &str) -> ServiceState {
        ServiceState {
            name: name.to_owned(),
            state: "stopped".to_owned(),
            trigger_label: String::new(),
            trigger_detail: String::new(),
            trigger_fields: Vec::new(),
            confined: false,
            busy_ms: 0,
            group: String::new(),
            description: String::new(),
            queue: String::new(),
            queue_priority: String::new(),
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
        }
    }

    /// The run corpus over `bases` in which each of `names` keeps every run, as `keep_runs
    /// Always` does: the boot seeds read all of their dirs.
    fn keeping_every_run(bases: RunBases, names: &[&str]) -> RunCorpus {
        RunCorpus {
            bases,
            keeps_every_run: names.iter().map(|name| (*name).to_owned()).collect(),
            tallies: HashMap::new(),
        }
    }

    /// A started host in a fresh tempdir, seeded with `seed`. Returns the host, its
    /// socket path, the control receiver client commands land on, and the tempdir
    /// (kept alive for the socket's lifetime).
    fn started(
        seed: &[&str],
    ) -> (
        SocketHost,
        PathBuf,
        Receiver<ControlRequest>,
        tempfile::TempDir,
    ) {
        started_with_runs(seed, RunBases::default())
    }

    /// [`started`] with explicit `run_bases` — the disk a served backfill would read.
    /// A UDS host is never served one, which is exactly what one of the tests below proves.
    /// Every seeded service keeps every run, so the boot seeds read all of its dirs.
    fn started_with_runs(
        seed: &[&str],
        run_bases: RunBases,
    ) -> (
        SocketHost,
        PathBuf,
        Receiver<ControlRequest>,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sock");
        let (sender, rx) = control_channel();
        let states: Vec<ServiceState> = seed.iter().map(|name| service_state_seed(name)).collect();
        // A no-op reload trigger: tests exercising the control mux do not observe reload;
        // the reload-routing test builds its host with a counting trigger of its own.
        let host = SocketHost::start(
            &path,
            &sender,
            &Triggers::inert(),
            &states,
            None,
            keeping_every_run(run_bases, seed),
            None,
        )
        .unwrap();
        (host, path, rx, dir)
    }

    /// A started host with a TCP endpoint bound on `127.0.0.1:0` (a free port) gated by
    /// `password`, seeded with `seed`. Returns the host, its resolved TCP address, the
    /// control receiver, and the tempdir (kept alive for the UDS socket).
    fn started_tcp(
        password: &str,
        seed: &[&str],
    ) -> (
        SocketHost,
        SocketAddr,
        Receiver<ControlRequest>,
        tempfile::TempDir,
    ) {
        started_tcp_auth(
            AuthPolicy::Password(Arc::from(password)),
            seed,
            RunBases::default(),
        )
    }

    /// [`started_tcp`] with the daemon's `runs_base` set — the disk a TCP attach's run-tree
    /// backfill is served from.
    fn started_tcp_runs(
        password: &str,
        seed: &[&str],
        runs_base: PathBuf,
    ) -> (
        SocketHost,
        SocketAddr,
        Receiver<ControlRequest>,
        tempfile::TempDir,
    ) {
        started_tcp_auth(
            AuthPolicy::Password(Arc::from(password)),
            seed,
            RunBases::kept(runs_base),
        )
    }

    /// The shared body of [`started_tcp`]/[`started_tcp_open`], parameterised on how the
    /// TCP endpoint authenticates. Every seeded service keeps every run.
    fn started_tcp_auth(
        auth: AuthPolicy,
        seed: &[&str],
        run_bases: RunBases,
    ) -> (
        SocketHost,
        SocketAddr,
        Receiver<ControlRequest>,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sock");
        let (sender, rx) = control_channel();
        let states: Vec<ServiceState> = seed.iter().map(|name| service_state_seed(name)).collect();
        let tcp = TcpEndpoint {
            listen: "127.0.0.1:0".parse().unwrap(),
            auth,
        };
        let host = SocketHost::start(
            &path,
            &sender,
            &Triggers::inert(),
            &states,
            Some(tcp),
            keeping_every_run(run_bases, seed),
            None,
        )
        .unwrap();
        let addr = host.tcp_addr().expect("the TCP endpoint bound");
        (host, addr, rx, dir)
    }

    /// A `BindSetting` whose block carries the given scalar entries (`listen`/`password`),
    /// each stamped with a source line — for the `parse_tcp_endpoint` unit tests. The
    /// bare-word `password none` sentinel is off; [`bind_block_open`] is its twin.
    fn bind_block(entries: &[(&str, &str, usize)]) -> BindSetting {
        use afkd_lang::{SettingsEntry, SettingsTree, SettingsValue};
        let entries = entries
            .iter()
            .map(|(key, value, line)| SettingsEntry {
                key: key.to_string(),
                line: *line,
                value: Some(SettingsValue::Scalar(value.to_string())),
                block: None,
            })
            .collect();
        BindSetting {
            settings: SettingsTree::from_entries(entries),
            password_none: false,
            line: 1,
        }
    }

    /// [`bind_block`] with the bare-word `password none` sentinel set — the shape the
    /// grammar produces for `bind { listen "…"; password none }`: the flag on, and **no**
    /// `password` entry in the tree at all.
    fn bind_block_open(entries: &[(&str, &str, usize)]) -> BindSetting {
        BindSetting {
            password_none: true,
            ..bind_block(entries)
        }
    }

    /// A hand-rolled test client speaking the part-B codec over either transport (UDS or
    /// TCP), so one client drives both accept loops.
    struct TestClient {
        reader: BufReader<ControlStream>,
        writer: ControlStream,
    }

    impl TestClient {
        /// Connects to the host's UDS socket, with a read timeout so a stuck test fails fast
        /// rather than hanging.
        fn connect(path: &Path) -> Self {
            Self::from_stream(ControlStream::Uds(UnixStream::connect(path).unwrap()))
        }

        /// Connects to the host's TCP endpoint (the port-0 bound address).
        fn connect_tcp(addr: SocketAddr) -> Self {
            Self::from_stream(ControlStream::Tcp(TcpStream::connect(addr).unwrap()))
        }

        /// Wraps a connected stream with a bounded read timeout and a cloned write half.
        fn from_stream(stream: ControlStream) -> Self {
            match &stream {
                ControlStream::Uds(s) => s.set_read_timeout(Some(Duration::from_secs(2))).unwrap(),
                ControlStream::Tcp(s) => s.set_read_timeout(Some(Duration::from_secs(2))).unwrap(),
            }
            let writer = stream.try_clone().unwrap();
            Self {
                reader: BufReader::new(stream),
                writer,
            }
        }

        /// Sends a `Hello` at `proto` with no password (the UDS / local-trust case).
        fn hello(&mut self, proto: u32) {
            self.send(&Handshake::Hello {
                proto,
                password: None,
                oneshot: false,
            });
        }

        /// Sends a one-shot `Hello`, as a CLI verb does: no snapshot follows the `Welcome`.
        fn hello_oneshot(&mut self) {
            self.send(&Handshake::Hello {
                proto: PROTO_VERSION,
                password: None,
                oneshot: true,
            });
        }

        /// Sends a `Hello` at `proto` carrying `password` (the TCP auth case).
        fn hello_with_password(&mut self, proto: u32, password: &str) {
            self.send(&Handshake::Hello {
                proto,
                password: Some(password.to_owned()),
                oneshot: false,
            });
        }

        /// Sends any serializable wire message as one JSONL line.
        fn send<T: Serialize>(&mut self, msg: &T) {
            self.writer
                .write_all(proto::to_line(msg).as_bytes())
                .unwrap();
            self.writer.write_all(b"\n").unwrap();
            self.writer.flush().unwrap();
        }

        /// Reads one line, or `None` on EOF / timeout.
        fn read_line(&mut self) -> Option<String> {
            let mut line = String::new();
            match self.reader.read_line(&mut line) {
                Ok(0) | Err(_) => None,
                Ok(_) => Some(line.trim_end().to_owned()),
            }
        }

        /// Decodes the next line as `T`.
        fn read<T: serde::de::DeserializeOwned>(&mut self) -> T {
            proto::from_line(&self.read_line().expect("a line")).unwrap()
        }

        /// Drives past the Welcome + Snapshot so the client is fully attached (reading
        /// the snapshot proves registration — it and the client push share the lock).
        fn attach(&mut self) {
            self.hello(PROTO_VERSION);
            let _welcome: Handshake = self.read();
            let snapshot: Frame = self.read();
            assert!(matches!(snapshot, Frame::Meta(Meta::Snapshot { .. })));
        }
    }

    /// Receives one control command within a bounded window.
    fn recv(rx: &Receiver<ControlRequest>) -> ServiceControl {
        rx.recv_timeout(Duration::from_secs(2)).unwrap().command
    }

    /// Spins until `cond` holds or a 2s deadline passes (then panics) — for the settles no
    /// blocking read of the test's own can witness (another peer's slot being reaped, a
    /// pushed view reaching `shared`, a post-detach log line). It **yields** rather than
    /// sleeps, so no test in this crate sequences on a timer; every condition it is used
    /// on is a single in-memory read except the daemon-log one, which re-reads the file.
    fn wait_until(mut cond: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if cond() {
                return;
            }
            std::thread::yield_now();
        }
        panic!("condition not met within the timeout");
    }

    /// The `(mask, name)` of every inotify event queued on `inotify`, in arrival order.
    fn queued_events(inotify: &std::os::fd::OwnedFd) -> Vec<(u32, String)> {
        use std::os::fd::AsRawFd;
        let mut events = Vec::new();
        let mut buf = vec![0_u8; 16 * 1024];
        loop {
            // SAFETY: `buf` is a live allocation of `buf.len()` bytes and the fd is open.
            let read =
                unsafe { libc::read(inotify.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            let Ok(len) = usize::try_from(read) else {
                break;
            };
            if len == 0 {
                break;
            }
            let header = size_of::<libc::inotify_event>();
            let mut at = 0;
            while at + header <= len {
                // SAFETY: the kernel wrote a whole `inotify_event` at `at`, inside `buf`; the
                // read is unaligned because events sit at arbitrary byte offsets.
                let event = unsafe {
                    buf.as_ptr()
                        .add(at)
                        .cast::<libc::inotify_event>()
                        .read_unaligned()
                };
                let name_at = at + header;
                let name_end = name_at + event.len as usize;
                let raw = &buf[name_at..name_end];
                let name = raw.split(|byte| *byte == 0).next().unwrap_or_default();
                events.push((event.mask, String::from_utf8_lossy(name).into_owned()));
                at = name_end;
            }
        }
        events
    }

    #[test]
    fn the_socket_is_0600_from_the_moment_its_name_appears() {
        // A mode changes only through chmod, and a chmod raises IN_ATTRIB on the parent's
        // watch for that name. So a name that arrives by create or move, gets no IN_ATTRIB
        // after, and ends 0600, was 0600 from the moment it could be seen.
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::ffi::OsStrExt;
        // SAFETY: `inotify_init1` takes only flags and touches no memory.
        let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        assert!(
            raw >= 0,
            "inotify_init1 failed: {}",
            io::Error::last_os_error()
        );
        // SAFETY: `raw` is a fresh descriptor nothing else owns.
        let inotify = unsafe { OwnedFd::from_raw_fd(raw) };
        let dir = tempfile::tempdir().unwrap();
        let watched = std::ffi::CString::new(dir.path().as_os_str().as_bytes()).unwrap();
        // SAFETY: the fd is open and `watched` is a NUL-terminated path that outlives the call.
        let watch = unsafe {
            libc::inotify_add_watch(
                inotify.as_raw_fd(),
                watched.as_ptr(),
                libc::IN_CREATE | libc::IN_MOVED_TO | libc::IN_ATTRIB,
            )
        };
        assert!(
            watch >= 0,
            "inotify_add_watch failed: {}",
            io::Error::last_os_error()
        );

        let path = dir.path().join("sock");
        let (sender, _rx) = control_channel();
        let host = SocketHost::start(
            &path,
            &sender,
            &Triggers::inert(),
            &[],
            None,
            RunCorpus::default(),
            None,
        )
        .unwrap();

        let events: Vec<u32> = queued_events(&inotify)
            .into_iter()
            .filter(|(_, name)| name == "sock")
            .map(|(mask, _)| mask)
            .collect();
        let first = events.first().expect("the name `sock` was seen");
        assert!(
            first & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0,
            "the name first arrived by create or move, not {first:#x}"
        );
        assert!(
            events.iter().all(|mask| mask & libc::IN_ATTRIB == 0),
            "no chmod touched the name once it was visible: {events:x?}"
        );
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "the socket ends owner-only");
        drop(host);
    }

    #[test]
    fn the_socket_binds_0600_over_a_stale_file_and_unlinks_on_drop() {
        // A crashed daemon leaves its socket path behind: the socket is renamed into place
        // over the stale file and arrives owner-only, and a clean shutdown unlinks it.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sock");
        fs::write(&path, b"stale").unwrap();
        let (sender, _rx) = control_channel();
        let host = SocketHost::start(
            &path,
            &sender,
            &Triggers::inert(),
            &[],
            None,
            RunCorpus::default(),
            None,
        )
        .unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o777,
            0o600,
            "the stale file was re-bound as a 0600 socket"
        );
        assert!(
            !dir.path().join(".s").exists(),
            "no staging directory is left beside the socket"
        );
        drop(host);
        assert!(!path.exists(), "a clean shutdown unlinks the socket");
    }

    #[test]
    fn a_failed_rename_leaves_no_staging_directory() {
        // `sock` is a directory, so the bind in the staging directory succeeds and the rename
        // onto `sock` fails; the staging directory and its socket must not outlive the error.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sock");
        fs::create_dir(&path).unwrap();
        fs::write(path.join("keep"), b"kept").unwrap();
        let (sender, _rx) = control_channel();
        let started = SocketHost::start(
            &path,
            &sender,
            &Triggers::inert(),
            &[],
            None,
            RunCorpus::default(),
            None,
        );
        assert!(
            started.is_err(),
            "a directory at the socket path is an error"
        );
        assert!(
            !dir.path().join(".s").exists(),
            "the failed start removed its staging directory"
        );
        assert!(path.is_dir(), "the `sock` directory is still a directory");
        assert_eq!(
            fs::read(path.join("keep")).unwrap(),
            b"kept",
            "the `sock` directory's contents are untouched"
        );
    }

    #[test]
    fn a_control_socket_path_too_long_for_an_address_is_an_error_naming_it() {
        // `<parent>/sock` of `total` bytes, its parent padded by nested directories.
        fn parent_for(root: &Path, total: usize) -> PathBuf {
            let mut parent = root.to_path_buf();
            // `/sock` is five bytes; each pad is `/` plus its name, at most 51 bytes so the
            // last one never leaves a lone byte no name can fill.
            loop {
                let missing = total - "/sock".len() - parent.as_os_str().len();
                if missing == 0 {
                    break;
                }
                let step = if missing > 52 { 51 } else { missing };
                parent.push("p".repeat(step - 1));
            }
            fs::create_dir_all(&parent).unwrap();
            parent
        }
        let (sender, _rx) = control_channel();
        let start = |path: &Path| {
            SocketHost::start(
                path,
                &sender,
                &Triggers::inert(),
                &[],
                None,
                RunCorpus::default(),
                None,
            )
        };

        let long = tempfile::tempdir().unwrap();
        let parent = parent_for(long.path(), 108);
        let path = parent.join("sock");
        assert_eq!(path.as_os_str().len(), 108, "the path is one byte too long");
        let err = start(&path).err().expect("a too-long path is refused");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
        let message = err.to_string();
        assert!(
            message.contains(&path.display().to_string())
                && message.contains("longer than a socket address holds"),
            "the error names the control socket's path: {message}"
        );
        assert!(
            !parent.join(".s").exists(),
            "nothing was created before the check"
        );

        let exact = tempfile::tempdir().unwrap();
        let parent = parent_for(exact.path(), 107);
        let path = parent.join("sock");
        assert_eq!(path.as_os_str().len(), 107, "the path fills the address");
        let host = start(&path).expect("a 107-byte path binds, as it did before staging");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600,
            "the socket at the longest path is owner-only"
        );
        drop(host);
    }

    #[test]
    fn the_handshake_answers_per_transport_and_auth() {
        // The handshake table, one row per (transport, proto, carried password). The UDS is
        // the local trust boundary: a matching client is welcomed `auth: none` whatever it
        // carries, so a co-hosted TCP endpoint never changes its posture; only a proto skew
        // is refused. A gated TCP endpoint (bound on `127.0.0.1:0`, a concrete port) welcomes
        // the right password `auth: password`, refuses a wrong one, and *challenges* a
        // password-less dial — the client dialled first to learn whether the endpoint is
        // gated at all, and can now prompt; the wrong-password path keeps the generic
        // `Reject`, so the pair is no missing-vs-wrong oracle for the secret. An endpoint
        // whose `bind` opted out welcomes everyone `auth: open` — deliberately not `none`, so
        // a client can tell it from the UDS — and ignores a carried secret rather than
        // comparing it. A welcome is followed by the snapshot; anything else by EOF.
        #[derive(Debug, PartialEq)]
        enum Reply {
            Welcome(Auth),
            Reject,
            Challenge,
        }
        enum Via {
            Uds,
            Gated,
            Open,
        }
        let (gated, gated_addr, _gated_rx, gated_dir) = started_tcp("hunter2", &["web"]);
        assert_eq!(gated_addr.ip().to_string(), "127.0.0.1");
        assert_ne!(
            gated_addr.port(),
            0,
            "port 0 resolved to a concrete bound port"
        );
        let (open, open_addr, _open_rx, _open_dir) =
            started_tcp_auth(AuthPolicy::Open, &["web"], RunBases::default());
        for (via, proto, password, want) in [
            (Via::Uds, PROTO_VERSION, None, Reply::Welcome(Auth::None)),
            (Via::Uds, PROTO_VERSION + 1, None, Reply::Reject),
            (
                Via::Uds,
                PROTO_VERSION,
                Some("irrelevant"),
                Reply::Welcome(Auth::None),
            ),
            (
                Via::Gated,
                PROTO_VERSION,
                Some("hunter2"),
                Reply::Welcome(Auth::Password),
            ),
            (Via::Gated, PROTO_VERSION, Some("wrong"), Reply::Reject),
            (Via::Gated, PROTO_VERSION, None, Reply::Challenge),
            (Via::Open, PROTO_VERSION, None, Reply::Welcome(Auth::Open)),
            (
                Via::Open,
                PROTO_VERSION,
                Some("hunter2"),
                Reply::Welcome(Auth::Open),
            ),
        ] {
            let mut client = match via {
                Via::Uds => TestClient::connect(&gated_dir.path().join("sock")),
                Via::Gated => TestClient::connect_tcp(gated_addr),
                Via::Open => TestClient::connect_tcp(open_addr),
            };
            client.send(&Handshake::Hello {
                proto,
                password: password.map(str::to_owned),
                oneshot: false,
            });
            let got = match client.read::<Handshake>() {
                Handshake::Welcome { proto, auth, .. } if proto == PROTO_VERSION => {
                    Reply::Welcome(auth)
                }
                Handshake::Reject { .. } => Reply::Reject,
                Handshake::Challenge { proto } if proto == PROTO_VERSION => Reply::Challenge,
                other => panic!("an unexpected handshake reply: {other:?}"),
            };
            assert_eq!(got, want, "proto {proto}, password {password:?}");
            if matches!(want, Reply::Welcome(_)) {
                assert!(matches!(
                    client.read::<Frame>(),
                    Frame::Meta(Meta::Snapshot { .. })
                ));
            } else {
                assert!(client.read_line().is_none(), "no frame follows a {want:?}");
            }
        }
        drop(gated);
        drop(open);
    }

    #[test]
    fn the_attach_snapshot_replays_the_full_seed_and_folds_events_onto_it() {
        // A seed carrying real dashboard fields (trigger label/detail, sandbox flag, group)
        // is replayed intact, so a client can render a full card without the config. Every
        // field round-trips verbatim except `state_ms`, which is live: the host stamps each
        // seeded service's state-entry instant at boot. Folding a live event then moves only
        // the coarse state — the seed metadata survives it.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sock");
        let (sender, _rx) = control_channel();
        let seed = vec![
            ServiceState {
                state: "starting".into(),
                trigger_label: "Every 100ms".into(),
                trigger_detail: "interval · every 100ms".into(),
                confined: true,
                group: "web.conf".into(),
                ..service_state_seed("web")
            },
            service_state_seed("worker"),
        ];
        let host = SocketHost::start(
            &path,
            &sender,
            &Triggers::inert(),
            &seed,
            None,
            RunCorpus::default(),
            None,
        )
        .unwrap();
        let snapshot = |path: &Path| {
            let mut client = TestClient::connect(path);
            client.hello(PROTO_VERSION);
            let _welcome: Handshake = client.read();
            match client.read() {
                Frame::Meta(Meta::Snapshot { services, .. }) => services,
                other => panic!("expected a snapshot, got {other:?}"),
            }
        };

        let services = snapshot(&path);
        assert!(
            services.iter().all(|s| s.state_ms.is_some()),
            "the seed's state dwell is stamped at boot"
        );
        let services: Vec<ServiceState> = services
            .into_iter()
            .map(|s| ServiceState {
                state_ms: None,
                ..s
            })
            .collect();
        assert_eq!(services, seed, "the full seed round-trips over the socket");

        let observer = host.reporter(Arc::new(NoopReporter), Arc::new(OrphanStash::default()));
        observer.service_armed("web");
        let web = snapshot(&path).remove(0);
        assert_eq!(web.state, "armed", "the event folded onto the state");
        assert_eq!(
            (
                web.trigger_label.as_str(),
                web.trigger_detail.as_str(),
                web.confined
            ),
            ("Every 100ms", "interval · every 100ms", true),
            "the seed metadata is intact"
        );
        drop(host);
    }

    #[test]
    fn every_frame_class_fans_out_to_every_client() {
        // §3 / ADR-0068 §6 fan-out: an event, a child log line (trimmed of its newline) and a
        // trace event each reach every attached client, tagged with their service, in order.
        let (host, path, _rx, _dir) = started(&["web"]);
        let observer = host.reporter(Arc::new(NoopReporter), Arc::new(OrphanStash::default()));
        let log = log_sink("web", &host);
        let trace = trace_sink("web", &host);
        let mut a = TestClient::connect(&path);
        let mut b = TestClient::connect(&path);
        a.attach();
        b.attach();

        observer.run_ok("web", Duration::from_millis(42));
        observer.service_crashed("web", "boom");
        log.write_line(EngineLogStream::Stdout, b"[web] building\n");
        trace.emit(trace_opened(1, "wf"));
        for client in [&mut a, &mut b] {
            let frames: Vec<Frame> = (0..4).map(|_| client.read()).collect();
            assert_eq!(
                frames,
                vec![
                    Frame::Event(Event::RunOk {
                        service: "web".into(),
                        elapsed_ms: 42,
                    }),
                    Frame::Event(Event::ServiceCrashed {
                        service: "web".into(),
                        reason: "boom".into(),
                        poisoned: false,
                    }),
                    Frame::Log(Log {
                        service: "web".into(),
                        stream: LogStream::Stdout,
                        line: "[web] building".into(),
                        node: None,
                    }),
                    Frame::Trace(Trace {
                        service: "web".into(),
                        event: TraceEvent::Opened {
                            node: TraceNode {
                                id: 1,
                                parent: None,
                                kind: NodeKind::Workflow,
                                label: "wf".into(),
                                detail: String::new(),
                            },
                            at: trace_stamp_wire(),
                        },
                    }),
                ]
            );
        }
        drop(host);
    }

    #[test]
    fn a_force_abandon_persists_the_poison_onto_the_snapshot_until_the_reclaim() {
        // `service_abandoned` broadcasts the live `ServiceCrashed { poisoned: true }` edge AND
        // makes the poison **durable** on the stored entry, so a client attaching *after* the
        // abandon (the reconnect case) reads `state: "crashed"` + `poisoned: true` from the
        // snapshot — not a plain re-armable crash. Without the persisted field a reconnect
        // would drop the poison.
        //
        // …and it is durable, not permanent: the `ServicePaused { paused: true }` reclaim —
        // which a poisoned service reaches only when its abandoned thread finally joins —
        // clears it under the same lock, so a *later* reconnect reads a plain `stopped`
        // entry and offers `[s]`/`[r]` again. The set-then-clear sequence is one fixture, so
        // the two halves cannot drift.
        let (host, path, _rx, _dir) = started(&["web"]);
        let observer = host.reporter(Arc::new(NoopReporter), Arc::new(OrphanStash::default()));
        observer.service_abandoned("web", "force-stopped; thread abandoned");

        let mut client = TestClient::connect(&path);
        client.hello(PROTO_VERSION);
        let _welcome: Handshake = client.read();
        match client.read() {
            Frame::Meta(Meta::Snapshot { services, .. }) => {
                let web = services
                    .iter()
                    .find(|s| s.name == "web")
                    .expect("web entry");
                assert_eq!(web.state, "crashed", "the abandon folds the coarse state");
                assert!(web.poisoned, "the snapshot carries the durable poison bit");
            }
            other => panic!("expected a snapshot, got {other:?}"),
        }

        // The leaked thread joined: the supervisor parks the service `Stopped` and announces
        // it with the ordinary terminal-stop edge.
        observer.service_paused("web", true);

        let mut reconnect = TestClient::connect(&path);
        reconnect.hello(PROTO_VERSION);
        let _welcome: Handshake = reconnect.read();
        match reconnect.read() {
            Frame::Meta(Meta::Snapshot { services, .. }) => {
                let web = services
                    .iter()
                    .find(|s| s.name == "web")
                    .expect("web entry");
                assert_eq!(web.state, "stopped", "the reclaim parks the service");
                assert!(
                    !web.poisoned,
                    "the reclaim lifts the poison, so a reconnect sees a plain stopped service",
                );
            }
            other => panic!("expected a snapshot, got {other:?}"),
        }
        drop(host);
    }

    #[test]
    fn a_failed_run_persists_onto_the_snapshot_until_the_re_arm() {
        // A run that failed before the client attached crosses as the durable
        // `faulted_since_arm` bit, so a late attach wears the troubled mark. A later clean run
        // keeps it, as the client's live fold does, and only the re-arm lifts it.
        let (host, path, _rx, _dir) = started(&["web"]);
        let observer = host.reporter(Arc::new(NoopReporter), Arc::new(OrphanStash::default()));
        let attach = || {
            let mut client = TestClient::connect(&path);
            client.hello(PROTO_VERSION);
            attached_snapshot_entry(&mut client, "web").faulted_since_arm
        };
        assert!(!attach(), "a service with no run reads clean");

        observer.run_started("web");
        observer.run_failed(
            "web",
            "step `$ false` exited 1 — /srv/デプロイ",
            Duration::from_millis(40),
        );
        assert!(attach(), "the failed run is on the snapshot");

        observer.run_started("web");
        observer.run_ok("web", Duration::from_millis(25));
        assert!(attach(), "a later clean run does not lift the mark");

        observer.service_armed("web");
        assert!(!attach(), "the re-arm lifts the mark");
        drop(host);
    }

    #[test]
    fn agent_finished_accumulates_cumulative_usage_into_the_snapshot() {
        // The daemon's per-service cumulative usage (tokens/cost/turns) folds onto the
        // registry entry as each agent run finishes (host `emit`, under the broadcast
        // lock), so a late attach's snapshot carries the running session total — the seam
        // that lets `afk top` seed the header `tok`/`$` from the daemon's real spend
        // rather than a client-side zero that resets on reconnect.
        let (host, path, _rx, _dir) = started(&["web"]);
        let observer = host.reporter(Arc::new(NoopReporter), Arc::new(OrphanStash::default()));
        // Two confirmed runs accumulate; a `None` envelope (unconfirmed usage) adds nothing.
        observer.agent_finished("web", Some(3), Some(20_000), Some(0.05));
        observer.agent_finished("web", Some(2), Some(1_000), Some(0.01));
        observer.agent_finished("web", None, None, None);

        let mut client = TestClient::connect(&path);
        client.hello(PROTO_VERSION);
        let _welcome: Handshake = client.read();
        match client.read::<Frame>() {
            Frame::Meta(Meta::Snapshot { services, .. }) => {
                let web = &services[0];
                assert_eq!(web.tokens, 21_000, "tokens are the running session sum");
                assert_eq!(web.turns, 5, "turns are the running session sum");
                assert!(
                    (web.cost - 0.06).abs() < 1e-9,
                    "cost sums with f64 tolerance; got {}",
                    web.cost
                );
            }
            other => panic!("expected a snapshot, got {other:?}"),
        }
        drop(host);
    }

    /// Plants a service's run history on a fresh disk and returns the runs base to start a host
    /// with: one ok run of 90s, one failed run of 60s, and a dir killed mid-run (an open root)
    /// that must contribute nothing — the shape a daemon that has been running for days leaves
    /// behind for the *next* daemon to seed from. The shared `parity::run_history_events`
    /// fixture, so the host's expectations cannot drift from the fold's own tests.
    fn planted_history_runs_base(home: &tempfile::TempDir, service: &str) -> PathBuf {
        use afkd_engine::trace::NodeStatus;
        for (run, events, mtime) in [
            (
                "260819-093015-card-70qVKLzs-1",
                afkd_wire::testutil::run_history_events(NodeStatus::Ok, 90_000),
                1_000,
            ),
            (
                "260819-101500-card-70qVKLzs-2",
                afkd_wire::testutil::run_history_events(NodeStatus::Failed, 60_000),
                2_000,
            ),
            (
                "260819-110000-card-70qVKLzs-3",
                afkd_wire::testutil::run_history_events(NodeStatus::Ok, 30_000)[..2].to_vec(),
                3_000,
            ),
        ] {
            let dir = afkd_wire::testutil::run_dir(home.path(), service, run);
            afkd_wire::testutil::write_trace_jsonl(&dir, &events);
            afkd_wire::testutil::set_mtime(&dir, mtime);
        }
        home.path().join(afkd_wire::paths::RUNS_LEAF)
    }

    /// Drives `client` through the handshake and returns `service`'s entry from its snapshot.
    fn attached_snapshot_entry(client: &mut TestClient, service: &str) -> ServiceState {
        let _welcome: Handshake = client.read();
        match client.read::<Frame>() {
            Frame::Meta(Meta::Snapshot { services, .. }) => services
                .into_iter()
                .find(|s| s.name == service)
                .expect("the service's snapshot entry"),
            other => panic!("expected a snapshot, got {other:?}"),
        }
    }

    /// The four run-history counters of a snapshot entry, in wire order.
    fn run_history_of(entry: &ServiceState) -> (u64, u64, u64, u64) {
        (
            entry.runs_total,
            entry.run_failures_total,
            entry.run_time_total_ms,
            entry.ok_run_time_total_ms,
        )
    }

    #[test]
    fn the_attach_snapshot_carries_the_boot_seeded_run_history() {
        // A client attaching to a daemon whose service completed runs **before that daemon
        // booted** reads the real history on its first frame, with no run observed post-attach —
        // on **both** transports, since a TCP attach runs no local backfill and so has the
        // snapshot as its only source. One host, one disk, two attaches.
        let home = tempfile::tempdir().unwrap();
        let runs = planted_history_runs_base(&home, "web");
        let (host, addr, _rx, dir) = started_tcp_runs("s3cret", &["web"], runs);

        let mut uds = TestClient::connect(&dir.path().join("sock"));
        uds.hello(PROTO_VERSION);
        let local = attached_snapshot_entry(&mut uds, "web");

        let mut tcp = TestClient::connect_tcp(addr);
        tcp.hello_with_password(PROTO_VERSION, "s3cret");
        let remote = attached_snapshot_entry(&mut tcp, "web");

        assert_eq!(
            run_history_of(&local),
            run_history_of(&remote),
            "one boot seed, the same history on both transports",
        );
        assert_eq!(
            run_history_of(&local),
            (2, 1, 150_000, 90_000),
            "the ok 90s and the failed 60s run; the dir killed mid-run counts for nothing",
        );
        drop(host);
    }

    #[test]
    fn a_parked_run_reaches_the_inner_reporter_parked_and_goes_out_on_the_wire_as_ok() {
        // The wire has no parked event, so a card never counts a park as a failure: the inner
        // reporter hears `run_parked`, the client `RunOk`, and the run history counts a run
        // with no fault.
        let (host, path, _rx, _dir) = started(&["web"]);
        let inner = afkd_engine::testutil::RecordingReporter::shared();
        let observer = host.reporter(
            Arc::clone(&inner) as Arc<dyn Reporter>,
            Arc::new(OrphanStash::default()),
        );
        let mut client = TestClient::connect(&path);
        client.hello(PROTO_VERSION);
        let _ = attached_snapshot_entry(&mut client, "web");

        observer.run_started("web");
        observer.run_parked("web", Duration::from_secs(30));
        assert_eq!(inner.snapshot(), ["run_started:web", "run_parked:web"]);
        loop {
            match client.read::<Frame>() {
                Frame::Event(Event::RunOk { elapsed_ms, .. }) => {
                    assert_eq!(elapsed_ms, 30_000);
                    break;
                }
                Frame::Event(Event::RunFailed { .. }) => {
                    panic!("a parked run went out as a failure")
                }
                _ => {}
            }
        }
        let mut late = TestClient::connect(&path);
        late.hello(PROTO_VERSION);
        assert_eq!(
            run_history_of(&attached_snapshot_entry(&mut late, "web")),
            (1, 0, 30_000, 30_000),
            "one run, no fault"
        );
        drop(host);
    }

    #[test]
    fn a_stopped_run_reaches_the_inner_reporter_stopped_and_goes_out_on_the_wire_as_ok() {
        // The wire has no stopped event, so a card never counts a stop as a failure: the inner
        // reporter hears `run_stopped`, the client `RunOk`, and the run history counts a run
        // with no fault.
        let (host, path, _rx, _dir) = started(&["web"]);
        let inner = afkd_engine::testutil::RecordingReporter::shared();
        let observer = host.reporter(
            Arc::clone(&inner) as Arc<dyn Reporter>,
            Arc::new(OrphanStash::default()),
        );
        let mut client = TestClient::connect(&path);
        client.hello(PROTO_VERSION);
        let _ = attached_snapshot_entry(&mut client, "web");

        observer.run_started("web");
        observer.run_stopped("web", Duration::from_secs(30));
        assert_eq!(inner.snapshot(), ["run_started:web", "run_stopped:web"]);
        loop {
            match client.read::<Frame>() {
                Frame::Event(Event::RunOk { elapsed_ms, .. }) => {
                    assert_eq!(elapsed_ms, 30_000);
                    break;
                }
                Frame::Event(Event::RunFailed { .. }) => {
                    panic!("a stopped run went out as a failure")
                }
                _ => {}
            }
        }
        let mut late = TestClient::connect(&path);
        late.hello(PROTO_VERSION);
        assert_eq!(
            run_history_of(&attached_snapshot_entry(&mut late, "web")),
            (1, 0, 30_000, 30_000),
            "one run, no fault"
        );
        drop(host);
    }

    #[test]
    fn a_run_completing_before_the_attach_lands_in_the_snapshot_not_the_stream() {
        // The exactly-once half: the live fold and the attach snapshot are guarded by the same
        // lock, so a run that completed *before* a client attached crosses in its snapshot and
        // is **not** replayed as a frame — while one completing after lands as a frame on top.
        // Counting both would double a run; counting neither would lose one.
        let (host, path, _rx, _dir) = started(&["web"]);
        let observer = host.reporter(Arc::new(NoopReporter), Arc::new(OrphanStash::default()));
        observer.run_started("web");
        observer.run_ok("web", Duration::from_secs(90));

        let mut client = TestClient::connect(&path);
        client.hello(PROTO_VERSION);
        let entry = attached_snapshot_entry(&mut client, "web");
        assert_eq!(
            run_history_of(&entry),
            (1, 0, 90_000, 90_000),
            "the pre-attach run is in the snapshot",
        );

        // A second, differently-timed run completes now that the client is registered. Its
        // frame — and only its frame — reaches the stream: had the pre-attach 90s run also been
        // replayed, this read would return that one instead.
        observer.run_started("web");
        observer.run_failed("web", "boom", Duration::from_secs(30));
        loop {
            match client.read::<Frame>() {
                Frame::Event(Event::RunFailed { elapsed_ms, .. }) => {
                    assert_eq!(elapsed_ms, 30_000, "the live frame is the post-attach run");
                    break;
                }
                Frame::Event(Event::RunOk { elapsed_ms, .. }) => {
                    panic!("the pre-attach run was replayed as a frame ({elapsed_ms}ms)")
                }
                // The `busy`/`armed` state edges around the run are expected traffic.
                _ => {}
            }
        }

        // The daemon's own totals now hold both runs exactly once, as a late attach reads them.
        let mut late = TestClient::connect(&path);
        late.hello(PROTO_VERSION);
        assert_eq!(
            run_history_of(&attached_snapshot_entry(&mut late, "web")),
            (2, 1, 120_000, 90_000),
            "each run counted once: 2 runs, 1 fault, 120s total, 90s of it successful",
        );
        drop(host);
    }

    #[test]
    fn a_reload_readd_and_a_pool_spawn_keep_the_run_history_on_the_entry() {
        // The other half, at the two upserts that replace a registry entry wholesale: a reload
        // that re-adds a service, and a pool's mint. Both are right to overwrite
        // *metadata* — the new recipe wins — but the run history is history, not config, and
        // zeroing it would reset the totals a reconnecting client seeds from (the next boot's seed
        // is the only thing that would ever bring it back).
        let (host, path, _rx, _dir) = started(&["web"]);
        let observer = host.reporter(Arc::new(NoopReporter), Arc::new(OrphanStash::default()));
        observer.run_started("web");
        observer.run_ok("web", Duration::from_secs(90));
        observer.run_started("web");
        observer.run_failed("web", "boom", Duration::from_secs(30));

        let readded = ServiceState {
            name: "web".into(),
            state: "stopped".into(),
            trigger_label: "Every 2h".into(),
            ..service_state_seed("web")
        };
        host.broadcast_reload_result(
            "Config reloaded · 1 added".to_owned(),
            vec![readded.clone()],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            &[],
            Vec::new(),
            &[],
        );

        let mut client = TestClient::connect(&path);
        client.hello(PROTO_VERSION);
        let entry = attached_snapshot_entry(&mut client, "web");
        assert_eq!(
            run_history_of(&entry),
            (2, 1, 120_000, 90_000),
            "the re-add adopts the new recipe but keeps the folded history",
        );
        assert_eq!(
            entry.trigger_label, "Every 2h",
            "…and the metadata really was replaced, so this is not a no-op upsert",
        );

        host.broadcast_spawned(readded, &[]);
        let mut after_spawn = TestClient::connect(&path);
        after_spawn.hello(PROTO_VERSION);
        assert_eq!(
            run_history_of(&attached_snapshot_entry(&mut after_spawn, "web")),
            (2, 1, 120_000, 90_000),
            "the pool mint's wholesale upsert keeps it too",
        );
        drop(host);
    }

    #[test]
    fn a_reload_result_upserts_the_added_metadata_over_any_husk() {
        // An applied reload broadcasts a `Meta::Reloaded` carrying the per-service verdicts,
        // and upserts each added service's full metadata into the seed registry, so a client
        // that attaches *after* the reload snapshots the real trigger label/detail + sandbox
        // flag (ADR-0028 across the ADR-0060 split). The name may already have a husk entry (a
        // live event surfaced it before the reload result arrived): the upsert overwrites it
        // rather than duplicating it. And an added service enters its seed state at the
        // reload, so its dwell is re-stamped there — not left on a boot stamp that would
        // report a service added seconds ago as running since boot.
        let (host, path, _rx, _dir) = started(&["web"]);
        let mut a = TestClient::connect(&path);
        a.attach();
        {
            let mut inner = lock(&host.shared);
            // The husk `BroadcastReporter::emit` appends for an unseen name.
            inner.services.push(ServiceState {
                state: "busy".into(),
                ..service_state_seed("worker")
            });
            let at = inner.state_entered_at.get_mut("web").expect("web stamped");
            *at = at
                .checked_sub(Duration::from_millis(120_000))
                .expect("a monotonic clock at least 2m past boot");
        }

        let worker = ServiceState {
            state: "starting".into(),
            trigger_label: "Filesystem".into(),
            trigger_detail: "fswatch · paths src".into(),
            confined: true,
            group: "worker.conf".into(),
            ..service_state_seed("worker")
        };
        let web = ServiceState {
            state: "starting".into(),
            trigger_label: "Every 1h".into(),
            ..service_state_seed("web")
        };
        host.broadcast_reload_result(
            "Config reloaded · 2 added".to_owned(),
            vec![worker.clone(), web.clone()],
            Vec::new(),
            vec!["gone".into()],
            vec!["back".into()],
            &[],
            Vec::new(),
            &[],
        );
        assert_eq!(
            a.read::<Frame>(),
            Frame::Meta(Meta::Reloaded {
                message: "Config reloaded · 2 added".into(),
                outcome: ReloadOutcome::Applied,
                added: vec![worker.clone(), web],
                changed: Vec::new(),
                orphaned: vec!["gone".into()],
                adopted: vec!["back".into()],
                dropped: Vec::new(),
                stale: Vec::new(),
                order: Vec::new(),
            })
        );

        let inner = lock(&host.shared);
        let workers: Vec<&ServiceState> = inner
            .services
            .iter()
            .filter(|s| s.name == "worker")
            .collect();
        assert_eq!(
            workers,
            [&worker],
            "the husk is overwritten, not duplicated"
        );
        let restamped = inner
            .state_entered_at
            .get("web")
            .expect("web is re-stamped");
        assert!(
            Instant::now().saturating_duration_since(*restamped) < Duration::from_secs(60),
            "the added service's dwell restarts at the reload, not at boot"
        );
        drop(inner);
        drop(host);
    }

    #[test]
    fn a_reload_result_metadata_merges_a_changed_service_and_preserves_live_state() {
        // A `changed` service metadata-merges onto its existing snapshot entry: the new
        // group/trigger/sandbox land while the entry's live `state`/`busy_ms` — a client's
        // in-flight run — are preserved (the reason the merge is field-scoped, not a whole
        // `*entry = svc`). The broadcast frame carries the changed service too.
        let (host, path, _rx, _dir) = started(&["web"]);
        let mut a = TestClient::connect(&path);
        a.attach();

        // Pre-seed `web` mid-run under its boot group, as the live event stream would.
        {
            let mut inner = lock(&host.shared);
            let web = inner
                .services
                .iter_mut()
                .find(|s| s.name == "web")
                .expect("web is in the seed registry");
            web.state = "busy".into();
            web.busy_ms = 5_000;
            web.group = "old".into();
            // A **stale** boot-seed structured trigger, so the merge has something old to
            // overwrite: without the `entry.trigger_fields = svc.trigger_fields` fold a late
            // attach would read this `1h` block against the new `2h` flat line.
            web.trigger_fields = vec![("every".into(), "1h".into())];
            // Likewise a stale boot-seed lane: a client attaching *after* the reload must read
            // the lane the edit moved `web` to, not the one it booted on.
            web.queue = "old.lane".into();
            // …and a stale boot-seed **level** on it: a priority-only edit moves nothing but
            // this word, so a merge that dropped it would leave a late attach reading the
            // level the service booted at while the daemon has already re-ranked the lane.
            web.queue_priority = "Low".into();
            // And the boot-seed description. A re-wording is the only thing a cosmetic-only
            // reload changes, so a merge that dropped this field would leave a late attach
            // reading the old sentence forever.
            web.description = "the boot sentence".into();
        }

        let changed = ServiceState {
            name: "web".into(),
            // A changed `ServiceState` still carries a `state`, but the merge must ignore it.
            state: "starting".into(),
            trigger_label: "Every 2h".into(),
            trigger_detail: "interval · every 2h".into(),
            trigger_fields: vec![("every".into(), "2h".into())],
            confined: true,
            busy_ms: 0,
            group: "new".into(),
            description: "a new sentence".into(),
            queue: "ops.heavy".into(),
            queue_priority: "High".into(),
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
        host.broadcast_reload_result(
            "config reloaded (1 change(s) applied)".to_owned(),
            Vec::new(),
            vec![changed.clone()],
            Vec::new(),
            Vec::new(),
            &[],
            Vec::new(),
            &[],
        );
        assert_eq!(
            a.read::<Frame>(),
            Frame::Meta(Meta::Reloaded {
                message: "config reloaded (1 change(s) applied)".into(),
                outcome: ReloadOutcome::Applied,
                added: Vec::new(),
                changed: vec![changed],
                orphaned: Vec::new(),
                adopted: Vec::new(),
                dropped: Vec::new(),
                stale: Vec::new(),
                order: Vec::new(),
            }),
            "the broadcast frame carries the changed service's fresh metadata"
        );

        let inner = lock(&host.shared);
        let web = inner
            .services
            .iter()
            .find(|s| s.name == "web")
            .expect("web survives the merge");
        assert_eq!(web.group, "new", "the new group merged in");
        assert_eq!(web.trigger_label, "Every 2h", "the new label merged in");
        assert_eq!(web.trigger_detail, "interval · every 2h");
        assert_eq!(
            web.trigger_fields,
            vec![("every".to_owned(), "2h".to_owned())],
            "the new structured trigger merged onto the durable entry — a late attach reads \
             the fresh block, not the stale boot seed"
        );
        assert!(web.confined, "the new sandbox flag merged in");
        assert_eq!(
            web.description, "a new sentence",
            "the new description merged onto the durable entry — a late attach reads the \
             sentence the reload re-worded, not the boot seed's"
        );
        assert_eq!(
            web.queue, "ops.heavy",
            "the new queue lane merged onto the durable entry — a late attach names the lane \
             the reload moved the service to, not the boot seed"
        );
        assert_eq!(
            web.queue_priority, "High",
            "the new level merged onto the durable entry too — a client attaching *after* a \
             priority-only reload reads the level the edit set, not the boot seed's"
        );
        assert_eq!(web.state, "busy", "the live coarse state is preserved");
        assert_eq!(web.busy_ms, 5_000, "the in-flight elapsed is preserved");
        drop(inner);
        drop(host);
    }

    #[test]
    fn a_reload_result_restores_the_snapshot_registry_to_config_order() {
        // The snapshot half of the ordering fix (ADR-0066): the added upsert *appends*, so
        // without the sort a client attaching after the reload would re-render the very order
        // the live fold just corrected. The registry ends in the config order the reload sent,
        // with the orphan — a name the config no longer holds — last.
        let (host, path, _rx, _dir) = started(&["afkd.selfdev", "printouts", "older.chore"]);
        let mut a = TestClient::connect(&path);
        a.attach();

        let added = ServiceState {
            name: "lunchbox.develop".into(),
            state: "stopped".into(),
            trigger_label: "Every 1h".into(),
            trigger_detail: "interval · every 1h".into(),
            trigger_fields: Vec::new(),
            confined: true,
            busy_ms: 0,
            group: "lunchbox".into(),
            description: String::new(),
            queue: String::new(),
            queue_priority: String::new(),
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
        // Config order puts the added `lunchbox` service *between* the two seeded services;
        // `older.chore` was removed from the config but is still running, so it is orphaned
        // and the order names it nowhere.
        let order: Vec<String> = ["afkd.selfdev", "lunchbox.develop", "printouts"]
            .iter()
            .map(|n| (*n).to_owned())
            .collect();
        host.broadcast_reload_result(
            "Config reloaded · 1 added, 1 orphaned".to_owned(),
            vec![added],
            Vec::new(),
            vec!["older.chore".into()],
            Vec::new(),
            &[],
            Vec::new(),
            &order,
        );
        assert!(
            matches!(a.read::<Frame>(), Frame::Meta(Meta::Reloaded { order: o, .. }) if o == order),
            "the broadcast frame carries the post-reload config order",
        );

        let inner = lock(&host.shared);
        let names: Vec<&str> = inner.services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "afkd.selfdev",
                "lunchbox.develop",
                "printouts",
                "older.chore"
            ],
            "the registry is back in config order, the orphan last",
        );
        drop(inner);
        drop(host);
    }

    #[test]
    fn a_reload_result_prunes_a_dropped_service_and_its_stamps() {
        // A `dropped` service (removed and not running) rides the frame *and* is pruned from
        // the seed registry under the broadcast lock, so a live client and a late attach agree
        // the ghost row is gone. Its activity and state-dwell stamps go with it — every map
        // entry lives exactly as long as the name does, so reload churn cannot grow them —
        // and only the departed name is affected.
        use std::collections::BTreeSet;

        let (host, path, _rx, _dir) = started(&["web", "worker"]);
        let mut a = TestClient::connect(&path);
        a.attach();
        {
            let mut inner = lock(&host.shared);
            let rewound = |secs| {
                Instant::now()
                    .checked_sub(Duration::from_secs(secs))
                    .expect("a monotonic clock at least 5s past boot")
            };
            inner.last_activity_at.insert("web".into(), rewound(3));
            inner.last_activity_at.insert("worker".into(), rewound(5));
        }
        host.broadcast_reload_result(
            "Config reloaded · 1 removed".to_owned(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            &["worker".to_owned()],
            Vec::new(),
            &["web".to_owned()],
        );
        assert_eq!(
            a.read::<Frame>(),
            Frame::Meta(Meta::Reloaded {
                message: "Config reloaded · 1 removed".into(),
                outcome: ReloadOutcome::Applied,
                added: Vec::new(),
                changed: Vec::new(),
                orphaned: Vec::new(),
                adopted: Vec::new(),
                dropped: vec!["worker".into()],
                stale: Vec::new(),
                order: vec!["web".into()],
            }),
            "the broadcast frame carries the dropped name"
        );

        {
            let inner = lock(&host.shared);
            assert_eq!(
                inner
                    .services
                    .iter()
                    .map(|s| s.name.as_str())
                    .collect::<Vec<_>>(),
                ["web"],
                "the dropped entry is pruned"
            );
            assert_eq!(
                inner
                    .last_activity_at
                    .keys()
                    .cloned()
                    .collect::<BTreeSet<_>>(),
                BTreeSet::from(["web".to_owned()]),
                "the reload pruned the departed name's activity stamp, and only it",
            );
            assert!(
                !inner.state_entered_at.contains_key("worker"),
                "and its dwell stamp"
            );
        }
        let ms = snapshot_service(&path, "web")
            .last_activity_ms
            .expect("web was stamped");
        assert!(
            (3_000..=5_000).contains(&ms),
            "the surviving service still crosses its real age; got {ms}"
        );
        drop(host);
    }

    /// The stop-edge drop fixture: a host seeded with the **shared** orphan-group snapshot
    /// (`parity::orphan_group_snapshot`, the same list the client-side parity test folds), a
    /// broadcasting reporter over it, and the orphan stash the reporter releases from —
    /// pre-filled with `stashed`, i.e. the state a reload leaves behind when it orphans a
    /// still-running service.
    struct StopEdge {
        host: SocketHost,
        path: PathBuf,
        observer: Arc<dyn Reporter>,
        orphans: Arc<OrphanStash>,
        _rx: Receiver<ControlRequest>,
        _dir: tempfile::TempDir,
    }

    /// The orphan stash's contents for `stashed`. The defs are **real**
    /// [`crate::reconcile::EffectiveDef`]s the reload path stores, computed from a loaded
    /// config by the same `effective_def` — not a stand-in — so the stash under test holds
    /// what the daemon's really holds. Each stashed name carries the one def a loaded
    /// service has: the stash is keyed by name, and the shared orphan-group snapshot's
    /// packaged identities (`gamla.清理`) are names this config does not spell.
    fn stashed_defs(stashed: &[&str]) -> HashMap<String, crate::reconcile::EffectiveDef> {
        let config = crate::testconfig::load_src(
            "import \"afkd\"; import \"svc:interval\"\n\nrutin :: service(interval) {\n  \
             every 1h\n\n  on_run proc(run: afkd.Run) {\n    $ true\n  }\n}\n",
        );
        let def = crate::reconcile::effective_def(&config, &config.services[0]);
        stashed
            .iter()
            .map(|name| ((*name).to_owned(), def.clone()))
            .collect()
    }

    /// Builds a [`StopEdge`], its stash holding [`stashed_defs`] for `stashed`.
    fn stop_edge(stashed: &[&str]) -> StopEdge {
        let defs = stashed_defs(stashed);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sock");
        let (sender, rx) = control_channel();
        let seed = afkd_wire::testutil::orphan_group_snapshot();
        let host = SocketHost::start(
            &path,
            &sender,
            &Triggers::inert(),
            &seed,
            None,
            RunCorpus::default(),
            None,
        )
        .unwrap();
        let orphans = Arc::new(OrphanStash::new(defs));
        let observer = host.reporter(Arc::new(NoopReporter), Arc::clone(&orphans));
        StopEdge {
            host,
            path,
            observer,
            orphans,
            _rx: rx,
            _dir: dir,
        }
    }

    /// The registry's current service names, in order — the list a late attach would seed.
    fn registry_names(host: &SocketHost) -> Vec<String> {
        host.registry_order()
    }

    #[test]
    fn a_pool_mint_pushes_a_full_card_beside_its_base_and_a_late_attach_agrees() {
        // ADR-0047: a pool's copy is a real service the config never named, so
        // its card needs the same full seed a reload-added one gets — and it must land
        // **beside its base**, not appended past every configured service. Both halves are
        // asserted over the one registry: the frame an attached client reads, and the
        // snapshot a client attaching *after* the mint reads.
        let fx = stop_edge(&[]);
        let mut client = TestClient::connect(&fx.path);
        client.attach();

        let base = afkd_wire::testutil::orphan_group_snapshot()
            .into_iter()
            .find(|s| s.name == "older.chore_backup")
            .expect("the fixture defines the base");
        let copy = ServiceState {
            name: "older.chore_backup.1".to_owned(),
            state: "starting".to_owned(),
            ..base
        };
        // The pool-spliced order: config order with the copy directly after its base.
        let order: Vec<String> = vec![
            "older.chore",
            "older.chore_backup",
            "older.chore_backup.1",
            "gamla.清理",
            "gamlaste.rutin",
            "solo",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        fx.host.broadcast_spawned(copy.clone(), &order);

        match client.read::<Frame>() {
            Frame::Meta(Meta::Spawned {
                service,
                order: on_wire,
            }) => {
                assert_eq!(*service, copy, "the whole seed crosses, not a husk");
                assert_eq!(on_wire, order);
            }
            other => panic!("expected a Spawned frame, got {other:?}"),
        }

        // The registry — what a **late** attach snapshots — carries the same entry at the
        // same position, so neither view has to be reconciled against the other.
        assert_eq!(
            registry_names(&fx.host),
            order,
            "the mint upserts at its spliced position",
        );
        // `state_ms` is the live dwell the snapshot stamps fresh off `state_entered_at`
        // (asserted below), so it is the one field that cannot match the seed by value.
        let snapshotted = snapshot_service(&fx.path, &copy.name);
        assert!(snapshotted.state_ms.is_some(), "the dwell is stamped fresh");
        assert_eq!(
            ServiceState {
                state_ms: None,
                ..snapshotted
            },
            copy,
            "a client attaching after the mint snapshots the same card",
        );
        assert!(
            lock(&fx.host.shared)
                .state_entered_at
                .contains_key(&copy.name),
            "the mint stamps the entry's dwell, like a reload-added service",
        );

        // The retire pulls it through the very same `drop_card` seam the orphan-stop edge
        // uses — one drop path, two callers.
        fx.host.drop_service(&copy.name, "pool retired");
        assert_eq!(
            client.read::<Frame>(),
            Frame::Meta(Meta::Dropped {
                service: copy.name.clone(),
            }),
        );
        assert_eq!(
            registry_names(&fx.host),
            vec![
                "older.chore",
                "older.chore_backup",
                "gamla.清理",
                "gamlaste.rutin",
                "solo",
            ],
            "the retired copy, and only it, leaves the seed registry",
        );
    }

    #[test]
    fn stopping_an_orphan_broadcasts_a_drop_and_prunes_the_seed_entry() {
        // An orphan that reaches `Stopped` is neither configured nor running, so its card
        // goes **now** — no reload anywhere in this test, and no reconnect. Two frames land, in
        // order: the `ServicePaused` settle, then the out-of-band `Meta::Dropped`. The registry
        // entry and its state-dwell stamp go with them, which is what makes a hypothetical
        // reconnect agree instead of re-seeding a ghost row (the other half of "no reconnect").
        let fx = stop_edge(&[STOPPED_ORPHAN]);
        let mut client = TestClient::connect(&fx.path);
        client.attach();

        fx.observer.service_paused(STOPPED_ORPHAN, true);

        assert_eq!(
            client.read::<Frame>(),
            Frame::Event(Event::ServicePaused {
                service: STOPPED_ORPHAN.to_owned(),
                paused: true,
            }),
            "the stop settles on the wire first"
        );
        assert_eq!(
            client.read::<Frame>(),
            Frame::Meta(Meta::Dropped {
                service: STOPPED_ORPHAN.to_owned(),
            }),
            "…and the card is pulled straight after, out of band from any reload"
        );

        // The seed registry agrees: exactly the orphan is gone. Its prefix-sharing sibling and
        // the same-leaf-name member of the neighbouring group are untouched.
        assert_eq!(
            registry_names(&fx.host),
            vec!["older.chore_backup", "gamla.清理", "gamlaste.rutin", "solo",],
            "the dropped orphan, and only it, leaves the seed registry"
        );
        // The retained recipe is released at the *same* moment, not at some later reload — so
        // a reload that does come has nothing left to prune (its half is `reconcile.rs`'s).
        assert!(
            fx.orphans.snapshot().is_empty(),
            "the stopped orphan's stash entry is released on its stop edge"
        );
        assert!(
            !lock(&fx.host.shared)
                .state_entered_at
                .contains_key(STOPPED_ORPHAN),
            "the dwell stamp is pruned with the entry, like a reload's drop"
        );

        // A second stop edge for the same name (a racing/late `Stopped`, or a control `Stop`
        // aimed at the now-`Stopped` entry) broadcasts no second drop: the stash released once,
        // so `release` is false and the drop path is not re-entered. Proven by emitting a
        // marker event behind it and finding that as the very next frame.
        fx.observer.service_paused(STOPPED_ORPHAN, true);
        fx.observer.service_armed("solo");
        assert_eq!(
            client.read::<Frame>(),
            Frame::Event(Event::ServicePaused {
                service: STOPPED_ORPHAN.to_owned(),
                paused: true,
            }),
            "the repeat still settles…"
        );
        assert_eq!(
            client.read::<Frame>(),
            Frame::Event(Event::ServiceArmed {
                service: "solo".to_owned(),
            }),
            "…but the next frame is the marker, not a second drop"
        );
        drop(fx);
    }

    #[test]
    fn stopping_a_configured_service_keeps_its_card() {
        // A **parked** service is the whole point of `[x]` on a configured service — its
        // card must stay. It is never in the stash, so `release` returns false and the drop
        // path is not entered: the settle event is the only frame, and the entry survives with
        // its metadata (a late attach still renders the parked card).
        let fx = stop_edge(&[]); // an empty stash: nothing here is an orphan
        let mut client = TestClient::connect(&fx.path);
        client.attach();

        fx.observer.service_paused("older.chore_backup", true);

        assert_eq!(
            client.read::<Frame>(),
            Frame::Event(Event::ServicePaused {
                service: "older.chore_backup".to_owned(),
                paused: true,
            }),
        );
        // The next frame is the following event, so nothing was emitted in between.
        fx.observer.service_armed("solo");
        assert_eq!(
            client.read::<Frame>(),
            Frame::Event(Event::ServiceArmed {
                service: "solo".to_owned(),
            }),
            "a configured service's stop broadcasts no drop"
        );
        let inner = lock(&fx.host.shared);
        let entry = inner
            .services
            .iter()
            .find(|s| s.name == "older.chore_backup")
            .expect("the parked service keeps its card");
        assert_eq!(entry.state, "stopped", "…settled, not removed");
        assert_eq!(
            entry.trigger_label, "Daily",
            "…with its seed metadata intact"
        );
        drop(inner);
        drop(fx);
    }

    #[test]
    fn stopping_an_orphan_drops_it_from_the_status_snapshot() {
        // `afk status` reads the status snapshot, not top's registry, so a stopped orphan
        // must leave it in the same act that pulls its card. Wired as the daemon wires it: the
        // headless reporter folds `stopped` into the one `StatusHandle` the host also holds,
        // and the broadcasting reporter drops the orphan after that fold. The orphan shares its
        // prefix with the configured service beside it, which keeps its entry.
        use crate::headless::{HeadlessReporter, InterruptInbox};
        use crate::status::StatusHandle;

        const KEEPER: &str = "older.chore_backup";
        let (host, path, _rx, dir) = started(&[STOPPED_ORPHAN, KEEPER]);
        let status_path = dir.path().join("status.json");
        let status = Arc::new(StatusHandle::new(
            status_path.clone(),
            Path::new("/h/.config/afkd/afkd.conf"),
            &[STOPPED_ORPHAN.to_owned(), KEEPER.to_owned()],
        ));
        let headless = Arc::new(HeadlessReporter::new(
            Arc::new(InterruptInbox::new()),
            Arc::new(afkd_system::SignalListener::install().expect("install")),
            Arc::new(DaemonLog::disabled()),
            Arc::new(crate::headless::NoDialer),
        ));
        headless.set_status(Arc::clone(&status));
        host.set_status(Arc::clone(&status));
        let orphans = Arc::new(OrphanStash::new(stashed_defs(&[STOPPED_ORPHAN])));
        let observer = host.reporter(headless, orphans);
        let mut client = TestClient::connect(&path);
        client.attach();
        observer.service_armed(STOPPED_ORPHAN);
        observer.service_armed(KEEPER);

        // The model a status query answers with, and the file `afk status` reads.
        let listed = |json: &str| -> Vec<(String, String)> {
            let doc: serde_json::Value = serde_json::from_str(json).expect("status json");
            doc["services"]
                .as_array()
                .expect("a services list")
                .iter()
                .map(|s| {
                    (
                        s["name"].as_str().expect("a name").to_owned(),
                        s["state"].as_str().expect("a state").to_owned(),
                    )
                })
                .collect()
        };
        let on_disk = || listed(&fs::read_to_string(&status_path).expect("status.json"));

        observer.service_paused(STOPPED_ORPHAN, true);
        loop {
            if let Frame::Meta(Meta::Dropped { service }) = client.read::<Frame>() {
                assert_eq!(
                    service, STOPPED_ORPHAN,
                    "the orphan, and only it, is dropped"
                );
                break;
            }
        }
        // A client that has seen the drop reads a snapshot without the orphan.
        let kept = vec![(KEEPER.to_owned(), "idle".to_owned())];
        assert_eq!(listed(&status.compact_json()), kept, "the status model");
        assert_eq!(on_disk(), kept, "status.json");

        // A configured service's stop keeps its entry: the removal is the orphan's alone.
        observer.service_paused(KEEPER, true);
        let stopped = vec![(KEEPER.to_owned(), "stopped".to_owned())];
        assert_eq!(listed(&status.compact_json()), stopped, "the status model");
        assert_eq!(on_disk(), stopped, "status.json");
        drop(host);
    }

    #[test]
    fn a_crashed_orphan_keeps_its_card() {
        // The carve-out the supervisor already makes: a crash emits no stop edge (`finish_stop`'s
        // `Crashing` arm re-announces `service_crashed` instead of `service_paused(true)`, so the
        // `Crashed` alarm is not folded to a plain stop). A card silently vanishing on a crash
        // would destroy the only evidence the operator has, so the orphan keeps its card *and* its
        // stash entry, pruned at the next reload.
        let fx = stop_edge(&[STOPPED_ORPHAN]);
        let mut client = TestClient::connect(&fx.path);
        client.attach();

        fx.observer
            .service_crashed(STOPPED_ORPHAN, "run_cmd exited 137");

        assert_eq!(
            client.read::<Frame>(),
            Frame::Event(Event::ServiceCrashed {
                service: STOPPED_ORPHAN.to_owned(),
                reason: "run_cmd exited 137".to_owned(),
                poisoned: false,
            }),
            "a crash broadcasts the crash, and nothing else"
        );
        assert!(
            registry_names(&fx.host).contains(&STOPPED_ORPHAN.to_owned()),
            "the crashed orphan keeps its card as evidence"
        );
        assert!(
            fx.orphans.snapshot().contains_key(STOPPED_ORPHAN),
            "…and its stash entry, for the next reload to prune"
        );
        drop(fx);
    }

    #[test]
    fn a_rearm_after_a_stop_leaves_no_mark_for_the_reload_to_settle() {
        // A configured service stops (its `release` misses and marks it) and is re-armed: the
        // mark means "stopped and not restarted", so the re-arm clears it, and a reload whose
        // stash names the name stashes it rather than treating it as already stopped.
        const KEEPER: &str = "older.chore_backup";
        let fx = stop_edge(&[]);
        fx.observer.service_armed(KEEPER);
        fx.observer.service_paused(KEEPER, true);
        fx.observer.service_armed(KEEPER);

        let settled = fx.orphans.install(stashed_defs(&[KEEPER]));
        assert!(settled.is_empty(), "no mark survives a re-arm: {settled:?}");
        assert!(
            fx.orphans.snapshot().contains_key(KEEPER),
            "the install stashes the re-armed name"
        );
        drop(fx);
    }

    #[test]
    fn the_orphan_and_stale_bits_last_until_adoption_or_the_rearm() {
        // A removed-but-still-**running** service stays in the seed registry (nothing prunes
        // it — that is the whole point of the orphan sigil), and a changed one whose run is in
        // flight finishes that run on its old recipe. So both are folded into the entry's
        // durable bits: a later attach draws the `!` and the 🕸️ from the snapshot alone, not
        // from a live broadcast it never saw. Adoption clears the orphan bit. The stale bit is
        // lit by the engine's `restart_after_run`, not by the verdict, whose `stale` list is
        // narrowed to the entries still lit; the re-arm onto the new recipe clears it.
        let (host, path, _rx, _dir) = started(&["victim", "web", "idle"]);
        let bits = |name: &str| {
            let inner = lock(&host.shared);
            let entry = inner
                .services
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("`{name}` stays in the seed registry"));
            (entry.orphan, entry.stale)
        };
        let observer = host.reporter(Arc::new(NoopReporter), Arc::new(OrphanStash::default()));
        let mut client = TestClient::connect(&path);
        client.attach();

        // `web` waits for its run; `idle` restarted at once and is already re-armed.
        observer.restart_after_run("web");
        assert_eq!(bits("web"), (false, true), "the wait lights the stale bit");
        host.broadcast_reload_result(
            "Config reloaded · 2 changed, 1 orphaned · web restarts once its run finishes"
                .to_owned(),
            Vec::new(),
            Vec::new(),
            vec!["victim".into()],
            Vec::new(),
            &[],
            vec!["web".into(), "idle".into()],
            &[],
        );
        match client.read::<Frame>() {
            Frame::Meta(Meta::Reloaded { stale, .. }) => assert_eq!(
                stale,
                ["web"],
                "the verdict names only the restart still waiting"
            ),
            other => panic!("expected the reload verdict, got {other:?}"),
        }
        assert_eq!(bits("victim"), (true, false), "the orphan bit is durable");
        assert_eq!(bits("web"), (false, true), "the stale bit is durable");
        assert_eq!(bits("idle"), (false, false), "the verdict lights nothing");

        host.broadcast_reload_result(
            "Config reloaded · 1 adopted".to_owned(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            vec!["victim".into()],
            &[],
            Vec::new(),
            &[],
        );
        assert_eq!(
            bits("victim"),
            (false, false),
            "adoption clears the orphan bit"
        );
        assert_eq!(bits("web"), (false, true), "a reload does not un-stale");

        observer.service_armed("web");
        assert_eq!(
            bits("web"),
            (false, false),
            "the re-arm clears the stale bit"
        );
        drop(host);
    }

    #[test]
    fn a_snapshot_stamps_the_next_run_countdown_and_clears_it_per_state() {
        // The fast, deterministic sibling of the two-process e2e: a service that
        // never reports a next run snapshots `next_ms == None` (no fabricated `0`); once
        // the drive loop reports `service_next_run(Some(30m))` it snapshots a fresh
        // remaining ≈ 30m; a run in flight (`run_started` → `busy`) clears it (ADR-0070
        // §5 "exactly one timing cell"); a control stop (`service_paused(true)`) and a
        // crash both clear it too (not armed ⇒ no next run).
        let (host, path, _rx, _dir) = started(&["web"]);
        let observer = host.reporter(Arc::new(NoopReporter), Arc::new(OrphanStash::default()));

        // No report yet: the armed-but-unreported service carries no countdown.
        assert_eq!(snapshot_service(&path, "web").next_ms, None);

        // The drive loop reports its deadline: the snapshot stamps a fresh remaining.
        observer.service_next_run("web", Some(Duration::from_mins(30)));
        let next = snapshot_service(&path, "web")
            .next_ms
            .expect("an armed service carries a countdown");
        assert!(
            (1_740_000..=1_800_000).contains(&next),
            "the countdown is a fresh ~30m remaining; got {next}"
        );

        // A run in flight has no next run — the busy state clears the deadline — and crosses a
        // bounded, non-zero elapsed so the client can back-date the graph; the pause is only
        // so the elapsed has a whole millisecond to be non-zero in.
        observer.run_started("web");
        std::thread::sleep(Duration::from_millis(5));
        let busy = snapshot_service(&path, "web");
        assert_eq!(busy.next_ms, None, "an in-flight run clears the countdown");
        assert!(
            (1..60_000).contains(&busy.busy_ms),
            "a freshly-started run crosses its bounded elapsed; got {}",
            busy.busy_ms
        );

        // Re-report after the run settles, then a control stop clears it (not armed).
        observer.run_ok("web", Duration::from_millis(5));
        assert_eq!(
            snapshot_service(&path, "web").busy_ms,
            0,
            "a settled run clears it"
        );
        observer.service_next_run("web", Some(Duration::from_mins(30)));
        assert!(snapshot_service(&path, "web").next_ms.is_some());
        observer.service_paused("web", true);
        assert_eq!(
            snapshot_service(&path, "web").next_ms,
            None,
            "a stopped service clears the countdown"
        );

        // A crash likewise clears it.
        observer.service_next_run("web", Some(Duration::from_mins(30)));
        assert!(snapshot_service(&path, "web").next_ms.is_some());
        observer.service_crashed("web", "boom");
        assert_eq!(
            snapshot_service(&path, "web").next_ms,
            None,
            "a crashed service clears the countdown"
        );
        drop(host);
    }

    #[test]
    fn a_re_arm_after_a_drain_clears_the_interrupted_runs_clock() {
        // The restart route, folded on the reporter exactly as the supervisor drives it: a
        // service mid-run (`busy`, clock running) takes an `r`, whose drain announces
        // `stopping` and whose post-drain `rearm` announces `paused(false)`. Neither the
        // drain nor the state it settles from clears the run clock, so without `starting`
        // in `emit`'s first match a client attaching during the re-arm's `init` would read a
        // growing `busy_ms` under a `Starting` badge — the clock of the run the restart
        // interrupted.
        let (host, path, _rx, _dir) = started(&["web"]);
        let observer = host.reporter(Arc::new(NoopReporter), Arc::new(OrphanStash::default()));

        observer.service_next_run("web", Some(Duration::from_mins(30)));
        observer.run_started("web");
        // The drain: the badge moves, the clock deliberately does **not** — the run may
        // still be running. Asserted so the clear below is attributed to the `starting`
        // fold rather than to an already-empty map; the pause is only so the elapsed has a
        // whole millisecond to be non-zero in.
        std::thread::sleep(Duration::from_millis(5));
        observer.service_stopping("web");
        let draining = snapshot_service(&path, "web");
        assert_eq!(draining.state, "stopping");
        assert!(
            draining.busy_ms > 0,
            "the drain leaves the interrupted run's clock running; got {}",
            draining.busy_ms
        );

        // The re-arm, before the fresh thread's `init` has returned.
        observer.service_paused("web", false);
        let starting = snapshot_service(&path, "web");
        assert_eq!(
            starting.state, "starting",
            "the re-arm's coarse state is `starting`, not `armed`"
        );
        assert_eq!(
            starting.busy_ms, 0,
            "a reconnect during the re-arm's init reads no run in flight"
        );
        assert_eq!(
            starting.next_ms, None,
            "a service running its init is not armed, so it has no next run"
        );
        assert!(
            starting.state_ms.is_some(),
            "the `Starting` dwell is stamped, so a mid-init attach reads its true age"
        );

        // `init` returns: the engine's own `service_armed` settles it, and the drive loop's
        // next beat re-reports the deadline.
        observer.service_armed("web");
        assert_eq!(snapshot_service(&path, "web").state, "armed");
        drop(host);
    }

    #[test]
    fn a_queue_wait_then_a_check_bill_no_run_time_and_keep_the_stale_sigil() {
        // The `Queued` and `Checking` windows, on the wire. Each broadcasts its own additive
        // event and folds the coarse state, which blanks the `Next Run` countdown — the beat
        // is due, there is nothing left to count down to — and starts **no** run clock:
        // `busy_ms` stays 0, so the info view's `Total run time` and `afk status`'s `run`
        // never bill a wait or a look at a board that claimed nothing. The badge's own elapsed
        // rides `state_ms`. The check's open is the wait's close (`queued → checking`, never a
        // blink through `armed`), and its own close folds to `armed` — but must NOT go
        // through `service_armed`: that hook clears the durable `stale` sigil, and looking at
        // a board says nothing about which recipe the instance runs.
        let (host, path, _rx, _dir) = started(&["web"]);
        let observer = host.reporter(Arc::new(NoopReporter), Arc::new(OrphanStash::default()));
        observer.service_next_run("web", Some(Duration::from_mins(30)));
        assert!(snapshot_service(&path, "web").next_ms.is_some());
        // Stale, exactly as a `Meta::Staled` reload verdict leaves the entry.
        if let Some(entry) = lock(&host.shared)
            .services
            .iter_mut()
            .find(|s| s.name == "web")
        {
            entry.stale = true;
        }
        // Attached *after* the countdown report, so the first frame this client reads is the
        // wait's own.
        let mut client = TestClient::connect(&path);
        client.attach();

        let mid = |state: &str| {
            let snapshot = snapshot_service(&path, "web");
            assert_eq!(snapshot.state, state);
            assert_eq!(
                snapshot.next_ms, None,
                "{state}: a due beat has no next run"
            );
            assert_eq!(snapshot.busy_ms, 0, "{state}: no run clock");
            assert!(snapshot.state_ms.is_some(), "{state}: the dwell is stamped");
        };

        observer.queue_waiting("web", "ops.heavy");
        assert_eq!(
            client.read::<Frame>(),
            Frame::Event(Event::ServiceQueued {
                service: "web".into(),
                queue: "ops.heavy".into(),
            }),
            "the wait broadcasts its own event, naming the lane"
        );
        mid("queued");
        observer.check_started("web");
        assert_eq!(
            client.read::<Frame>(),
            Frame::Event(Event::ServiceChecking {
                service: "web".into()
            }),
        );
        mid("checking");
        observer.check_finished("web");
        assert_eq!(
            client.read::<Frame>(),
            Frame::Event(Event::ServiceCheckDone {
                service: "web".into()
            }),
        );
        let settled = snapshot_service(&path, "web");
        assert_eq!((settled.state.as_str(), settled.busy_ms), ("armed", 0));
        assert!(
            settled.stale,
            "the check cleared the stale sigil — the close was wired through `service_armed`"
        );
        drop(host);
    }

    #[test]
    fn a_mid_run_lane_wait_reads_queued_on_the_runs_own_clock() {
        // A run's `with queue` block waiting for a place, on the wire: the wait broadcasts its
        // own event and folds `queued` with the lane it waits on, and unlike a wait at the
        // run's door it keeps the run's clock, since the wait is part of the run. The place
        // taken folds back to `busy` on the same clock, and the run's end clears the lane.
        let (host, path, _rx, _dir) = started(&["web"]);
        let observer = host.reporter(Arc::new(NoopReporter), Arc::new(OrphanStash::default()));
        let mut client = TestClient::connect(&path);
        client.attach();
        observer.run_started("web");
        assert_eq!(
            client.read::<Frame>(),
            Frame::Event(Event::RunStarted {
                service: "web".into()
            })
        );
        let started_at = lock(&host.shared).run_started_at.get("web").copied();
        assert!(started_at.is_some());

        observer.run_queue_waiting("web", "ops.重い-heavy");
        assert_eq!(
            client.read::<Frame>(),
            Frame::Event(Event::RunQueueWaiting {
                service: "web".into(),
                queue: "ops.重い-heavy".into(),
            })
        );
        let waiting = snapshot_service(&path, "web");
        assert_eq!(waiting.state, "queued");
        assert_eq!(waiting.waiting_on.as_deref(), Some("ops.重い-heavy"));
        assert_eq!(
            lock(&host.shared).run_started_at.get("web").copied(),
            started_at,
            "the wait restarted the run's clock"
        );

        observer.run_queue_entered("web");
        assert_eq!(
            client.read::<Frame>(),
            Frame::Event(Event::RunQueueEntered {
                service: "web".into()
            })
        );
        let entered = snapshot_service(&path, "web");
        assert_eq!(entered.state, "busy");
        assert_eq!(entered.waiting_on, None);
        assert_eq!(
            lock(&host.shared).run_started_at.get("web").copied(),
            started_at
        );

        // A stop that lands during the wait keeps its `stopping` past the wait's close.
        observer.run_queue_waiting("web", "ops.重い-heavy");
        observer.service_stopping("web");
        observer.run_queue_entered("web");
        let stopping = snapshot_service(&path, "web");
        assert_eq!(
            (stopping.state.as_str(), stopping.waiting_on),
            ("stopping", None)
        );

        // A run that ends while its block waits leaves nothing waiting.
        observer.run_queue_waiting("web", "ops.重い-heavy");
        observer.run_failed(
            "web",
            "stopped while waiting on queue ops.重い-heavy",
            Duration::ZERO,
        );
        let ended = snapshot_service(&path, "web");
        assert_eq!((ended.state.as_str(), ended.waiting_on), ("armed", None));

        // An `on_start` block waits outside any run: no state, no lane, no run clock.
        observer.service_paused("web", false);
        observer.run_queue_waiting("web", "ops.重い-heavy");
        observer.run_queue_entered("web");
        let starting = snapshot_service(&path, "web");
        assert_eq!(
            (
                starting.state.as_str(),
                starting.waiting_on,
                starting.busy_ms
            ),
            ("starting", None, 0)
        );
        drop(host);
    }

    #[test]
    fn a_checks_close_never_re_emits_armed_nor_resurrects_a_stopped_service() {
        // The compare-and-set, driven over the three orderings the `CheckWindow` guard
        // actually produces. The guard drops *after* whatever the check started, so the
        // close routinely lands on a service that has already moved on:
        //
        //   * it claimed a unit and finished it   ⇒ already `armed`   ⇒ silent
        //   * a stop cut it mid-check             ⇒ now `stopping`    ⇒ silent
        //   * it found nothing                    ⇒ still `checking`  ⇒ the close owns it
        //
        // Unguarded, the first would emit a duplicate `armed` frame (resetting the dwell an
        // operator is reading) and the second would drag a draining service back to
        // `armed`. Absence of a frame is asserted the only way a stream allows: send a
        // distinguishable event next and require *that* to be what arrives.
        let (host, path, _rx, _dir) = started(&["web"]);
        let observer = host.reporter(Arc::new(NoopReporter), Arc::new(OrphanStash::default()));
        let mut client = TestClient::connect(&path);
        client.attach();

        // Leg 1 — the claiming beat.
        observer.check_started("web");
        assert_eq!(
            snapshot_service(&path, "web").busy_ms,
            0,
            "the check stamped a run clock — its seconds would ride `Busy`'s elapsed"
        );
        observer.run_started("web");
        observer.run_ok("web", Duration::from_millis(1_200));
        observer.check_finished("web");
        // …and the sentinel that proves nothing sat between them.
        observer.service_stopping("web");
        let frames: Vec<Frame> = (0..4).map(|_| client.read::<Frame>()).collect();
        assert_eq!(
            frames,
            vec![
                Frame::Event(Event::ServiceChecking {
                    service: "web".into()
                }),
                Frame::Event(Event::RunStarted {
                    service: "web".into()
                }),
                Frame::Event(Event::RunOk {
                    service: "web".into(),
                    elapsed_ms: 1_200,
                }),
                Frame::Event(Event::ServiceStopping {
                    service: "web".into()
                }),
            ],
            "a beat that ran a unit emitted a duplicate `armed` frame from its close"
        );

        // Leg 2 — the stop-cut beat. The entry is `stopping` from the sentinel above, which
        // is exactly the drain state the close must not lift.
        observer.check_started("web");
        assert_eq!(
            client.read::<Frame>(),
            Frame::Event(Event::ServiceChecking {
                service: "web".into()
            })
        );
        observer.service_stopping("web");
        assert_eq!(
            client.read::<Frame>(),
            Frame::Event(Event::ServiceStopping {
                service: "web".into()
            })
        );
        observer.check_finished("web");
        observer.step_entered("web", "in_worktree");
        assert_eq!(
            client.read::<Frame>(),
            Frame::Event(Event::StepEntered {
                service: "web".into(),
                breadcrumb: "in_worktree".into(),
            }),
            "the close resurrected a draining service to `armed`"
        );
        assert_eq!(
            snapshot_service(&path, "web").state,
            "stopping",
            "a late close dragged the drain back to armed"
        );

        // Leg 3 — the empty poll, the case the close exists for: the compare holds, so it
        // is the fold that frees the row.
        observer.service_armed("web");
        assert_eq!(
            client.read::<Frame>(),
            Frame::Event(Event::ServiceArmed {
                service: "web".into()
            })
        );
        observer.check_started("web");
        assert_eq!(
            client.read::<Frame>(),
            Frame::Event(Event::ServiceChecking {
                service: "web".into()
            })
        );
        observer.check_finished("web");
        assert_eq!(
            client.read::<Frame>(),
            Frame::Event(Event::ServiceCheckDone {
                service: "web".into()
            }),
            "an empty poll's close was swallowed — the row is stranded on `Checking`"
        );
        let settled = snapshot_service(&path, "web");
        assert_eq!(settled.state, "armed");
        assert_eq!(
            settled.busy_ms, 0,
            "the closed check left a run clock running"
        );
        drop(host);
    }

    /// Connects a fresh client, reads its attach snapshot, and returns the named service's
    /// whole entry — for a test asserting several of its live fields at once.
    fn snapshot_service(path: &Path, service: &str) -> ServiceState {
        let mut client = TestClient::connect(path);
        client.hello(PROTO_VERSION);
        let _welcome: Handshake = client.read();
        match client.read::<Frame>() {
            Frame::Meta(Meta::Snapshot { services, .. }) => services
                .into_iter()
                .find(|s| s.name == service)
                .unwrap_or_else(|| panic!("service {service} in the snapshot")),
            other => panic!("expected a snapshot, got {other:?}"),
        }
    }

    #[test]
    fn a_re_minted_pool_copy_does_not_inherit_the_retired_copys_last_activity() {
        // ADR-0047's pool names its copies by index and **reuses** a freed one, so a retired
        // copy's last-emit stamp is a ghost the next copy minted onto that name would read: a
        // seconds-old `afkd.discuss.2` would report the previous copy's `10m 54s` idle age. The
        // retire drops the stamp with the registry entry, so the re-mint starts blank until its own
        // first in-run emit.
        //
        // The rewinds stay at 3s deliberately — a monotonic `Instant` cannot name a moment
        // before the machine booted (the rule
        // `the_state_age_is_stamped_at_boot_and_on_a_change_only` spells out), and `None` vs. *any*
        // positive age proves the same thing.
        let (host, path, _rx, _dir) = started(&["afkd.discuss"]);
        let copy = ServiceState {
            state: "idle".to_owned(),
            ..service_state_seed("afkd.discuss.2")
        };
        let order = vec!["afkd.discuss".to_owned(), copy.name.clone()];
        host.broadcast_spawned(copy.clone(), &order);
        // Both the copy and its base have emitted from a run, exactly as the broadcasting
        // log/trace sinks stamp them.
        {
            let mut inner = lock(&host.shared);
            let stamp = Instant::now()
                .checked_sub(Duration::from_secs(3))
                .expect("a monotonic clock at least 3s past boot");
            inner.last_activity_at.insert(copy.name.clone(), stamp);
            inner.last_activity_at.insert("afkd.discuss".into(), stamp);
        }

        // The retire — the real path (`drop_service` → `drop_card` → `prune_service`).
        host.drop_service(&copy.name, "pool retired");
        // Asserted at the seam, before any re-mint: the prune is what clears
        // the stamp, so moving the clear onto the mint path would still fail here.
        assert!(
            !lock(&host.shared).last_activity_at.contains_key(&copy.name),
            "the retire drops the copy's last-emit stamp with its registry entry",
        );

        // The index comes back: the same name is minted again.
        host.broadcast_spawned(copy.clone(), &order);
        assert!(
            registry_names(&host).contains(&copy.name),
            "the re-mint really is back in the registry, so a blank cell is a card's blank",
        );
        assert_eq!(
            snapshot_service(&path, &copy.name).last_activity_ms,
            None,
            "a fresh copy has never emitted; it must not read the retired copy's age",
        );
        // Name-scoped, not a clear: the base kept running throughout and keeps its age.
        let base = snapshot_service(&path, "afkd.discuss")
            .last_activity_ms
            .expect("the base was stamped");
        assert!(
            (3_000..=5_000).contains(&base),
            "the base's own idle-since still crosses as ~3s; got {base}"
        );
        drop(host);
    }

    #[test]
    fn the_state_age_is_stamped_at_boot_and_on_a_change_only() {
        // The daemon's state-entry map crosses onto the wire as each service's dwell,
        // recomputed fresh at attach, so the client back-dates the badge elapsed rather than
        // counting up from the attach instant. `SocketHost::start` stamps every seeded name at
        // boot: a service still running its boot `init` has emitted no event at all (the
        // reporter announces `starting` on a **re-arm** only), and an emit-only stamp would
        // leave it with none. After that the stamp is change-only (the `CardModel::enter`
        // rule): re-emitting the state a service is already in keeps its dwell, a genuine
        // transition restarts it. The rewinds stay small deliberately: a monotonic `Instant`
        // cannot name a moment before the machine booted.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sock");
        let (sender, _rx) = control_channel();
        let seed = vec![
            ServiceState {
                state: "starting".into(),
                ..service_state_seed("slow-boot")
            },
            service_state_seed("web"),
        ];
        let host = SocketHost::start(
            &path,
            &sender,
            &Triggers::inert(),
            &seed,
            None,
            RunCorpus::default(),
            None,
        )
        .unwrap();
        let rewind = |name: &str, ms: u64| {
            let mut inner = lock(&host.shared);
            let at = inner.state_entered_at.get_mut(name).expect("stamped");
            *at = at
                .checked_sub(Duration::from_millis(ms))
                .expect("a monotonic clock at least 2m past boot");
        };
        let state_ms = |name: &str| {
            snapshot_service(&path, name)
                .state_ms
                .expect("a service in a state has an age")
        };

        rewind("slow-boot", 60_000);
        let ms = state_ms("slow-boot");
        assert!(
            (60_000..=65_000).contains(&ms),
            "the boot-seeded `starting` dwell crosses as ~60s with no event; got {ms}"
        );

        let observer = host.reporter(Arc::new(NoopReporter), Arc::new(OrphanStash::default()));
        observer.service_stopping("web");
        rewind("web", 120_000);
        observer.service_stopping("web"); // the same state again — a no-op fold
        let held = state_ms("web");
        assert!(
            held >= 120_000,
            "a no-op re-emit keeps the ~2m dwell; got {held}"
        );
        observer.service_crashed("web", "boom");
        let fresh = state_ms("web");
        assert!(
            fresh < 60_000,
            "a genuine transition restarts it; got {fresh}"
        );
        drop(host);
    }

    // --- The boot last-activity seed (the run dirs are the durable record) --------------

    /// Plants a **real** (trace-bearing) run dir for `service` under `home`'s runs base and ages
    /// it: the dir's own mtime is `dir_mtime` (which orders the picker, deterministically and
    /// without sleeping) while both output files are stamped `age_secs` in the past (which is
    /// what [`backfill::recorded_activity_age`] reads). The body is the shared adversarial
    /// fixture — multi-line, unicode/wide and long labels, an empty and a rich detail, a
    /// guard/zero-output node, still-open mid-run nodes — so the seed reads what a real run
    /// leaves behind, not a one-node placeholder. Returns the run dir.
    fn plant_aged_run(
        home: &Path,
        service: &str,
        run: &str,
        dir_mtime: u64,
        age_secs: u64,
    ) -> PathBuf {
        let dir = afkd_wire::testutil::run_dir(home, service, run);
        afkd_wire::testutil::write_trace_jsonl(&dir, &afkd_wire::testutil::parity_events());
        fs::write(
            dir.join(RUN_LOG_FILE),
            "260722 19:58:51.021 [web] 🚀 部署 cargo build --release\n",
        )
        .expect("write run.log");
        // Ages are modest (seconds to a day) and always well under any runner's host uptime,
        // so the `boot − age` re-anchor never underflows `CLOCK_MONOTONIC`.
        let at = std::time::SystemTime::now() - Duration::from_secs(age_secs);
        for file in [RUN_LOG_FILE, afkd_engine::log::TRACE_FILE] {
            fs::File::open(dir.join(file))
                .expect("open run file")
                .set_modified(at)
                .expect("age run file");
        }
        afkd_wire::testutil::set_mtime(&dir, dir_mtime);
        dir
    }

    /// Plants the **abandoned** arming dir the daemon mints when a service arms and never
    /// runs: a 0-byte `run.log`, no `trace.jsonl`. Reporting its mtime as activity is exactly
    /// what collapsed every row onto the daemon's boot.
    fn plant_arming_dir(home: &Path, service: &str, run: &str, dir_mtime: u64) -> PathBuf {
        let dir = afkd_wire::testutil::run_dir(home, service, run);
        fs::write(dir.join(RUN_LOG_FILE), b"").expect("empty run.log");
        afkd_wire::testutil::set_mtime(&dir, dir_mtime);
        dir
    }

    /// Plants a runless **sandbox lifecycle** run dir: a lone `Sandbox` scope wrapper
    /// open/close, no work node — the shape an **empty** `init`/`cleanup` under `in_sandbox`
    /// persists when a daemon reload re-arms the service (`Start` re-runs `init`, so a sandboxed
    /// service writes a run-shaped dir whose trace is only the wrapper). Its files carry a real
    /// `run.log`+`trace.jsonl`, so it passes the cheap presence gate; only the content gate
    /// ([`backfill::newest_recorded_run_dir`]) tells it from a run. Reporting its *reload*-instant
    /// mtime as `Last Activity` would be wrong. `age_secs`
    /// ages its files; `dir_mtime` orders the picker.
    fn plant_sandbox_lifecycle_dir(
        home: &Path,
        service: &str,
        run: &str,
        dir_mtime: u64,
        age_secs: u64,
    ) -> PathBuf {
        let dir = afkd_wire::testutil::run_dir(home, service, run);
        afkd_wire::testutil::write_trace_jsonl(
            &dir,
            &[
                EngineTraceEvent::Opened {
                    node: EngineTraceNode {
                        id: 1,
                        parent: None,
                        kind: EngineNodeKind::Sandbox,
                        label: "lunchbox.sandbox".into(),
                        detail: String::new(),
                    },
                    at: trace_stamp(),
                },
                EngineTraceEvent::Closed {
                    id: 1,
                    status: EngineNodeStatus::Ok,
                    elapsed_ms: 1,
                    out: None,
                    cost: None,
                    turns: None,
                    tokens: None,
                },
            ],
        );
        fs::write(
            dir.join(RUN_LOG_FILE),
            "260724 07:39:49.788 [lunchbox.digest] \n",
        )
        .expect("write run.log");
        let at = std::time::SystemTime::now() - Duration::from_secs(age_secs);
        for file in [RUN_LOG_FILE, afkd_engine::log::TRACE_FILE] {
            fs::File::open(dir.join(file))
                .expect("open run file")
                .set_modified(at)
                .expect("age run file");
        }
        afkd_wire::testutil::set_mtime(&dir, dir_mtime);
        dir
    }

    /// The seed-registry entries [`boot_activity_seed`] walks, one per name.
    fn seed_states(names: &[&str]) -> Vec<ServiceState> {
        names
            .iter()
            .map(|name| ServiceState {
                name: (*name).to_owned(),
                state: "armed".to_owned(),
                trigger_label: "Daily".to_owned(),
                trigger_detail: String::new(),
                trigger_fields: Vec::new(),
                confined: false,
                busy_ms: 0,
                group: String::new(),
                description: String::new(),
                queue: String::new(),
                queue_priority: String::new(),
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
            })
            .collect()
    }

    /// The seeded age for `service`: how far back of `boot` the seed anchored it.
    fn seeded_age(seed: &HashMap<String, Instant>, boot: Instant, service: &str) -> Duration {
        boot.saturating_duration_since(*seed.get(service).expect("a seeded service"))
    }

    #[test]
    fn the_boot_seed_keys_each_service_by_its_newest_real_run() {
        // The boot seed of `Last Activity`: a free function over the run dirs — no
        // `SocketHost`, no registry, no lock (its result is *moved* into `Inner`, so a
        // regression that reads under the lock is compile-visible) — keyed by each service's
        // newest **real** run's own last-write age, not the boot instant, so a service that
        // last ran hours before a restart does not read the restart as its last activity. One
        // planted disk, one call:
        //   - `web`: the run grammar's `-<ms>` conflict segment sorts a same-second conflict
        //     *before* the earlier natural name, so the pick is by mtime, not name; and the
        //     abandoned arming dir minted at arm time (0-byte `run.log`, no trace) is newer
        //     still, but is not a run.
        //   - `digest`: a sandboxed service's reload re-runs an **empty** `init` in-sandbox,
        //     persisting a runless lifecycle dir (a lone `sandbox` open/close) at the reload
        //     instant; the seed falls through it to the last real run.
        //   - `update`, a sandbox-less service, reads yesterday's run; `lunchbox.develop`
        //     pins that the lookup folds `pkg.name` the way the writer does.
        //   - `fresh` (arming dir only), `onlyreload` (lifecycle dir only) and `absent` (no
        //     dir) get **no key**, so the cell stays blank — never a fault; nor is a missing
        //     runs base.
        let home = tempfile::tempdir().unwrap();
        plant_aged_run(home.path(), "web", "260716-120829-m", 1_000, 86_400);
        plant_aged_run(home.path(), "web", "260716-120829-405-m", 2_000, 90);
        plant_arming_dir(home.path(), "web", "260723-024614", 3_000);
        plant_aged_run(home.path(), "digest", "260624-120000-m", 1_000, 90);
        plant_sandbox_lifecycle_dir(home.path(), "digest", "260724-073949", 5_000, 5);
        plant_aged_run(home.path(), "update", "260722-024614-i", 1_000, 86_400);
        plant_aged_run(
            home.path(),
            "lunchbox.develop",
            "260722-195851-m",
            1_000,
            90,
        );
        plant_arming_dir(home.path(), "fresh", "260723-024614", 3_000);
        plant_sandbox_lifecycle_dir(home.path(), "onlyreload", "260724-073949", 5_000, 5);
        let boot = Instant::now();
        let names = [
            "web",
            "digest",
            "update",
            "lunchbox.develop",
            "fresh",
            "onlyreload",
            "absent",
        ];

        let seed = boot_activity_seed(
            &keeping_every_run(
                RunBases::kept(home.path().join(afkd_wire::paths::RUNS_LEAF)),
                &names,
            ),
            &seed_states(&names),
            boot,
        );
        let ninety = Duration::from_secs(85)..=Duration::from_secs(120);
        for name in ["web", "digest", "lunchbox.develop"] {
            let age = seeded_age(&seed, boot, name);
            assert!(
                ninety.contains(&age),
                "{name} reads its real run's ~90s: {age:?}"
            );
        }
        let age = seeded_age(&seed, boot, "update");
        assert!(
            age >= Duration::from_secs(86_000),
            "update reads ~1d: {age:?}"
        );
        for name in ["fresh", "onlyreload", "absent"] {
            assert!(!seed.contains_key(name), "{name} has no run: {seed:?}");
        }
        assert!(
            boot_activity_seed(
                &keeping_every_run(RunBases::default(), &names),
                &seed_states(&names),
                boot
            )
            .is_empty(),
            "no runs base ⇒ an empty seed, never a fault",
        );
    }

    #[test]
    fn the_boot_seed_skips_a_service_that_keeps_only_its_failures() {
        // A `keep_runs On_Fail` service's newest kept dir is its newest failure, not its
        // newest run: a clean run since leaves no dir. So it gets no key, and the cell stays
        // blank until this daemon sees it run. `web`, under `keep_runs Always`, holds the same
        // aged run and reads it.
        let home = tempfile::tempdir().unwrap();
        plant_aged_run(home.path(), "web", "260722-195851-m", 1_000, 90);
        plant_aged_run(home.path(), "lunchbox.flaky", "260722-195851-m", 1_000, 90);
        let boot = Instant::now();

        let seed = boot_activity_seed(
            &keeping_every_run(
                RunBases::kept(home.path().join(afkd_wire::paths::RUNS_LEAF)),
                &["web"],
            ),
            &seed_states(&["web", "lunchbox.flaky"]),
            boot,
        );
        let age = seeded_age(&seed, boot, "web");
        assert!(
            (Duration::from_secs(85)..=Duration::from_secs(120)).contains(&age),
            "web reads its real run's ~90s: {age:?}"
        );
        assert!(
            !seed.contains_key("lunchbox.flaky"),
            "an On_Fail service's newest failure is not its last activity: {seed:?}"
        );
    }

    #[test]
    fn the_boot_seed_reads_a_live_run_of_a_service_that_keeps_only_its_failures() {
        // A run in flight under the live base is activity for any service, while a kept dir
        // dates only a service that keeps every run. `lunchbox.flaky`, under `keep_runs
        // On_Fail`, has a newer kept failure and an older run still in flight: the run counts,
        // the failure does not. `web`, under `keep_runs Always`, reads both bases and takes
        // the newer, its live run.
        let state = tempfile::tempdir().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let live_home = crate::ephemeral_runs_base(temp.path())
            .parent()
            .expect("the live base has a parent")
            .to_path_buf();
        plant_aged_run(state.path(), "lunchbox.flaky", "260722-195851-m", 2_000, 10);
        plant_aged_run(&live_home, "lunchbox.flaky", "260722-195740-m", 1_000, 90);
        plant_aged_run(state.path(), "web", "260722-195740-m", 1_000, 90);
        plant_aged_run(&live_home, "web", "260722-195851-m", 2_000, 10);
        let bases = RunBases {
            kept: Some(state.path().join(afkd_wire::paths::RUNS_LEAF)),
            live: Some(crate::ephemeral_runs_base(temp.path())),
        };
        let boot = Instant::now();

        let seed = boot_activity_seed(
            &keeping_every_run(bases, &["web"]),
            &seed_states(&["web", "lunchbox.flaky"]),
            boot,
        );
        let age = seeded_age(&seed, boot, "lunchbox.flaky");
        assert!(
            (Duration::from_secs(85)..=Duration::from_secs(120)).contains(&age),
            "lunchbox.flaky reads its run in flight, not its newer failure: {age:?}"
        );
        let age = seeded_age(&seed, boot, "web");
        assert!(
            age <= Duration::from_secs(40),
            "web reads the newer of its kept and live runs: {age:?}"
        );
    }

    #[test]
    fn a_tally_seeds_the_counters_and_last_activity_of_a_service_that_keeps_only_its_failures() {
        // `lunchbox.flaky`, under `keep_runs On_Fail`, ran 200 times and failed twice, and its
        // newest kept dir is a failure newer than its last run's end. Its dirs date and count
        // nothing; the tally the daemon left does, so a restart does not blank its card.
        let home = tempfile::tempdir().unwrap();
        let tally_path = home.path().join(afkd_wire::paths::RUN_TALLY_FILENAME);
        let last_activity_ms = afkd_wire::status::now_ms() - 90_000;
        fs::write(
            &tally_path,
            format!(
                r#"{{"lunchbox.flaky": {{"runs_total": 200, "run_failures_total": 2,
                    "run_time_total_ms": 9000000, "ok_run_time_total_ms": 8900000,
                    "last_activity_ms": {last_activity_ms}}}}}"#
            ),
        )
        .unwrap();
        plant_aged_run(home.path(), "lunchbox.flaky", "260722-195851-m", 2_000, 10);
        let corpus = RunCorpus {
            tallies: crate::tally::FileRunTally::load(tally_path).snapshot(),
            ..keeping_every_run(
                RunBases::kept(home.path().join(afkd_wire::paths::RUNS_LEAF)),
                &[],
            )
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sock");
        let (sender, _rx) = control_channel();
        let host = SocketHost::start(
            &path,
            &sender,
            &Triggers::inert(),
            &[service_state_seed("lunchbox.flaky")],
            None,
            corpus,
            None,
        )
        .unwrap();

        let flaky = snapshot_service(&path, "lunchbox.flaky");
        assert_eq!(
            (
                flaky.runs_total,
                flaky.run_failures_total,
                flaky.run_time_total_ms,
                flaky.ok_run_time_total_ms,
            ),
            (200, 2, 9_000_000, 8_900_000),
        );
        let activity = flaky.last_activity_ms.expect("the tally dates the service");
        assert!(
            (85_000..=120_000).contains(&activity),
            "the tally's ~90s, not the newer failure's ~10s: {activity}"
        );
        drop(host);
    }

    #[test]
    fn the_boot_seed_dates_a_keep_runs_always_service_off_its_dirs_alone() {
        // `web` keeps every run, so its dirs are its whole history and date it; its tally entry,
        // stamped 10s ago, is recorded all the same and must not be read, or the 90s-old run
        // would read as newer than it is.
        let home = tempfile::tempdir().unwrap();
        plant_aged_run(home.path(), "web", "260722-195851-m", 1_000, 90);
        let corpus = RunCorpus {
            tallies: HashMap::from([(
                "web".to_owned(),
                backfill::RunTally {
                    last_activity_ms: afkd_wire::status::now_ms() - 10_000,
                    ..Default::default()
                },
            )]),
            ..keeping_every_run(
                RunBases::kept(home.path().join(afkd_wire::paths::RUNS_LEAF)),
                &["web"],
            )
        };
        let boot = Instant::now();

        let seed = boot_activity_seed(&corpus, &seed_states(&["web"]), boot);
        let age = seeded_age(&seed, boot, "web");
        assert!(
            (Duration::from_secs(85)..=Duration::from_secs(120)).contains(&age),
            "web reads its run's ~90s, not its tally's ~10s: {age:?}"
        );
    }

    #[test]
    fn uds_and_tcp_snapshots_agree_on_last_activity() {
        // The parity half: **one** number, identical over both transports. One host, one
        // planted disk, one seed — attached over UDS and over TCP, asserting the two snapshots
        // read the same value rather than two hand-written expectations. The client keeps no
        // second opinion on either path, so this can only hold by construction.
        let home = tempfile::tempdir().unwrap();
        plant_aged_run(home.path(), "web", "260722-195851-m", 1_000, 90);
        let runs = home.path().join(afkd_wire::paths::RUNS_LEAF);
        let (host, addr, _rx, dir) = started_tcp_runs("s3cret", &["web"], runs);

        let read_activity = |client: &mut TestClient| -> u64 {
            match client.read() {
                Frame::Meta(Meta::Snapshot { services, .. }) => services[0]
                    .last_activity_ms
                    .expect("both transports carry the boot-seeded idle-since"),
                other => panic!("expected a snapshot, got {other:?}"),
            }
        };

        let mut local = TestClient::connect(&dir.path().join("sock"));
        local.hello(PROTO_VERSION);
        let _welcome: Handshake = local.read();
        let uds_ms = read_activity(&mut local);

        let mut remote = TestClient::connect_tcp(addr);
        remote.hello_with_password(PROTO_VERSION, "s3cret");
        let _welcome: Handshake = remote.read();
        let tcp_ms = read_activity(&mut remote);

        assert!(
            uds_ms.abs_diff(tcp_ms) < 1_000,
            "one seed, one number: UDS read {uds_ms}ms, TCP read {tcp_ms}ms",
        );
        assert!(
            (85_000..=120_000).contains(&uds_ms),
            "and it is the run's own ~90s age, not the daemon's boot age: {uds_ms}",
        );
        drop(host);
    }

    #[test]
    fn the_boot_lifecycle_narration_does_not_re_anchor_the_seed() {
        // ADR-0030: `Last Activity` is the age of a service's last output **from a run**. At
        // boot each service opens an init-lifecycle run, and a sandboxed one writes its tree
        // into it — an emit, on the very sinks that stamp the map. If that counted, the
        // restart instant would overwrite the disk seed of every sandboxed service, and its
        // `Last Activity` would read the boot rather than its last run.
        // `init`/`cleanup` emit no run-boundary events, so `run_started_at` is the seam.
        let home = tempfile::tempdir().unwrap();
        plant_aged_run(home.path(), "web", "260722-195851-m", 1_000, 90);
        let runs = home.path().join(afkd_wire::paths::RUNS_LEAF);
        let (host, _path, _rx, _dir) = started_with_runs(&["web"], RunBases::kept(runs));
        let seeded = *lock(&host.shared)
            .last_activity_at
            .get("web")
            .expect("the boot seed ran");

        // The boot lifecycle's own shape: the tree lines of the init run's body and the
        // `Sandbox` node it opens and closes — with **no run in flight**.
        let log = log_sink("web", &host);
        let trace = trace_sink("web", &host);
        log.write_line(EngineLogStream::Stderr, b"[web] init\n");
        trace.emit(EngineTraceEvent::Opened {
            node: EngineTraceNode {
                id: 1,
                parent: None,
                kind: EngineNodeKind::Sandbox,
                label: "sbox".into(),
                detail: String::new(),
            },
            at: trace_stamp(),
        });
        trace.emit(EngineTraceEvent::Closed {
            id: 1,
            status: afkd_engine::trace::NodeStatus::Ok,
            elapsed_ms: 12,
            out: None,
            cost: None,
            turns: None,
            tokens: None,
        });
        log.write_line(
            EngineLogStream::Stderr,
            "[web]   $ ./supervise.sh 日本\n".as_bytes(),
        );
        assert_eq!(
            lock(&host.shared).last_activity_at.get("web"),
            Some(&seeded),
            "boot narration leaves the disk seed untouched — it is not a run",
        );

        // The same two emits, once a run is in flight, do move it to ~now.
        let observer = host.reporter(Arc::new(NoopReporter), Arc::new(OrphanStash::default()));
        observer.run_started("web");
        log.write_line(EngineLogStream::Stdout, b"[web] cargo build --release\n");
        let after_log = *lock(&host.shared)
            .last_activity_at
            .get("web")
            .expect("still keyed");
        assert!(after_log > seeded, "an in-run log line overrides the seed");
        trace.emit(trace_opened(2, "deploy web"));
        let after_trace = *lock(&host.shared)
            .last_activity_at
            .get("web")
            .expect("still keyed");
        assert!(
            after_trace >= after_log,
            "an in-run trace event overrides it too",
        );
        drop(host);
    }

    #[test]
    fn service_next_run_broadcasts_a_live_frame_every_beat() {
        // The daemon half: the between-snapshots re-anchor. A poller re-reports a
        // fresh short interval every beat (and immediately after a `[t]` force-poll), so each
        // `service_next_run` must reach an already-attached client as its own frame — not
        // only on the attach snapshot. Without this the client's one-time snapshot stamp
        // decays to `~0s` and sticks; the live frame keeps `Next` counting down.
        let (host, path, _rx, _dir) = started(&["web"]);
        let observer = host.reporter(Arc::new(NoopReporter), Arc::new(OrphanStash::default()));
        let mut client = TestClient::connect(&path);
        client.attach();

        // First beat: a fresh ~22s interval lands as a live frame carrying the remaining ms.
        observer.service_next_run("web", Some(Duration::from_secs(22)));
        match client.read::<Frame>() {
            Frame::Event(Event::ServiceNextRun { service, next_ms }) => {
                assert_eq!(service, "web");
                let ms = next_ms.expect("a live re-anchor carries the remaining ms");
                assert!(
                    (21_000..=22_000).contains(&ms),
                    "the frame carries a fresh ~22s remaining; got {ms}"
                );
            }
            other => panic!("expected a live next-run frame, got {other:?}"),
        }

        // Second beat: a *different* fresh interval runs a *second* frame — the push
        // re-arms every beat, not once, so a client's countdown never freezes at `0s`.
        observer.service_next_run("web", Some(Duration::from_secs(18)));
        match client.read::<Frame>() {
            Frame::Event(Event::ServiceNextRun { service, next_ms }) => {
                assert_eq!(service, "web");
                let ms = next_ms.expect("the second beat re-anchors afresh");
                assert!(
                    (17_000..=18_000).contains(&ms),
                    "the second frame carries the re-sampled ~18s; got {ms}"
                );
            }
            other => panic!("expected a second live next-run frame, got {other:?}"),
        }

        // A `None` report (the service disarmed) broadcasts a clearing frame.
        observer.service_next_run("web", None);
        assert_eq!(
            client.read::<Frame>(),
            Frame::Event(Event::ServiceNextRun {
                service: "web".into(),
                next_ms: None,
            }),
        );
        drop(host);
    }

    #[test]
    fn a_dead_client_is_pruned_and_never_blocks() {
        let (host, path, _rx, _dir) = started(&["web"]);
        let observer = host.reporter(Arc::new(NoopReporter), Arc::new(OrphanStash::default()));
        let mut live = TestClient::connect(&path);
        live.attach();
        {
            let mut dead = TestClient::connect(&path);
            dead.attach();
            assert_eq!(host.client_count(), 2, "both clients attached");
            // The dead client vanishes: its connection thread hits EOF and prunes it.
        }

        // The reporter call returns promptly (no back-pressure) and the live client
        // keeps receiving.
        observer.run_started("web");
        observer.run_ok("web", Duration::from_millis(5));
        assert_eq!(
            live.read::<Frame>(),
            Frame::Event(Event::RunStarted {
                service: "web".into(),
            })
        );
        assert_eq!(
            live.read::<Frame>(),
            Frame::Event(Event::RunOk {
                service: "web".into(),
                elapsed_ms: 5,
            })
        );
        // The dead client's slot is eventually gone.
        wait_until(|| host.client_count() == 1);
        drop(host);
    }

    #[test]
    fn every_operator_verb_muxes_one_service_into_the_control_receiver() {
        // Each command verb muxes into its `ServiceControl`, addressed with
        // `ControlScope::One` — ADR-0047 #8's carve-out for `afk top`: each copy is already
        // its own row with its own keys and the cursor is on exactly one, so a key must never
        // reach a row the cursor is not on, including one pressed on the **base** row of a
        // live pool, which is the whole shape the family rule would otherwise catch.
        let (host, path, rx, _dir) = started(&["bosse.0", "bosse.1"]);
        let mut client = TestClient::connect(&path);
        client.attach();

        let service = || "bosse.0".to_owned();
        for (command, verb) in [
            (Command::Start { service: service() }, "start"),
            (Command::Stop { service: service() }, "stop"),
            (Command::Restart { service: service() }, "restart"),
            (Command::Run { service: service() }, "run"),
            (Command::Abandon { service: service() }, "force"),
        ] {
            client.send(&Frame::Command(command.clone()));
            let request = recv_request(&rx);
            let muxed = match request.command {
                ServiceControl::Start { name, recipe: None } => ("start", name),
                ServiceControl::Stop(name) => ("stop", name),
                ServiceControl::Restart { name } => ("restart", name),
                ServiceControl::Run { name } => ("run", name),
                ServiceControl::Force(name) => ("force", name),
                other => panic!("{command:?} muxed into {other:?}"),
            };
            assert_eq!(muxed, (verb, service()), "{command:?}");
            assert_eq!(
                request.scope,
                ControlScope::One,
                "{command:?} on the base row must stop at the base row",
            );
        }
        drop(host);
    }

    /// Receives one control **request** (command + ack) within a bounded window — the
    /// ack-carrying twin of [`recv`], which drops the handle.
    fn recv_request(rx: &Receiver<ControlRequest>) -> ControlRequest {
        rx.recv_timeout(Duration::from_secs(2)).unwrap()
    }

    #[test]
    fn a_control_outcome_answers_only_the_client_that_pressed() {
        // A verb the supervisor resolves `NoOp` emits no event whatsoever, so the issuing
        // client's optimistic badge would tick forever — and a scripted `afk run <svc>` would
        // sit out its accept deadline for a command the daemon consciously refused (ADR-0079
        // §2a). The host awaits each outcome and answers `Meta::ControlNoOp` to the client
        // that pressed, and only it: no other applied the badge. Only `NoOp` is actionable —
        // a `Completed` verb settles through the event stream, and a request that dies
        // undispatched (the `Drop`-resolved `Undelivered`) says nothing either.
        let (host, path, rx, _dir) = started(&["lunchbox.develop"]);
        let mut presser = TestClient::connect(&path);
        presser.attach();
        let mut observer = TestClient::connect(&path);
        observer.attach();

        let service = || "lunchbox.develop".to_owned();
        for (command, outcome, answered) in [
            (
                Command::Start { service: service() },
                Some(LifecycleOutcome::NoOp),
                true,
            ),
            (
                Command::Run { service: service() },
                Some(LifecycleOutcome::NoOp),
                true,
            ),
            (
                Command::Abandon { service: service() },
                Some(LifecycleOutcome::NoOp),
                true,
            ),
            (
                Command::Stop { service: service() },
                Some(LifecycleOutcome::Completed),
                false,
            ),
            (Command::Restart { service: service() }, None, false),
            (
                Command::Run { service: service() },
                Some(LifecycleOutcome::Completed),
                false,
            ),
        ] {
            presser.send(&Frame::Command(command.clone()));
            let request = recv_request(&rx);
            match outcome {
                Some(outcome) => request
                    .ack
                    .unwrap_or_else(|| panic!("{command:?} carries an ack"))
                    .resolve(outcome),
                None => drop(request),
            }
            if answered {
                assert_eq!(
                    presser.read::<Frame>(),
                    Frame::Meta(Meta::ControlNoOp { service: service() }),
                    "{command:?} was declined and said so",
                );
            }
        }
        // Nothing else was sent to either client: the next frame each reads is a marker
        // event pushed behind every row above.
        let broadcast = host.reporter(Arc::new(NoopReporter), Arc::new(OrphanStash::default()));
        broadcast.service_armed("lunchbox.develop");
        for client in [&mut presser, &mut observer] {
            assert_eq!(
                client.read::<Frame>(),
                Frame::Event(Event::ServiceArmed { service: service() }),
            );
        }
        drop(host);
    }

    #[test]
    fn every_control_verbs_word_is_the_label_the_daemon_log_records() {
        // The two surfaces that spell an operator verb: the CLI word an operator types
        // (`ControlVerb::word`) and the label the daemon writes to its own transcript
        // (`command_label`, ADR-0065). They are what makes `afk stop <svc>` auditable as
        // `control from client #N: stop <svc>`, so they are asserted against each other over
        // the shared `ControlVerb::command` mapping rather than as two hand-written strings.
        // A qualified name, since that is what the daemon really knows a service by.
        let service = "lunchbox.develop";
        for verb in [
            ControlVerb::Start,
            ControlVerb::Stop,
            ControlVerb::Restart,
            ControlVerb::Run,
            ControlVerb::Abandon,
        ] {
            assert_eq!(
                command_label(&verb.command(service)),
                Some(format!("{} {service}", verb.word())),
                "the daemon log and the CLI disagree about `{}`",
                verb.word()
            );
        }
        // The daemon-wide controls a script sends are audited like the verbs.
        assert_eq!(command_label(&Command::Quit), Some("quit".to_owned()));
        // A read-only query is not a control, so it stays out of the audit.
        for query in [
            Command::Status,
            Command::Runs { service: None },
            Command::Doctor,
            Command::Validate,
        ] {
            assert_eq!(command_label(&query), None, "{query:?}");
        }
    }

    #[test]
    fn a_pushed_view_state_is_replayed_to_the_next_attach() {
        // At the daemon: a client's fold-state push is held in memory and replayed
        // on the *next* attach's snapshot — the half that makes a reconnect come back
        // expanded. Names the daemon never heard of ride through untouched (it stores the
        // blob opaquely; the restoring client makes them inert), and the second push wins
        // outright — one shared, last-writer-wins blob, no client identity.
        let (host, path, _rx, _dir) = started(&["web"]);
        let pushed = proto::ViewState {
            expanded: vec![
                "lunchbox".into(),
                "lunchbox.reports_📈_début".into(),
                "a-group-the-config-dropped".into(),
            ],
            peeked: vec!["web".into()],
            // The daemon stores the blob opaquely, the view flags included: it neither reads nor
            // rewrites them, so a client that pushed the grouped tree and the busy lens gets both
            // back.
            grouped: true,
            busy_only: true,
        };

        let mut first = TestClient::connect(&path);
        first.attach();
        first.send(&Frame::View(pushed.clone()));
        // The push is muxed on the connection's own thread, so wait for the registry to hold
        // it rather than racing the next connect.
        wait_until(|| lock(&host.shared).view_state.is_some());
        drop(first);

        let mut second = TestClient::connect(&path);
        second.hello(PROTO_VERSION);
        let _welcome: Handshake = second.read();
        match second.read::<Frame>() {
            Frame::Meta(Meta::Snapshot { view, .. }) => assert_eq!(
                view,
                Some(pushed),
                "the next attach is handed back exactly what was pushed"
            ),
            other => panic!("expected a snapshot, got {other:?}"),
        }

        // Last writer wins: the second client folds its own board, and a third attach reads
        // that — not a merge, not the first client's state.
        let overwritten = proto::ViewState {
            expanded: vec!["afkd".into()],
            peeked: Vec::new(),
            grouped: false,
            busy_only: false,
        };
        second.send(&Frame::View(overwritten.clone()));
        wait_until(|| lock(&host.shared).view_state.as_ref() == Some(&overwritten));

        let mut third = TestClient::connect(&path);
        third.hello(PROTO_VERSION);
        let _welcome: Handshake = third.read();
        match third.read::<Frame>() {
            Frame::Meta(Meta::Snapshot { view, .. }) => {
                assert_eq!(view, Some(overwritten), "the last push is the one held");
            }
            other => panic!("expected a snapshot, got {other:?}"),
        }
        drop(host);
    }

    #[test]
    fn a_control_command_while_quitting_reaches_the_supervisor_and_a_refusal_answers_it() {
        // ADR-0026: a quit serves or refuses each verb per service, so the host does not
        // refuse operator commands outright — the command reaches the supervisor, and when the
        // supervisor refuses it (that service's quit stage has begun) the issuing client is
        // told why with `Meta::ControlRefused`.
        let (host, path, rx, _dir) = started(&["afkd.develop.1"]);
        let observer = host.reporter(Arc::new(NoopReporter), Arc::new(OrphanStash::default()));
        let mut client = TestClient::connect(&path);
        client.attach();

        observer.draining();
        assert_eq!(client.read::<Frame>(), Frame::Meta(Meta::Quitting));

        client.send(&Frame::Command(Command::Start {
            service: "afkd.develop.1".into(),
        }));
        let request = recv_request(&rx);
        assert!(
            matches!(&request.command, ServiceControl::Start { name, .. } if name == "afkd.develop.1"),
        );
        // Stand in for the quitting supervisor's refusal.
        request
            .ack
            .expect("an awaited verb carries an ack")
            .resolve(LifecycleOutcome::Refused);
        assert_eq!(
            client.read::<Frame>(),
            Frame::Meta(Meta::ControlRefused {
                service: "afkd.develop.1".into(),
                message: "The daemon is shutting down".into(),
            })
        );
        drop(host);
    }

    #[test]
    fn afkd_status_this_run_reads_the_clock_afkd_tops_busy_badge_reads() {
        // Parity of two surfaces over one run in flight: `afk status`'s `this run` and `afk
        // top`'s Busy badge. Both clocks start on the one `run_started` the production wiring
        // fans out (the host's own stamp, and the status model's through the headless
        // reporter), so the two figures differ by no more than the time between the two reads.
        // Once the run ends, neither shows a run in flight.
        use crate::headless::{HeadlessReporter, InterruptInbox};
        use crate::status::StatusHandle;
        use afkd_wire::status::{current_run_ms, human_duration, render_status};

        let (host, path, _rx, dir) = started(&["web"]);
        let status = Arc::new(StatusHandle::new(
            dir.path().join("status.json"),
            Path::new("/h/.config/afkd/afkd.conf"),
            &["web".to_owned()],
        ));
        let headless = Arc::new(HeadlessReporter::new(
            Arc::new(InterruptInbox::new()),
            Arc::new(afkd_system::SignalListener::install().expect("install")),
            Arc::new(DaemonLog::disabled()),
            Arc::new(crate::headless::NoDialer),
        ));
        headless.set_status(Arc::clone(&status));
        host.set_status(status);
        let observer = host.reporter(headless, Arc::new(OrphanStash::default()));
        observer.service_armed("web");
        observer.run_started("web");
        std::thread::sleep(Duration::from_millis(30));

        // A fresh client per query, so no broadcast frame lands ahead of the answer.
        let this_run = || {
            let mut client = TestClient::connect(&path);
            client.attach();
            client.send(&Frame::Command(Command::Status));
            let Frame::Meta(Meta::Status { json, now_ms }) = client.read::<Frame>() else {
                panic!("the status query is answered");
            };
            let doc: serde_json::Value = serde_json::from_str(&json).expect("status json");
            (
                current_run_ms(&doc["services"][0], true, now_ms),
                json,
                now_ms,
            )
        };
        let badge = snapshot_service(&path, "web").busy_ms;
        let (current, json, now_ms) = this_run();
        let current = current.expect("a busy service has a run in flight");
        assert!(badge > 0, "the badge clock did not start");
        assert!(
            current.abs_diff(badge) < 1_000,
            "status reads {current}ms in flight, top's badge {badge}ms"
        );
        let report = render_status(Some(&json), Some(1), now_ms, None);
        let line = report
            .lines
            .iter()
            .find(|l| l.contains("web"))
            .expect("the service line");
        assert!(
            line.contains(&format!("this run {}", human_duration(current))),
            "{line:?}"
        );

        observer.run_ok("web", Duration::from_millis(30));
        assert_eq!(snapshot_service(&path, "web").busy_ms, 0, "top still busy");
        assert_eq!(this_run().0, None, "status still has a run in flight");
        drop(host);
    }

    #[test]
    fn a_draining_daemon_answers_read_only_queries_and_lanes_but_refuses_a_reload() {
        // The drain guard (ADR-0026). A read-only query has nothing to drop, and "what is it
        // doing / what has it run / can this host still run it / would this config still
        // load?" are fair questions of a daemon that is winding down — so all four are answered
        // ahead of the guard, the drain visible in the status document's own states. A quit
        // stops services band by band, so a lane whose band has not been reached still runs
        // work: the lane verb is served and broadcast. `Ctrl-R` is the one verb refused
        // outright — no reconcile runs against a draining supervisor.
        use std::sync::atomic::AtomicUsize;

        let home = tempfile::tempdir().unwrap();
        let status = Arc::new(crate::status::StatusHandle::new(
            home.path().join("status.json"),
            Path::new("/h/.config/afkd/afkd.conf"),
            &["lunchbox.develop".to_owned()],
        ));
        status.stopping("lunchbox.develop");
        let corpus = afkd_wire::testutil::run_corpus();
        let (_config_dir, config_path) = probeless_config();
        let reloads = Arc::new(AtomicUsize::new(0));
        let trigger = {
            let reloads = Arc::clone(&reloads);
            Triggers {
                reload: Arc::new(move || {
                    reloads.fetch_add(1, Ordering::SeqCst);
                }),
                ..Triggers::inert()
            }
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sock");
        let (sender, _rx) = control_channel();
        let host = SocketHost::start(
            &path,
            &sender,
            &trigger,
            &[],
            None,
            keeping_every_run(
                RunBases::kept(corpus.path().join(afkd_wire::paths::RUNS_LEAF)),
                &[],
            ),
            None,
        )
        .unwrap();
        host.set_status(status);
        host.set_config(&config_path, &PluginsRoot::default());
        let lane = "ops.媒体-gpu";
        let queues = QueueRegistry::new();
        queues.slot(lane).set_capacity(2);
        host.set_lanes(Arc::clone(&queues));
        let observer = host.reporter(Arc::new(NoopReporter), Arc::new(OrphanStash::default()));
        let mut client = TestClient::connect(&path);
        client.attach();

        observer.draining();
        assert_eq!(client.read::<Frame>(), Frame::Meta(Meta::Quitting));

        client.send(&Frame::Command(Command::Status));
        let Frame::Meta(Meta::Status { json, .. }) = client.read::<Frame>() else {
            panic!("a draining daemon still answers the status query");
        };
        assert!(
            json.contains(r#""state":"stopping""#),
            "the drain shows: {json}"
        );
        client.send(&Frame::Command(Command::Runs { service: None }));
        let Frame::Meta(Meta::Runs { json, .. }) = client.read::<Frame>() else {
            panic!("a draining daemon still answers the runs query");
        };
        assert!(
            json.contains("260905-101831-card-DW0mkCWQ-1"),
            "its own corpus: {json}"
        );
        client.send(&Frame::Command(Command::Doctor));
        assert!(matches!(
            client.read::<Frame>(),
            Frame::Meta(Meta::Doctor { .. })
        ));
        client.send(&Frame::Command(Command::Validate));
        assert!(matches!(
            client.read::<Frame>(),
            Frame::Meta(Meta::Validate { .. })
        ));
        client.send(&Frame::Command(Command::QueueCapacity {
            queue: lane.into(),
            capacity: 5,
        }));
        assert_eq!(
            client.read::<Frame>(),
            Frame::Meta(Meta::QueueCapacity {
                queue: lane.into(),
                capacity: 5,
            })
        );
        assert_eq!(queues.slot(lane).capacity(), 5, "the lane moved");

        client.send(&Frame::Command(Command::Reload));
        assert_eq!(
            client.read::<Frame>(),
            Frame::Meta(Meta::Error {
                message: "The daemon is shutting down".into(),
            })
        );
        assert_eq!(
            reloads.load(Ordering::SeqCst),
            0,
            "a mid-drain reload must not run the reconcile seam"
        );
        drop(host);
    }

    #[test]
    fn a_host_without_the_source_refuses_its_query() {
        // A host nobody handed the query's source to (a home path that did not resolve, or
        // any non-daemon host) answers `Meta::Error` with the reason — so the client prints a
        // diagnosis and exits 1, rather than waiting out its answer deadline on silence or
        // printing a table with nothing in it. With a run corpus, a service the daemon does not
        // have is its own reason, naming both spellings.
        let (bare, bare_path, _rx, _dir) = started(&[]);
        let corpus = afkd_wire::testutil::run_corpus();
        let runs_base = corpus.path().join(afkd_wire::paths::RUNS_LEAF);
        let (with_corpus, corpus_path, _corpus_rx, _corpus_dir) =
            started_with_runs(&[], RunBases::kept(runs_base.clone()));
        let no_config = "this daemon has no config to check".to_owned();
        for (path, command, message) in [
            (
                &bare_path,
                Command::Status,
                "this daemon has no status snapshot".to_owned(),
            ),
            (
                &bare_path,
                Command::Runs { service: None },
                afkd_wire::runs::RunsError::AnchorUnset.to_string(),
            ),
            (&bare_path, Command::Doctor, no_config.clone()),
            (&bare_path, Command::Validate, no_config),
            (
                &corpus_path,
                Command::Runs {
                    service: Some("lunchbox.absent".to_owned()),
                },
                afkd_wire::runs::RunsError::NoSuchService {
                    service: "lunchbox.absent".to_owned(),
                    path: runs_base.join("lunchbox.absent"),
                }
                .to_string(),
            ),
        ] {
            let mut client = TestClient::connect(path);
            client.attach();
            client.send(&Frame::Command(command.clone()));
            assert_eq!(
                client.read::<Frame>(),
                Frame::Meta(Meta::Error { message }),
                "{command:?}"
            );
        }
        drop(bare);
        drop(with_corpus);
    }

    #[test]
    fn a_runs_query_and_the_activity_seed_read_a_run_in_flight_off_the_live_base() {
        // A run that keeps no dir of its own runs under the daemon's live base: the served
        // listing carries it with the lane its `with queue` block waits on, whatever the
        // client's own temp dir holds, and the boot seed reads a service whose only run is
        // one in flight there.
        use afkd_wire::testutil::{split_corpus, CORPUS_SEGMENT, SPLIT_LANE, SPLIT_LIVE_ONLY};
        let (_state, _temp, bases) = split_corpus();
        let (host, path, _rx, _dir) = started_with_runs(&[], bases.clone());
        let mut client = TestClient::connect(&path);
        client.attach();
        client.send(&Frame::Command(Command::Runs {
            service: Some(CORPUS_SEGMENT.to_owned()),
        }));
        let Frame::Meta(Meta::Runs { json, .. }) = client.read::<Frame>() else {
            panic!("the query is answered with the run listing");
        };
        let rows = afkd_wire::runs::from_document(&json);
        assert_eq!(rows.len(), 3, "a run mid-copy lists once: {rows:?}");
        assert_eq!(rows[0].outcome, None, "{rows:?}");
        assert_eq!(rows[0].waiting.as_deref(), Some(SPLIT_LANE), "{rows:?}");
        drop(host);

        let boot = Instant::now();
        // The live-only service keeps only its failures, and its run in flight still seeds.
        let seed = boot_activity_seed(
            &keeping_every_run(bases.clone(), &[]),
            &seed_states(&[SPLIT_LIVE_ONLY]),
            boot,
        );
        assert!(
            seed.contains_key(SPLIT_LIVE_ONLY),
            "a run in flight is activity: {seed:?}"
        );
        assert!(
            boot_activity_seed(
                &keeping_every_run(
                    RunBases::kept(bases.kept.clone().expect("a kept base")),
                    &[SPLIT_LIVE_ONLY],
                ),
                &seed_states(&[SPLIT_LIVE_ONLY]),
                boot,
            )
            .is_empty(),
            "the kept base alone holds none of it",
        );
    }

    #[test]
    fn a_runs_query_is_answered_from_the_daemons_own_corpus() {
        // ADR-0079 §2d, two-sided over a real socket: a client attaches, asks `Command::Runs`,
        // and gets the daemon's own run listing back — the same rows the local reader folds
        // off that same disk, stamped with the daemon's clock. Driven over the shared
        // adversarial corpus, so a pool copy, a failed run and an unfinished one all cross.
        let corpus = afkd_wire::testutil::run_corpus();
        let runs_base = corpus.path().join(afkd_wire::paths::RUNS_LEAF);
        let (host, path, _rx, _dir) = started_with_runs(&[], RunBases::kept(runs_base.clone()));

        let before = afkd_wire::status::now_ms();
        let mut client = TestClient::connect(&path);
        client.attach();
        client.send(&Frame::Command(Command::Runs { service: None }));

        let Frame::Meta(Meta::Runs { json, now_ms }) = client.read::<Frame>() else {
            panic!("the query is answered with the run listing");
        };
        assert!(!json.contains('\n'), "the wire spelling is compact: {json}");
        assert_eq!(
            afkd_wire::runs::from_document(&json),
            afkd_wire::runs::collect(
                &RunBases::kept(runs_base),
                None,
                afkd_wire::runs::RUNS_LIMIT
            )
            .unwrap(),
            "the served rows are the ones the local reader folds off the same disk",
        );
        assert!(
            (before..=afkd_wire::status::now_ms()).contains(&now_ms),
            "the daemon's own clock rides with the listing: {now_ms}"
        );
        // Narrowing crosses too, and is resolved against the daemon's corpus, not the
        // client's.
        client.send(&Frame::Command(Command::Runs {
            service: Some(afkd_wire::testutil::CORPUS_QUALIFIED.to_owned()),
        }));
        let Frame::Meta(Meta::Runs { json, .. }) = client.read::<Frame>() else {
            panic!("a narrowed query is answered with the run listing");
        };
        let narrowed = afkd_wire::runs::from_document(&json);
        assert_eq!(narrowed.len(), 3, "{narrowed:?}");
        assert!(narrowed
            .iter()
            .all(|row| row.service == afkd_wire::testutil::CORPUS_SEGMENT));
        drop(host);
    }

    // --- ADR-0079 §2f: the served readiness pass -----------------------------------------

    /// A config file with **no** host requirement of any kind, in a fresh tempdir — so the
    /// pass this daemon runs against it spawns nothing, finishes in microseconds and yields
    /// the vacuously-ready empty report. The point of these cases is the refusal ladder and
    /// the framing, never the probes; `crates/cli/tests/e2e_doctor.rs` drives a config that
    /// really probes.
    fn probeless_config() -> (tempfile::TempDir, PathBuf) {
        crate::testconfig::write_tree(&[(
            "daemon.afk",
            "import \"afkd\"; import \"svc:manual\"\n\nnoop :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    $ true\n  }\n}\n",
        )])
    }

    #[test]
    fn the_doctor_query_alone_is_gated_on_an_open_endpoint() {
        // Cost 2, the endpoint gate: every other served query is a bounded file or memory
        // read, and the readiness pass **forks**. So a TCP endpoint whose `bind` opted out
        // with `password none` (`Auth::Open`) refuses it outright — while the two
        // authenticated transports run it, and the *other* queries on the very same open
        // endpoint are answered as they always were (ADR-0079 §2g: the gate is about forking,
        // not disclosure). Both halves matter: a gate that refused everything, or one simply
        // dropped, would each be a different bug.
        #[derive(Debug, PartialEq)]
        enum Answer {
            Doctor,
            Validate,
            Error(String),
        }
        enum Via {
            Open,
            Gated,
            Uds,
        }
        let (_config_dir, config_path) = probeless_config();
        let (open, open_addr, _open_rx, _open_dir) =
            started_tcp_auth(AuthPolicy::Open, &[], RunBases::default());
        open.set_config(&config_path, &PluginsRoot::default());
        let (gated, gated_addr, _gated_rx, gated_dir) = started_tcp("s3cret", &[]);
        gated.set_config(&config_path, &PluginsRoot::default());

        let mut open_client = TestClient::connect_tcp(open_addr);
        open_client.attach();
        let mut gated_client = TestClient::connect_tcp(gated_addr);
        gated_client.hello_with_password(PROTO_VERSION, "s3cret");
        let _welcome: Handshake = gated_client.read();
        assert!(matches!(
            gated_client.read::<Frame>(),
            Frame::Meta(Meta::Snapshot { .. })
        ));
        let mut local = TestClient::connect(&gated_dir.path().join("sock"));
        local.attach();

        for (via, command, want) in [
            (
                Via::Open,
                Command::Doctor,
                Answer::Error(
                    "this endpoint is unauthenticated (`password nil`), so it does not run \
                     readiness passes - gate it with a `bind { password }`"
                        .into(),
                ),
            ),
            (Via::Open, Command::Validate, Answer::Validate),
            (
                Via::Open,
                Command::Status,
                Answer::Error("this daemon has no status snapshot".into()),
            ),
            (Via::Gated, Command::Doctor, Answer::Doctor),
            (Via::Uds, Command::Doctor, Answer::Doctor),
        ] {
            let client = match via {
                Via::Open => &mut open_client,
                Via::Gated => &mut gated_client,
                Via::Uds => &mut local,
            };
            client.send(&Frame::Command(command.clone()));
            let got = match client.read::<Frame>() {
                Frame::Meta(Meta::Doctor { .. }) => Answer::Doctor,
                Frame::Meta(Meta::Validate { .. }) => Answer::Validate,
                Frame::Meta(Meta::Error { message }) => Answer::Error(message),
                other => panic!("{command:?} answered {other:?}"),
            };
            assert_eq!(got, want, "{command:?}");
        }
        drop(open);
        drop(gated);
    }

    #[test]
    fn a_pass_already_in_flight_refuses_a_second_query() {
        // D1, the single-flight guard: this is the one served query that executes, so at most
        // one pass runs at a time and a query arriving while one is in flight is refused
        // rather than queued. Driven at the seam — the guard pre-set as an in-flight pass
        // would leave it — and then **cleared**, so the refusal cannot pass vacuously on a
        // daemon that simply never answers.
        let (_config_dir, config_path) = probeless_config();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sock");
        let (sender, _rx) = control_channel();
        let host = SocketHost::start(
            &path,
            &sender,
            &Triggers::inert(),
            &[],
            None,
            RunCorpus::default(),
            None,
        )
        .unwrap();
        host.set_config(&config_path, &PluginsRoot::default());
        let running = Arc::clone(&lock(&host.shared).doctor_running);

        running.store(true, Ordering::SeqCst);
        let refusal = doctor_answer(&host.shared, false);
        assert_eq!(
            proto::from_line::<Frame>(refusal.trim_end()).unwrap(),
            Frame::Meta(Meta::Error {
                message: "a readiness pass is already running on this daemon".into(),
            })
        );
        assert!(
            running.load(Ordering::SeqCst),
            "a refused query leaves the in-flight pass's guard exactly as it found it"
        );

        running.store(false, Ordering::SeqCst);
        assert!(
            matches!(
                proto::from_line::<Frame>(doctor_answer(&host.shared, false).trim_end()).unwrap(),
                Frame::Meta(Meta::Doctor { .. })
            ),
            "the same call proceeds once the guard is clear",
        );
        // …and the pass released the guard before its answer came back, so the daemon is not
        // wedged into refusing forever.
        assert!(
            !running.load(Ordering::SeqCst),
            "the guard is clear by the time the pass's answer is back"
        );
        drop(host);
    }

    #[test]
    fn a_query_right_after_an_answer_is_served() {
        // The pass releases the guard before it hands its answer on, so a query the reader
        // serves at the instant an answer arrives is not refused as a pass still in flight.
        // Driven at the seam: `deliver` is that instant, and the second query runs inside it.
        let (_config_dir, config_path) = probeless_config();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sock");
        let (sender, _rx) = control_channel();
        let host = SocketHost::start(
            &path,
            &sender,
            &Triggers::inert(),
            &[],
            None,
            RunCorpus::default(),
            None,
        )
        .unwrap();
        host.set_config(&config_path, &PluginsRoot::default());
        let running = Arc::clone(&lock(&host.shared).doctor_running);

        running.store(true, Ordering::SeqCst);
        let mut second = None;
        finish_pass(
            ClearOnDrop(Arc::clone(&running)),
            || "first",
            |_first| second = Some(doctor_answer(&host.shared, false)),
        );
        let second = second.expect("the first answer was delivered");
        let second = proto::from_line::<Frame>(second.trim_end()).unwrap();
        assert!(
            matches!(second, Frame::Meta(Meta::Doctor { .. })),
            "a query right after an answer is served, not refused: {second:?}"
        );
        assert!(!running.load(Ordering::SeqCst));
        drop(host);
    }

    #[test]
    fn the_served_passes_discover_plugins_from_the_root_the_host_is_handed() {
        // `doctor` and `validate` discover under the root the daemon resolved at boot, never
        // the anchors the shell exported: a broken manifest under the handed root is the
        // doctor's refusal and a row of the validate card, each naming that manifest.
        let (_config_dir, config_path) = probeless_config();
        let (plugins_dir, manifest) = crate::testconfig::broken_plugins_root();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sock");
        let (sender, _rx) = control_channel();
        let host = SocketHost::start(
            &path,
            &sender,
            &Triggers::inert(),
            &[],
            None,
            RunCorpus::default(),
            None,
        )
        .unwrap();
        host.set_config(&config_path, &PluginsRoot::at(plugins_dir.path()));
        let shown = manifest.display().to_string();

        let doctor = proto::from_line::<Frame>(doctor_answer(&host.shared, false).trim_end());
        let Ok(Frame::Meta(Meta::Error { message })) = doctor else {
            panic!("a broken manifest refuses the readiness pass: {doctor:?}");
        };
        assert!(
            message.contains(&shown) && message.contains("with type `string`; a type is"),
            "the refusal names the handed root's manifest: {message}"
        );

        let validate = proto::from_line::<Frame>(validate_answer(&host.shared).trim_end());
        let Ok(Frame::Meta(Meta::Validate { json })) = validate else {
            panic!("the validate query answers with a card: {validate:?}");
        };
        assert!(
            json.contains(&shown) && json.contains("with type `string`; a type is"),
            "the card carries the handed root's manifest: {json}"
        );
        drop(host);
    }

    #[test]
    fn a_pass_releases_the_guard_when_it_panics_or_its_reader_is_gone() {
        let guard = Arc::new(AtomicBool::new(true));
        let delivered = AtomicBool::new(false);
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            finish_pass(
                ClearOnDrop(Arc::clone(&guard)),
                || -> () { panic!("a probe panicked") },
                |()| delivered.store(true, Ordering::SeqCst),
            );
        }));
        assert!(unwound.is_err());
        assert!(
            !delivered.load(Ordering::SeqCst),
            "a pass that panics delivers nothing"
        );
        assert!(
            !guard.load(Ordering::SeqCst),
            "a pass that panics still releases the guard"
        );

        // The reader gave up on the deadline: its receiver is gone and the send fails.
        guard.store(true, Ordering::SeqCst);
        let (tx, rx) = sync_channel(1);
        drop(rx);
        finish_pass(
            ClearOnDrop(Arc::clone(&guard)),
            || 1,
            |answer| {
                assert!(tx.send(answer).is_err());
            },
        );
        assert!(
            !guard.load(Ordering::SeqCst),
            "a pass whose reader gave up still releases the guard"
        );
    }

    #[test]
    fn every_failed_pass_has_its_own_answer() {
        // D1's failure arms at the pure seam, driven over real values: a config that no
        // longer builds (the daemon re-reads the file, so this is what a config deleted or
        // broken since boot produces) crosses its own sentence, and the deadline its own.
        let (config_dir, _config_path) = probeless_config();
        let gone = config_dir.path().join("gone.afk");
        let fault = || {
            crate::doctor(
                &gone,
                &crate::ProviderRegistry::builtin(),
                &MemoryCeilings::undetected(),
                false,
            )
            .unwrap_err()
        };
        assert_eq!(
            proto::from_line::<Frame>(pass_answer(Ok(Err(fault()))).trim_end()).unwrap(),
            Frame::Meta(Meta::Error {
                message: fault().to_string()
            }),
            "the config's own sentence crosses, not a generic failure"
        );

        assert_eq!(
            proto::from_line::<Frame>(
                pass_answer(Err(std::sync::mpsc::RecvTimeoutError::Timeout)).trim_end()
            )
            .unwrap(),
            Frame::Meta(Meta::Error {
                message: "the readiness pass did not finish within 20s".into(),
            })
        );
    }

    #[test]
    fn a_document_over_the_frame_cap_is_refused_by_size() {
        // The frame cap is a refusal, not a truncation: a line the client cannot decode would
        // be read as silence, which is the one thing worse than a named refusal. A
        // realistically-sized document still frames, so the bound is exercised from both
        // sides, for both served documents.
        let finding = |i: usize| crate::ProbeFinding {
            label: format!("probe-{i:04}"),
            target: Some("a-policy-name-of-realistic-length".to_owned()),
            outcome: crate::ProbeOutcome::NotReady,
            reason: "no confinement backend on this host · München".to_owned(),
        };
        let report = |n: usize| crate::ReadinessReport {
            findings: (0..n).map(finding).collect(),
        };
        let row = |i: usize| afkd_wire::card::CardRow {
            glyph: '✗',
            loc: format!("/home/u/.config/afkd/services/team/fragment-{i:04}.afk:42"),
            body: format!("Unknown step `run_agnt` in service `münchen.deploy-{i:04}`"),
            fix: "Did you mean `run_agent`?".to_owned(),
            block: String::new(),
            json: String::new(),
        };
        let card = |n: usize| afkd_wire::card::ValidateCard {
            config_path: "/home/u/.config/afkd/daemon.afk".to_owned(),
            rows: (0..n).map(row).collect(),
            n_errors: n,
            stopped_early: false,
            subject: "/home/u/.config/afkd/daemon.afk".to_owned(),
            k_files: n,
            files: Vec::new(),
        };
        let frame = |line: &str| proto::from_line::<Frame>(line.trim_end()).unwrap();
        let refusal = |what: &str, size: usize| {
            Frame::Meta(Meta::Error {
                message: format!(
                    "the {what} is {size} bytes, over the wire's {MAX_LINE}-byte frame limit"
                ),
            })
        };

        assert!(matches!(
            frame(&report_answer(&report(50))),
            Frame::Meta(Meta::Doctor { .. })
        ));
        let huge = report(1_000);
        assert_eq!(
            frame(&report_answer(&huge)),
            refusal(
                "readiness report",
                afkd_wire::doctor::to_document(&huge).len()
            )
        );
        assert!(matches!(
            frame(&card_answer(&card(50))),
            Frame::Meta(Meta::Validate { .. })
        ));
        let huge = card(1_000);
        assert_eq!(
            frame(&card_answer(&huge)),
            refusal("findings card", afkd_wire::card::to_document(&huge).len())
        );
    }

    // --- ADR-0079 §2g: the served config validation ---------------------------------------

    /// A host wired to a **real** [`QueueRegistry`] holding `lanes` at the given capacities —
    /// the daemon's own arrangement (`run_headless` calls `set_lanes` with the retained
    /// registry), so these tests drive the production routing rather than a stub.
    fn started_with_lanes(
        lanes: &[(&str, usize)],
    ) -> (SocketHost, PathBuf, Arc<QueueRegistry>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sock");
        let (sender, _rx) = control_channel();
        let host = SocketHost::start(
            &path,
            &sender,
            &Triggers::inert(),
            &[],
            None,
            RunCorpus::default(),
            None,
        )
        .unwrap();
        let queues = QueueRegistry::new();
        for (name, capacity) in lanes {
            queues.slot(name).set_capacity(*capacity);
        }
        host.set_lanes(Arc::clone(&queues));
        (host, path, queues, dir)
    }

    #[test]
    fn a_lane_request_answers_every_client_the_capacity_it_ends_up_with() {
        // The client owns no bound — it sends `current ± 1` raw and may be showing a stale
        // number — so the daemon clamps into `0..=MAX_QUEUE_CAPACITY` and answers with what
        // the lane *holds*, read back off the slot, never with what was asked for. A press at
        // the **cap** is therefore a no-op that still flashes. `0` passes straight through
        // (ADR-0079 §2h): the lane is paused. The answer is a **broadcast**, not a reply to
        // the asker, so a second dashboard's next `+` starts from the truth too.
        let lane = "ops.媒体-gpu";
        let (host, path, queues, _dir) = started_with_lanes(&[(lane, 1)]);
        let slot = queues.slot(lane);
        let mut client = TestClient::connect(&path);
        client.attach();
        let mut bystander = TestClient::connect(&path);
        bystander.attach();

        let max = afkd_lang::MAX_QUEUE_CAPACITY as u32;
        for (asked, want) in [
            (2, 2),
            (0, 0),
            (max + 1, max),
            (u32::MAX, max),
            (max, max),
            (1, 1),
        ] {
            client.send(&Frame::Command(Command::QueueCapacity {
                queue: lane.into(),
                capacity: asked,
            }));
            let answer = Frame::Meta(Meta::QueueCapacity {
                queue: lane.into(),
                capacity: want,
            });
            assert_eq!(
                client.read::<Frame>(),
                answer,
                "asking for {asked} answers the effective {want}"
            );
            assert_eq!(
                bystander.read::<Frame>(),
                answer,
                "the bystander is told too"
            );
            assert_eq!(slot.capacity(), want as usize, "asked {asked}");
        }
        drop(host);
    }

    #[test]
    fn a_lane_request_calls_the_lane_set_hook_once_unless_the_lane_is_unknown() {
        let lane = "ops.媒体-gpu";
        let (host, path, _queues, _dir) = started_with_lanes(&[(lane, 1)]);
        let told = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        {
            let told = Arc::clone(&told);
            host.on_lane_set(move || {
                told.fetch_add(1, Ordering::SeqCst);
            });
        }
        let mut client = TestClient::connect(&path);
        client.attach();

        for (n, asked) in [2, 0, 5].into_iter().enumerate() {
            client.send(&Frame::Command(Command::QueueCapacity {
                queue: lane.into(),
                capacity: asked,
            }));
            // The broadcast precedes the hook, so the hook is waited for.
            let answer = client.read::<Frame>();
            assert!(
                matches!(answer, Frame::Meta(Meta::QueueCapacity { .. })),
                "{answer:?}"
            );
            wait_until(|| told.load(Ordering::SeqCst) == n + 1);
        }
        assert_eq!(told.load(Ordering::SeqCst), 3, "once per command");

        client.send(&Frame::Command(Command::QueueCapacity {
            queue: "nowhere".into(),
            capacity: 1,
        }));
        let refused = client.read::<Frame>();
        assert!(
            !matches!(refused, Frame::Meta(Meta::QueueCapacity { .. })),
            "an unknown lane is refused: {refused:?}"
        );
        assert_eq!(
            told.load(Ordering::SeqCst),
            3,
            "no hook for an unknown lane"
        );
        drop(host);
    }

    #[test]
    fn the_snapshot_and_the_lanes_broadcast_read_the_declared_lanes() {
        // One table, read off the real registry: every declared lane at its slot's counts,
        // sorted, and never a slot no config declares, however busy. The snapshot reads it at
        // attach; the broadcast sends it only when it changed, and once more after an attach
        // whose snapshot read a table the last broadcast did not carry.
        let declared = |name: &str, capacity| afkd_lang::Queue {
            name: name.to_owned(),
            namespace: String::new(),
            capacity,
            line: 1,
            file: PathBuf::new(),
            order: 0,
        };
        let lane = |name: &str, capacity, held, waiting| LaneState {
            name: name.to_owned(),
            capacity,
            held,
            waiting,
            declared: capacity,
        };
        let snapshot_lanes = |client: &mut TestClient| {
            client.hello(PROTO_VERSION);
            let _welcome: Handshake = client.read();
            match client.read::<Frame>() {
                Frame::Meta(Meta::Snapshot { lanes, .. }) => lanes,
                other => panic!("not a snapshot: {other:?}"),
            }
        };
        let queues = QueueRegistry::new();
        queues.apply_capacity(&[declared("重い.heavy", 1), declared("gpu", 2)]);
        let ghost = queues.slot("ghost");
        let _ghost_held = ghost.hold();
        let (host, path, _rx, _dir) = started(&[]);
        host.set_lanes(Arc::clone(&queues));

        let mut client = TestClient::connect(&path);
        assert_eq!(
            snapshot_lanes(&mut client),
            Some(vec![lane("gpu", 2, 0, 0), lane("重い.heavy", 1, 0, 0)])
        );

        let heavy = queues.existing("重い.heavy").expect("a declared lane");
        let held = heavy.hold();
        let table = vec![lane("gpu", 2, 0, 0), lane("重い.heavy", 1, 1, 0)];
        host.broadcast_lanes();
        assert_eq!(
            client.read::<Frame>(),
            Frame::Meta(Meta::Lanes {
                lanes: table.clone()
            })
        );
        // Unchanged, so nothing: the next frame is the sentinel sent after it.
        host.broadcast_lanes();
        host.broadcast_queue_capacity("gpu", 2);
        assert!(
            matches!(
                client.read::<Frame>(),
                Frame::Meta(Meta::QueueCapacity { .. })
            ),
            "an unchanged table was sent again"
        );

        // A late attach reading the table everyone holds needs nothing re-sent.
        let mut late_client = TestClient::connect(&path);
        assert_eq!(snapshot_lanes(&mut late_client), Some(table.clone()));
        host.broadcast_lanes();
        host.broadcast_queue_capacity("gpu", 2);
        for reader in [&mut client, &mut late_client] {
            assert!(matches!(
                reader.read::<Frame>(),
                Frame::Meta(Meta::QueueCapacity { .. })
            ));
        }

        // One whose snapshot caught a reading that is gone by the tick is sent the table
        // again, though it equals the last broadcast, and so is everyone else.
        let gpu = queues.existing("gpu").expect("a declared lane");
        let passing = gpu.hold();
        let mut caught = TestClient::connect(&path);
        assert_eq!(
            snapshot_lanes(&mut caught),
            Some(vec![lane("gpu", 2, 1, 0), lane("重い.heavy", 1, 1, 0)])
        );
        drop(passing);
        host.broadcast_lanes();
        for reader in [&mut client, &mut late_client, &mut caught] {
            assert_eq!(
                reader.read::<Frame>(),
                Frame::Meta(Meta::Lanes {
                    lanes: table.clone()
                })
            );
        }
        drop(held);
        host.broadcast_lanes();
        assert_eq!(
            client.read::<Frame>(),
            Frame::Meta(Meta::Lanes {
                lanes: vec![lane("gpu", 2, 0, 0), lane("重い.heavy", 1, 0, 0)]
            })
        );
        drop(host);

        // A host with no registry reports no table, and broadcasts none.
        let (bare, path, _rx, _dir) = started(&[]);
        let mut client = TestClient::connect(&path);
        assert_eq!(snapshot_lanes(&mut client), None);
        bare.broadcast_lanes();
        bare.broadcast_queue_capacity("gpu", 2);
        assert!(matches!(
            client.read::<Frame>(),
            Frame::Meta(Meta::QueueCapacity { .. })
        ));
    }

    #[test]
    fn a_late_attach_is_seeded_with_the_latest_sample_after_its_snapshot() {
        // ADR-0080's two fan-out halves on a real host. A client already attached hears each
        // reading live; a client attaching between ticks is seeded with the latest one, so
        // its strip is populated at attach rather than blank for a cadence.
        //
        // The **ordering** is the load-bearing part: the seed goes strictly after the
        // `Snapshot`, because a client's `classify_snapshot` treats anything other than a
        // snapshot immediately after the `Welcome` as a protocol breach (the mechanism is
        // `top::tests::classify_snapshot_accepts_snapshot_and_rejects_others`). So the late
        // attacher's frames are read here in order and asserted one by one.
        let (host, path, _rx, _dir) = started(&["web"]);
        let mut watching = TestClient::connect(&path);
        watching.attach();

        let sample = afkd_system::hostload::HostLoad {
            cpu_pct: 38,
            mem_used: 10_415_140_044,
            mem_total: 16 * 1024 * 1024 * 1024,
            rx_bps: 1_258_291,
            tx_bps: 90_112,
        };
        host.broadcast_host_load(sample);
        let want = Frame::Meta(Meta::HostLoad {
            cpu_pct: 38,
            mem_used: 10_415_140_044,
            mem_total: 16 * 1024 * 1024 * 1024,
            rx_bps: 1_258_291,
            tx_bps: 90_112,
        });
        assert_eq!(
            watching.read::<Frame>(),
            want,
            "an attached client hears the reading live"
        );

        // The late attacher: Welcome, then the Snapshot, then the retained reading.
        let mut late = TestClient::connect(&path);
        late.hello(PROTO_VERSION);
        let _welcome: Handshake = late.read();
        assert!(
            matches!(late.read::<Frame>(), Frame::Meta(Meta::Snapshot { .. })),
            "the snapshot is still the very next frame after the welcome"
        );
        assert_eq!(
            late.read::<Frame>(),
            want,
            "…and the retained reading follows it, so the strip is not blank at attach"
        );

        // A second reading replaces the first: the seed is a snapshot, not a backlog.
        host.broadcast_host_load(afkd_system::hostload::HostLoad {
            cpu_pct: 100,
            ..sample
        });
        let mut later = TestClient::connect(&path);
        later.attach();
        assert_eq!(
            later.read::<Frame>(),
            Frame::Meta(Meta::HostLoad {
                cpu_pct: 100,
                mem_used: 10_415_140_044,
                mem_total: 16 * 1024 * 1024 * 1024,
                rx_bps: 1_258_291,
                tx_bps: 90_112,
            }),
            "the newest reading is the one seeded"
        );
        drop(host);
    }

    #[test]
    fn an_unknown_lane_is_refused_to_the_asker_alone_and_mints_nothing() {
        // Unreachable from the dashboard (its `+` is gated on the selected card naming a
        // lane), reachable from a scripted client: a lane no service declares is answered
        // `Meta::Error` on the asking connection, nothing is broadcast, and — the reason the
        // registry needed a non-minting lookup at all — no phantom lane is created.
        let lane = "ops.媒体-gpu";
        let (host, path, queues, _dir) = started_with_lanes(&[(lane, 1)]);
        let mut asker = TestClient::connect(&path);
        asker.attach();
        let mut bystander = TestClient::connect(&path);
        bystander.attach();

        asker.send(&Frame::Command(Command::QueueCapacity {
            queue: "ops.ghost".into(),
            capacity: 4,
        }));
        assert_eq!(
            asker.read::<Frame>(),
            Frame::Meta(Meta::Error {
                message: "Queue ops.ghost does not exist".into(),
            })
        );
        assert!(
            queues.existing("ops.ghost").is_none(),
            "the refusal minted no lane"
        );
        // The bystander heard nothing — the next frame it reads is the *real* change below,
        // not the refusal, which is what "answered to the asker alone" means.
        asker.send(&Frame::Command(Command::QueueCapacity {
            queue: lane.into(),
            capacity: 2,
        }));
        assert_eq!(
            bystander.read::<Frame>(),
            Frame::Meta(Meta::QueueCapacity {
                queue: lane.into(),
                capacity: 2,
            })
        );
        drop(host);
    }

    #[test]
    fn the_attach_snapshot_reads_each_lane_off_the_live_registry() {
        // The read-through rule: `queue_capacity` is stamped on the way *out* of the
        // registry, from the live slot and never from the config — so a client attaching
        // **after** somebody's `+` seeds the runtime number and its own first press moves
        // from that. A lane-less card, and a lane with no live slot, both stay at the
        // "the daemon sent none" `None` the info view renders as the bare lane.
        let lane = "ops.媒体-gpu";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sock");
        let (sender, _rx) = control_channel();
        let seed: Vec<ServiceState> = [
            ("encode", lane),
            ("thumbs", lane),
            ("mailer", "ops.未来"), // declared by nothing this daemon built: no live slot
            ("solo", ""),
        ]
        .into_iter()
        .map(|(name, queue)| ServiceState {
            queue: queue.to_owned(),
            // The config-derived seed never carries a capacity (`headless::service_state`
            // spells `None`); everything below has to come off the registry.
            queue_capacity: None,
            ..service_state_seed(name)
        })
        .collect();
        let host = SocketHost::start(
            &path,
            &sender,
            &Triggers::inert(),
            &seed,
            None,
            RunCorpus::default(),
            None,
        )
        .unwrap();
        let queues = QueueRegistry::new();
        queues.slot(lane).set_capacity(3);
        host.set_lanes(Arc::clone(&queues));

        let mut client = TestClient::connect(&path);
        client.hello(PROTO_VERSION);
        let _welcome: Handshake = client.read();
        let Frame::Meta(Meta::Snapshot { services, .. }) = client.read::<Frame>() else {
            panic!("the attach replays a snapshot");
        };
        let capacity = |name: &str| {
            services
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("no `{name}` in the snapshot"))
                .queue_capacity
        };
        assert_eq!(
            capacity("encode"),
            Some(3),
            "the live lane's capacity, not the config's"
        );
        assert_eq!(
            capacity("thumbs"),
            Some(3),
            "…and the same for every member"
        );
        assert_eq!(
            capacity("mailer"),
            None,
            "a lane with no live slot sends none"
        );
        assert_eq!(capacity("solo"), None, "a lane-less card sends none");

        // Move the lane at runtime and attach a *second* client: it reads the new number,
        // which is the whole point of stamping on the way out rather than storing it.
        queues.slot(lane).set_capacity(1);
        let mut late_client = TestClient::connect(&path);
        late_client.hello(PROTO_VERSION);
        let _welcome: Handshake = late_client.read();
        let Frame::Meta(Meta::Snapshot { services, .. }) = late_client.read::<Frame>() else {
            panic!("the attach replays a snapshot");
        };
        assert_eq!(
            services
                .iter()
                .find(|s| s.name == "encode")
                .map(|s| s.queue_capacity),
            Some(Some(1)),
            "a late attach reads the runtime capacity"
        );

        // A card whose lane a reload **removed**: the registry entry keeps whatever capacity it
        // last carried (the `changed` merge writes the fresh `queue` and nothing else), so the
        // stamp has to be unconditional or the stale number would ride out beside an empty
        // lane and the info view would suffix a row it is not even drawing.
        {
            let mut inner = lock(&host.shared);
            let entry = inner
                .services
                .iter_mut()
                .find(|s| s.name == "encode")
                .expect("the seed holds it");
            entry.queue = String::new();
            entry.queue_capacity = Some(9);
        }
        let mut unlaned = TestClient::connect(&path);
        unlaned.hello(PROTO_VERSION);
        let _welcome: Handshake = unlaned.read();
        let Frame::Meta(Meta::Snapshot { services, .. }) = unlaned.read::<Frame>() else {
            panic!("the attach replays a snapshot");
        };
        assert_eq!(
            services
                .iter()
                .find(|s| s.name == "encode")
                .map(|s| s.queue_capacity),
            Some(None),
            "a card that left its lane crosses no stale capacity"
        );
        drop(host);
    }

    #[test]
    fn client_attach_control_and_detach_are_logged() {
        // ADR-0065: a client's attach (with its auth), each control command it sends (named
        // with the client id), and its detach are recorded in the daemon log. Drive the real
        // socket+client harness with a host whose registry carries a `DaemonLog` over a
        // tempdir home, then read the file back.
        let home = tempfile::tempdir().unwrap();
        let daemon = Arc::new(DaemonLog::start(
            home.path(),
            crate::LogFormat::Console,
            Arc::new(afkd_system::SystemLogClock::new()),
        ));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sock");
        let (sender, _rx) = control_channel();
        let host = SocketHost::start(
            &path,
            &sender,
            &Triggers::inert(),
            &[],
            None,
            RunCorpus::default(),
            Some(daemon),
        )
        .unwrap();

        let mut client = TestClient::connect(&path);
        client.attach();
        client.send(&Frame::Command(Command::Reload));
        // Close the connection so the server sees EOF and records the detach.
        drop(client);

        let log = home.path().join("daemon.log");
        // The detach is the last of the three lines, so waiting for it proves all landed.
        // Unlike the refusal, this line is written *after* the client is gone, so the test
        // has no frame left to block on and the wait re-reads the file — the one condition
        // `wait_until` spins over I/O rather than an in-memory read.
        wait_until(|| fs::read_to_string(&log).is_ok_and(|b| b.contains("detached")));
        let body = fs::read_to_string(&log).unwrap();
        assert!(
            body.contains("client #0: attached (none)"),
            "attach (auth none) logged: {body}"
        );
        assert!(
            body.contains("control from client #0: reload"),
            "the control command is logged with the client id: {body}"
        );
        assert!(
            body.contains("client #0: detached"),
            "detach logged: {body}"
        );
        drop(host);
    }

    /// A host over a tempdir home with a `DaemonLog`, its quit trigger counting into the
    /// returned counter, and the home (kept for `daemon.log`), socket dir and socket path.
    fn audited_host(
        lanes: Option<Arc<QueueRegistry>>,
    ) -> (
        SocketHost,
        Arc<std::sync::atomic::AtomicUsize>,
        tempfile::TempDir,
        tempfile::TempDir,
        PathBuf,
    ) {
        let home = tempfile::tempdir().unwrap();
        let daemon = Arc::new(DaemonLog::start(
            home.path(),
            crate::LogFormat::Console,
            Arc::new(afkd_system::SystemLogClock::new()),
        ));
        let quits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let triggers = Triggers {
            quit: {
                let quits = Arc::clone(&quits);
                Arc::new(move || {
                    quits.fetch_add(1, Ordering::SeqCst);
                })
            },
            ..Triggers::inert()
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sock");
        let (sender, _rx) = control_channel();
        let host = SocketHost::start(
            &path,
            &sender,
            &triggers,
            &[],
            None,
            RunCorpus::default(),
            Some(daemon),
        )
        .unwrap();
        if let Some(lanes) = lanes {
            host.set_lanes(lanes);
        }
        (host, quits, home, dir, path)
    }

    /// The `control from client` lines of `home`'s `daemon.log`, once `want` of them landed.
    fn audited(home: &Path, want: usize) -> Vec<String> {
        let lines = || -> Vec<String> {
            fs::read_to_string(home.join("daemon.log"))
                .unwrap_or_default()
                .lines()
                .filter_map(|l| {
                    l.split_once("control from client ")
                        .map(|(_, c)| c.to_owned())
                })
                .collect()
        };
        wait_until(|| lines().len() >= want);
        lines()
    }

    #[test]
    fn a_quit_command_runs_the_quit_trigger_and_is_audited() {
        // A script's `afkd.quit()` reaches the daemon as a wire `quit`, which raises the
        // same request a SIGTERM's drain answers. It is a control, so the transcript records
        // it as it does a reload, and a quit already under way serves a second one too,
        // with no refusal: it changes nothing, and the drain's own `Quitting` answers it.
        let (host, quits, home, _dir, path) = audited_host(None);
        let observer = host.reporter(Arc::new(NoopReporter), Arc::new(OrphanStash::default()));
        let mut client = TestClient::connect(&path);
        client.attach();
        client.send(&Frame::Command(Command::Quit));
        wait_until(|| quits.load(Ordering::SeqCst) == 1);

        observer.draining();
        assert_eq!(client.read::<Frame>(), Frame::Meta(Meta::Quitting));
        client.send(&Frame::Command(Command::Quit));
        wait_until(|| quits.load(Ordering::SeqCst) == 2);
        // The second quit, sent into a drain, is answered to its asker alone: no broadcast
        // follows it, so a script's quit call would otherwise hear nothing.
        assert_eq!(client.read::<Frame>(), Frame::Meta(Meta::Quitting));
        // A status query behind it answers next: nothing else was written back.
        client.send(&Frame::Command(Command::Status));
        assert!(
            matches!(client.read::<Frame>(), Frame::Meta(Meta::Error { message }) if message == "this daemon has no status snapshot")
        );

        assert_eq!(audited(home.path(), 2), ["#0: quit", "#0: quit"]);
        drop(host);
    }

    #[test]
    fn a_quit_sent_before_any_drain_is_answered_by_the_drains_own_broadcast() {
        // Only a quit into a drain already under way is answered directly: the first one's
        // answer is the broadcast, which a one-shot client reads as it reads any live frame.
        let (host, quits, _home, _dir, path) = audited_host(None);
        let observer = host.reporter(Arc::new(NoopReporter), Arc::new(OrphanStash::default()));
        let mut client = TestClient::connect(&path);
        client.hello_oneshot();
        let _welcome: Handshake = client.read();
        client.send(&Frame::Command(Command::Quit));
        wait_until(|| quits.load(Ordering::SeqCst) == 1);
        client.send(&Frame::Command(Command::Status));
        assert!(
            matches!(client.read::<Frame>(), Frame::Meta(Meta::Error { .. })),
            "nothing answered the first quit but the drain's own broadcast"
        );
        observer.draining();
        assert_eq!(client.read::<Frame>(), Frame::Meta(Meta::Quitting));
        drop(host);
    }

    #[test]
    fn a_one_shot_client_is_welcomed_and_served_with_no_snapshot() {
        // The `Hello`'s `oneshot` flag spares the client the whole service list, which no cap
        // bounds: the `Welcome` is followed by the answer to its first command, and the client
        // is registered all the same, so a broadcast reaches it.
        let (host, path, _rx, _dir) = started(&["web", "worker"]);
        let mut client = TestClient::connect(&path);
        client.hello_oneshot();
        assert!(matches!(
            client.read::<Handshake>(),
            Handshake::Welcome { .. }
        ));
        client.send(&Frame::Command(Command::Status));
        assert!(
            matches!(client.read::<Frame>(), Frame::Meta(Meta::Error { message }) if message == "this daemon has no status snapshot"),
            "the next frame after the welcome answers the command: no snapshot before it"
        );
        let broadcast = host.reporter(Arc::new(NoopReporter), Arc::new(OrphanStash::default()));
        broadcast.service_armed("web");
        assert_eq!(
            client.read::<Frame>(),
            Frame::Event(Event::ServiceArmed {
                service: "web".into()
            }),
            "a one-shot client is registered for the live frames"
        );
        // A dashboard attaching beside it is still seeded.
        let mut dashboard = TestClient::connect(&path);
        dashboard.attach();
        drop(host);
    }

    /// A host over a tempdir home with a `DaemonLog`, seeded with each `(name, state)`; also
    /// the control receiver, the home (for `daemon.log`), the socket dir and the socket path.
    fn seeded_audited(
        seed: &[(&str, &str)],
    ) -> (
        SocketHost,
        Receiver<ControlRequest>,
        tempfile::TempDir,
        tempfile::TempDir,
        PathBuf,
    ) {
        let home = tempfile::tempdir().unwrap();
        let daemon = Arc::new(DaemonLog::start(
            home.path(),
            crate::LogFormat::Console,
            Arc::new(afkd_system::SystemLogClock::new()),
        ));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sock");
        let (sender, rx) = control_channel();
        let states: Vec<ServiceState> = seed
            .iter()
            .map(|(name, state)| ServiceState {
                state: (*state).to_owned(),
                ..service_state_seed(name)
            })
            .collect();
        let host = SocketHost::start(
            &path,
            &sender,
            &Triggers::inert(),
            &states,
            None,
            RunCorpus::default(),
            Some(daemon),
        )
        .unwrap();
        (host, rx, home, dir, path)
    }

    #[test]
    fn a_one_shot_verb_is_answered_with_its_copies_ahead_of_their_events() {
        // The daemon resolves a one-shot client's operand itself: a base name with two copies
        // is answered `ControlTaken` naming each with its state, its bits and whether it was
        // already where the verb takes it, queued before the dispatch can cause a frame, and
        // each copy is dispatched, the already one included. An unknown name is answered
        // `UnknownService`, dispatches nothing and writes no `control from client` line.
        let family = "lunchbox.develop";
        let copy = format!("{family}.1");
        let (host, rx, home, _dir, path) = seeded_audited(&[
            (family, "stopped"),
            (&copy, "busy"),
            ("lunchbox.other", "armed"),
        ]);
        let mut client = TestClient::connect(&path);
        client.hello_oneshot();
        let _welcome: Handshake = client.read();

        client.send(&Frame::Command(Command::Stop {
            service: family.into(),
        }));
        let taken = |already: [bool; 2]| {
            Frame::Meta(Meta::ControlTaken {
                service: family.into(),
                copies: vec![
                    ControlCopy {
                        name: family.into(),
                        state: "stopped".into(),
                        already: already[0],
                        ..ControlCopy::default()
                    },
                    ControlCopy {
                        name: copy.clone(),
                        state: "busy".into(),
                        already: already[1],
                        ..ControlCopy::default()
                    },
                ],
            })
        };
        assert_eq!(client.read::<Frame>(), taken([true, false]));
        // Both copies were dispatched, in family order, each as its own request, and each
        // declined copy answers on its own.
        for (name, declined) in [(family, true), (copy.as_str(), false)] {
            let request = recv_request(&rx);
            assert!(
                matches!(&request.command, ServiceControl::Stop(n) if n == name),
                "{:?}",
                request.command
            );
            if declined {
                request
                    .ack
                    .expect("an awaited verb carries an ack")
                    .resolve(LifecycleOutcome::NoOp);
                assert_eq!(
                    client.read::<Frame>(),
                    Frame::Meta(Meta::ControlNoOp {
                        service: family.into()
                    })
                );
            }
        }

        // The same verbs read their `already` off each copy's own state.
        client.send(&Frame::Command(Command::Start {
            service: family.into(),
        }));
        assert_eq!(
            client.read::<Frame>(),
            Frame::Meta(Meta::ControlTaken {
                service: family.into(),
                copies: vec![
                    ControlCopy {
                        name: family.into(),
                        state: "stopped".into(),
                        ..ControlCopy::default()
                    },
                    ControlCopy {
                        name: copy.clone(),
                        state: "busy".into(),
                        already: true,
                        ..ControlCopy::default()
                    },
                ],
            })
        );
        drop(recv_request(&rx));
        drop(recv_request(&rx));

        // An unknown name, and then a verb whose line tells the log apart.
        client.send(&Frame::Command(Command::Stop {
            service: "lunchbox.nope".into(),
        }));
        assert_eq!(
            client.read::<Frame>(),
            Frame::Meta(Meta::UnknownService {
                service: "lunchbox.nope".into()
            })
        );
        client.send(&Frame::Command(Command::Run {
            service: "lunchbox.other".into(),
        }));
        assert!(matches!(
            client.read::<Frame>(),
            Frame::Meta(Meta::ControlTaken { .. })
        ));
        assert!(
            matches!(&recv_request(&rx).command, ServiceControl::Run { name } if name == "lunchbox.other"),
            "the unknown name dispatched nothing: the next request is the run's"
        );
        // One line per dispatched copy, none for the unknown name between them.
        assert_eq!(
            audited(home.path(), 5),
            [
                format!("#0: stop {family}"),
                format!("#0: stop {copy}"),
                format!("#0: start {family}"),
                format!("#0: start {copy}"),
                "#0: run lunchbox.other".to_owned(),
            ]
        );
        drop(host);
    }

    #[test]
    fn a_dashboard_connection_keeps_its_per_card_protocol() {
        // The family answer is the one-shot's: a dashboard, which resolves each card itself,
        // sends one command per card and hears only the `NoOp` of a declined one.
        let (host, rx, _home, _dir, path) = seeded_audited(&[("lunchbox.develop", "stopped")]);
        let mut client = TestClient::connect(&path);
        client.attach();
        client.send(&Frame::Command(Command::Stop {
            service: "lunchbox.develop".into(),
        }));
        recv_request(&rx)
            .ack
            .expect("an awaited verb carries an ack")
            .resolve(LifecycleOutcome::NoOp);
        assert_eq!(
            client.read::<Frame>(),
            Frame::Meta(Meta::ControlNoOp {
                service: "lunchbox.develop".into()
            })
        );
        // Not even an unknown name is answered by name: it is dispatched and declined.
        client.send(&Frame::Command(Command::Stop {
            service: "lunchbox.nope".into(),
        }));
        recv_request(&rx)
            .ack
            .expect("an awaited verb carries an ack")
            .resolve(LifecycleOutcome::NoOp);
        assert_eq!(
            client.read::<Frame>(),
            Frame::Meta(Meta::ControlNoOp {
                service: "lunchbox.nope".into()
            })
        );
        drop(host);
    }

    #[test]
    fn a_lanes_query_reads_the_live_table_to_its_asker_alone() {
        // The lane table without the snapshot: a one-shot client's `Lanes` is answered from
        // the registry as it is now, after a `QueueCapacity` moved it, and a bystander
        // hears no `Lanes` frame for it. A daemon with no registry says so.
        let declared = afkd_lang::Queue {
            name: "ops.heavy".to_owned(),
            namespace: String::new(),
            capacity: 1,
            line: 1,
            file: PathBuf::new(),
            order: 0,
        };
        let queues = QueueRegistry::new();
        queues.apply_capacity(&[declared]);
        let (host, path, _rx, _dir) = started(&[]);
        host.set_lanes(Arc::clone(&queues));
        let mut asker = TestClient::connect(&path);
        asker.hello_oneshot();
        let _welcome: Handshake = asker.read();
        let mut bystander = TestClient::connect(&path);
        bystander.hello_oneshot();
        let _welcome: Handshake = bystander.read();

        asker.send(&Frame::Command(Command::QueueCapacity {
            queue: "ops.heavy".into(),
            capacity: 3,
        }));
        let moved = Frame::Meta(Meta::QueueCapacity {
            queue: "ops.heavy".into(),
            capacity: 3,
        });
        assert_eq!(asker.read::<Frame>(), moved);
        assert_eq!(bystander.read::<Frame>(), moved);
        asker.send(&Frame::Command(Command::Lanes));
        assert_eq!(
            asker.read::<Frame>(),
            Frame::Meta(Meta::Lanes {
                lanes: vec![LaneState {
                    name: "ops.heavy".into(),
                    capacity: 3,
                    held: 0,
                    waiting: 0,
                    declared: 1,
                }]
            })
        );
        // The bystander's next frame is the marker, not the asker's answer.
        let broadcast = host.reporter(Arc::new(NoopReporter), Arc::new(OrphanStash::default()));
        broadcast.service_armed("web");
        assert_eq!(
            bystander.read::<Frame>(),
            Frame::Event(Event::ServiceArmed {
                service: "web".into()
            })
        );
        drop(host);

        let (bare, path, _rx, _dir) = started(&[]);
        let mut client = TestClient::connect(&path);
        client.hello_oneshot();
        let _welcome: Handshake = client.read();
        client.send(&Frame::Command(Command::Lanes));
        assert!(
            matches!(client.read::<Frame>(), Frame::Meta(Meta::Error { message }) if message == "this daemon does not report queue capacities")
        );
        drop(bare);
    }

    #[test]
    fn a_handshake_refusal_is_logged() {
        // ADR-0065: a client whose first line is not a valid `Hello` is refused, and the
        // refusal is recorded in the daemon log (pre-registration, so it carries no client
        // id). Drive the real socket harness with a host carrying a `DaemonLog` over a
        // tempdir home, send a bogus first frame, then read the file back.
        let home = tempfile::tempdir().unwrap();
        let daemon = Arc::new(DaemonLog::start(
            home.path(),
            crate::LogFormat::Console,
            Arc::new(afkd_system::SystemLogClock::new()),
        ));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sock");
        let (sender, _rx) = control_channel();
        let host = SocketHost::start(
            &path,
            &sender,
            &Triggers::inert(),
            &[],
            None,
            RunCorpus::default(),
            Some(daemon),
        )
        .unwrap();

        let mut client = TestClient::connect(&path);
        // A `Command` where a `Hello` is expected: the daemon refuses the handshake.
        client.send(&Frame::Command(Command::Reload));
        let reply: Handshake = client.read();
        assert!(
            matches!(reply, Handshake::Reject { .. }),
            "the bogus handshake is rejected on the wire, got {reply:?}"
        );

        // No wait: the refusal is logged (`daemon.client(None, "refused", …)`) *before*
        // `refuse` writes the `Reject` to the wire, and the file sink flushes per line — so
        // the line is on disk by the time the blocking read above returned.
        let log = home.path().join("daemon.log");
        let body = fs::read_to_string(&log).unwrap();
        assert!(
            body.contains("client: refused (expected a hello handshake)"),
            "the handshake refusal is logged with no client id: {body}"
        );
        drop(host);
    }

    // --- Untrusted wire input on the daemon read path (line cap + handshake timeout) ---

    #[test]
    fn oversized_handshake_line_is_refused_and_the_daemon_survives() {
        // Fix 1 (handshake): a first line far larger than `MAX_LINE` with no newline until
        // the very end. The daemon caps its read at `MAX_LINE`, so the truncated garbage
        // fails to decode as a `Hello` and is refused — at most `MAX_LINE` is ever buffered,
        // never an unbounded grow (memory-exhaustion DoS).
        let (host, path, _rx, _dir) = started(&["web"]);
        {
            let mut attacker = TestClient::connect(&path);
            let garbage = vec![b'x'; MAX_LINE * 2];
            // Tolerate a write error: the daemon may close the read half (after refusing)
            // while this huge line is still being written — that is exactly the point.
            let _ = attacker.writer.write_all(&garbage);
            let _ = attacker.writer.write_all(b"\n");
            let _ = attacker.writer.flush();
            // The over-cap line is refused — or the connection is simply reset (an RST can
            // drop the buffered `Reject`), which is equally fine. It is never a `Welcome`.
            if let Some(line) = attacker.read_line() {
                let msg: Handshake = proto::from_line(&line).unwrap();
                assert!(
                    matches!(msg, Handshake::Reject { .. }),
                    "an over-cap handshake is refused, got {msg:?}"
                );
            }
        }
        // The liveness proof: the daemon neither OOM'd nor wedged its accept loop — a fresh
        // client still handshakes and seeds.
        let mut good = TestClient::connect(&path);
        good.attach();
        drop(host);
    }

    #[test]
    fn an_oversized_command_line_does_not_wedge_the_mux() {
        // Fix 1 (mux): a normally-attached client sends an over-cap command line, then a
        // valid `Run`. The daemon drains the oversized line in `MAX_LINE`-bounded chunks
        // (each failing to decode, ignored per the skew rule) rather than buffering it
        // whole, so the following `Run` still muxes through — no wedge, no OOM.
        let (host, path, rx, _dir) = started(&["web"]);
        let mut client = TestClient::connect(&path);
        client.attach();

        let garbage = vec![b'x'; MAX_LINE * 3];
        // The daemon drains concurrently, so this write completes (no deadlock).
        client.writer.write_all(&garbage).unwrap();
        client.writer.write_all(b"\n").unwrap();
        client.writer.flush().unwrap();
        // A newer client's command this daemon does not know muxes to nothing (the §3 skew
        // rule) and leaves the stream open too.
        client.send(&serde_json::json!({
            "type": "command",
            "command": "nuke",
            "service": "web",
        }));

        client.send(&Frame::Command(Command::Run {
            service: "web".into(),
        }));
        assert!(
            matches!(recv(&rx), ServiceControl::Run { name } if name == "web"),
            "a valid command after an over-cap line and an unknown one still muxes through"
        );
        drop(host);
    }

    #[test]
    fn a_client_that_never_sends_a_hello_is_dropped() {
        // Fix 2 (slowloris): a peer that connects and stays silent must not park a
        // connection thread + fd forever. The daemon's handshake read timeout trips and it
        // closes the connection, so a blocking read on our end sees a clean EOF (`Ok(0)`) —
        // the parked thread was reclaimed. A raw `read` (not `TestClient::read_line`, whose
        // `None` conflates EOF with a would-block) proves the *server*-side close.
        let (host, path, _rx, _dir) = started(&["web"]);
        let mut raw = UnixStream::connect(&path).unwrap();
        // A read budget comfortably past the server's HANDSHAKE_READ_TIMEOUT, so we observe
        // the server-side close and not our own timeout.
        raw.set_read_timeout(Some(HANDSHAKE_READ_TIMEOUT * 3))
            .unwrap();
        let mut buf = [0u8; 1];
        let n = raw
            .read(&mut buf)
            .expect("a silent client is closed server-side, not a read error");
        assert_eq!(
            n, 0,
            "the daemon closed a never-handshaking client after the timeout"
        );
        // A client that *does* send a prompt `Hello` still attaches — the timeout never
        // false-drops a live client (covered by `the_handshake_answers_per_transport_and_auth`).
        drop(host);
    }

    /// A `BroadcastLogSink` built directly over the host registry, tagging its lines
    /// with `service`. Built in-module (not via the process-global tap) so the
    /// `OnceLock` never leaks into the `build_service` tests sharing this binary.
    fn log_sink(service: &str, host: &SocketHost) -> BroadcastLogSink {
        BroadcastLogSink {
            service: service.to_owned(),
            inner: RecordingSink::shared(),
            shared: Arc::clone(&host.shared),
        }
    }

    #[test]
    fn a_multiline_log_write_yields_one_frame_per_physical_line() {
        // The capture-boundary split (mirroring `ChannelLogSink`): a `write_line`
        // carrying an interior `\n` fans out one `Frame::Log` per physical line, each
        // trimmed and newline-free.
        let (host, path, _rx, _dir) = started(&["web"]);
        let sink = log_sink("web", &host);
        let mut c = TestClient::connect(&path);
        c.attach();

        sink.write_line(EngineLogStream::Stderr, b"[web] a\nb\n");
        assert_eq!(
            c.read::<Frame>(),
            Frame::Log(Log {
                service: "web".into(),
                stream: LogStream::Stderr,
                line: "[web] a".into(),
                node: None,
            })
        );
        assert_eq!(
            c.read::<Frame>(),
            Frame::Log(Log {
                service: "web".into(),
                stream: LogStream::Stderr,
                line: "b".into(),
                node: None,
            })
        );
        drop(host);
    }

    #[test]
    fn a_tagged_child_line_fans_out_with_its_node_over_the_production_path() {
        // ADR-0068: a `run_cmd`'s output reaches an attached client tagged with its
        // node, driven through the PRODUCTION daemon child path — `drain_capturing` → the
        // daemon `child_sink` (a broadcast tap over the tee's file-only branch) →
        // `BroadcastLogSink` → client — not an isolated `write_line_tagged` call. Here we
        // compose that exact sink shape: a `BroadcastLogSink` over the host registry (its
        // base stands in for the file-only branch) driven via `drain_capturing` under a
        // node id.
        use afkd_system::drain_capturing;

        let (host, path, _rx, _dir) = started(&["web"]);
        let base = RecordingSink::shared();
        let sink = BroadcastLogSink {
            service: "web".into(),
            inner: Arc::clone(&base) as Arc<dyn LogSink>,
            shared: Arc::clone(&host.shared),
        };
        let mut c = TestClient::connect(&path);
        c.attach();

        // Drive a real prefixed drain, tagged with node 7 — the run_cmd production seam.
        drain_capturing(
            &b"webhook::tests::probe panicked\n"[..],
            Some((&sink, b"[web] [cargo] ")),
            EngineLogStream::Stdout,
            Some(7),
            false,
        );

        assert_eq!(
            c.read::<Frame>(),
            Frame::Log(Log {
                service: "web".into(),
                stream: LogStream::Stdout,
                line: "[web] [cargo] webhook::tests::probe panicked".into(),
                node: Some(7),
            }),
            "the attached client sees the child line tagged with its node"
        );
        // The base (the file-only branch) recorded the line byte-for-byte, node-blind — the
        // preserved ADR-0059 journal/file guarantee.
        assert_eq!(
            base.lines()[0].1,
            b"[web] [cargo] webhook::tests::probe panicked\n".to_vec()
        );
        drop(host);
    }

    /// A bare registry over `clients`, with `daemon_log` as its transcript — the `Shared`
    /// the broadcast seams and `accept_loop` take, built with no socket under it.
    fn registry(clients: Vec<Client>, daemon_log: Option<Arc<DaemonLog>>) -> Shared {
        Arc::new(Mutex::new(Inner {
            next_id: clients.len() as _,
            clients,
            services: Vec::new(),
            run_started_at: HashMap::new(),
            next_run_at: HashMap::new(),
            last_activity_at: HashMap::new(),
            state_entered_at: HashMap::new(),
            started_at: Instant::now(),
            view_state: None,
            quitting_since: None,
            run_bases: RunBases::default(),
            daemon_log,
            status: None,
            lanes: None,
            lanes_sent: None,
            host_load: None,
            config_path: None,
            plugins_root: PluginsRoot::default(),
            doctor_running: Arc::new(AtomicBool::new(false)),
            memory_ceilings: MemoryCeilings::undetected(),
            lane_set: OnceLock::new(),
        }))
    }

    #[test]
    fn a_backed_up_client_loses_log_and_trace_frames_but_an_event_reclaims_it() {
        // §3 asymmetry, the crux (ADR-0027, ADR-0068 §4). The deep `CLIENT_QUEUE`
        // softens the event prune, so an alive-but-behind client survives a *transient*
        // backlog. Once its queue is genuinely full, a log or trace frame is dropped and the
        // client keeps its slot — those classes are lossy, and the fold reconciles the loss —
        // whereas the next event prunes it: a lost event desyncs its fold, and a client that
        // never drains must still be reclaimed (the memory floor). Deterministic, no socket;
        // `_rx` kept alive so a failed `try_send` is `Full`, not `Disconnected`.
        let (tx, _rx) = sync_channel::<Arc<str>>(CLIENT_QUEUE);
        for _ in 0..CLIENT_QUEUE - 1 {
            tx.try_send("prefill".into()).unwrap(); // backed up to one slot short of full
        }
        let shared = registry(vec![Client { id: 0, tx }], None);
        let reporter = BroadcastReporter {
            inner: Arc::new(NoopReporter),
            shared: Arc::clone(&shared),
            orphans: Arc::new(OrphanStash::default()),
        };
        let clients = || lock(&shared).clients.len();

        reporter.service_armed("web");
        assert_eq!(
            clients(),
            1,
            "a client backed up within the queue keeps its slot"
        );

        // The queue is now full.
        BroadcastLogSink {
            service: "web".into(),
            inner: RecordingSink::shared(),
            shared: Arc::clone(&shared),
        }
        .write_line(EngineLogStream::Stdout, b"[web] flood\n");
        assert_eq!(clients(), 1, "a dropped log frame keeps the client");
        BroadcastTraceSink {
            service: "web".into(),
            inner: Arc::new(afkd_engine::trace::NoopTraceSink),
            shared: Arc::clone(&shared),
        }
        .emit(trace_opened(1, "wf"));
        assert_eq!(clients(), 1, "a dropped trace frame keeps the client");

        reporter.service_armed("web");
        assert_eq!(clients(), 0, "a dropped event reclaims the client");
    }

    // --- Trace broadcast (ADR-0068) ------------------------------------------------

    /// A civil stamp for the trace tests.
    fn trace_stamp() -> StampTime {
        StampTime {
            year: 2026,
            month: 7,
            day: 14,
            hour: 9,
            minute: 30,
            second: 15,
            millis: 250,
        }
    }

    /// The wire mirror of [`trace_stamp`], for asserting a decoded `Frame::Trace`.
    fn trace_stamp_wire() -> TraceStamp {
        TraceStamp {
            year: 2026,
            month: 7,
            day: 14,
            hour: 9,
            minute: 30,
            second: 15,
            millis: 250,
        }
    }

    /// An engine `Opened` event for a `Workflow` root labelled `label` at id `id`.
    fn trace_opened(id: u64, label: &str) -> EngineTraceEvent {
        EngineTraceEvent::Opened {
            node: EngineTraceNode {
                id,
                parent: None,
                kind: EngineNodeKind::Workflow,
                label: label.into(),
                detail: String::new(),
            },
            at: trace_stamp(),
        }
    }

    /// A `BroadcastTraceSink` built directly over the host registry, tagging its events with
    /// `service` — the trace sibling of the log tap, built in-module (not via the
    /// process-global tap) so the `OnceLock` never leaks into the sibling tests. Its `inner`
    /// is the zero-cost noop (no on-disk file in these wire-only tests).
    fn trace_sink(service: &str, host: &SocketHost) -> BroadcastTraceSink {
        BroadcastTraceSink {
            service: service.to_owned(),
            inner: Arc::new(afkd_engine::trace::NoopTraceSink),
            shared: Arc::clone(&host.shared),
        }
    }

    // --- The served run-tree backfill (ADR-0068 §5) --------------------------------------

    /// Plants one service's persisted run under a fresh runs base and returns the base — the
    /// disk a served backfill reads. The body is the shared adversarial fixture
    /// ([`afkd_wire::testutil::parity_events`]: multi-line, unicode/wide and long labels, an empty
    /// and a rich detail, a guard/zero-output node, still-open mid-run nodes), so what crosses
    /// the wire here is what a real in-progress run looks like, not a one-node placeholder.
    fn planted_runs_base(home: &tempfile::TempDir, service: &str) -> PathBuf {
        let dir = afkd_wire::testutil::run_dir(home.path(), service, "260716-093015-m");
        afkd_wire::testutil::write_trace_jsonl(&dir, &afkd_wire::testutil::parity_events());
        afkd_wire::testutil::set_mtime(&dir, 2_000);
        home.path().join(afkd_wire::paths::RUNS_LEAF)
    }

    /// The fixture's events as the wire mirrors them — what the served backfill must carry,
    /// in file order.
    fn planted_wire_events() -> Vec<TraceEvent> {
        afkd_wire::testutil::parity_events()
            .into_iter()
            .filter_map(trace_event_to_wire)
            .collect()
    }

    #[test]
    fn a_tcp_attach_serves_the_log_tail_over_the_wire() {
        // End-to-end: a real TCP attach delivers the newest run's `run.log` tail as
        // `Frame::BackfillLog` — after the whole tree burst and before the first live frame, on
        // the daemon's own socket, ordered by the lossless seed queue draining ahead of the live
        // one. This is the observation that matters: not just `served_backfill_lines` in
        // isolation, but the log tail actually crossing the wire in order.
        let home = tempfile::tempdir().unwrap();
        let dir = afkd_wire::testutil::run_dir(home.path(), "web", "260716-093015-m");
        afkd_wire::testutil::write_trace_jsonl(&dir, &afkd_wire::testutil::parity_events());
        fs::write(
            dir.join(RUN_LOG_FILE),
            "260716 09:30:15.250 [web] \x1b[32mCompiling\x1b[0m afkd\n\
             260716 09:30:15.251 [web] cat wedge.fifo",
        )
        .unwrap();
        afkd_wire::testutil::set_mtime(&dir, 2_000);
        let runs = home.path().join(afkd_wire::paths::RUNS_LEAF);

        let (host, addr, _rx, _dir) = started_tcp_runs("s3cret", &["web"], runs);
        let sink = trace_sink("web", &host);

        let mut client = TestClient::connect_tcp(addr);
        client.hello_with_password(PROTO_VERSION, "s3cret");
        let _welcome: Handshake = client.read();
        let snapshot: Frame = client.read();
        assert!(matches!(snapshot, Frame::Meta(Meta::Snapshot { .. })));

        sink.emit(trace_opened(99, "live after attach"));

        // The tree burst first, in file order.
        for want in planted_wire_events() {
            assert_eq!(
                client.read::<Frame>(),
                Frame::Backfill(Trace {
                    service: "web".into(),
                    event: want,
                }),
            );
        }
        // Then the log tail: sanitized (the SGR stripped), oldest→newest, `last` on the final
        // line, not-busy (the default snapshot state) so the client arms no seam.
        let want_lines = [
            ("[web] Compiling afkd", false),
            ("[web] cat wedge.fifo", true),
        ];
        for (line, last) in want_lines {
            match client.read::<Frame>() {
                Frame::BackfillLog(bl) => {
                    assert_eq!(bl.service, "web");
                    assert_eq!(bl.line, line, "the served tail line is sanitized");
                    assert!(!bl.busy, "a not-busy service arms no seam");
                    assert_eq!(bl.last, last, "only the final tail line is `last`");
                    assert_eq!(bl.stamp.year, 2026, "the stamp survives the wire map");
                }
                other => panic!("expected a served log frame, got {other:?}"),
            }
        }
        // The live frame lands strictly after the whole backfill — tree and log both.
        assert_eq!(
            client.read::<Frame>(),
            Frame::Trace(Trace {
                service: "web".into(),
                event: TraceEvent::Opened {
                    node: TraceNode {
                        id: 99,
                        parent: None,
                        kind: NodeKind::Workflow,
                        label: "live after attach".into(),
                        detail: String::new(),
                    },
                    at: trace_stamp_wire(),
                },
            }),
            "the live frame lands after the served log tail, never interleaved with it",
        );
        drop(host);
    }

    #[test]
    fn a_uds_attach_serves_no_backfill_and_the_daemon_keeps_no_ring() {
        // Live-only attach (ADR-0063, ADR-0068): the daemon keeps no log or trace ring, so a
        // line emitted before any client attaches is fanned to nobody and buffered nowhere,
        // and a UDS client — which shares the daemon's filesystem and reads the run dirs
        // itself — is served no backfill either, though one is planted on disk. After Welcome
        // and Snapshot, the first frames it reads are the next live ones.
        let home = tempfile::tempdir().unwrap();
        let runs = planted_runs_base(&home, "web");
        let (host, path, _rx, _dir) = started_with_runs(&["web"], RunBases::kept(runs));
        let log = log_sink("web", &host);
        let trace = trace_sink("web", &host);
        log.write_line(EngineLogStream::Stdout, b"[web] before-attach\n");

        let mut client = TestClient::connect(&path);
        client.attach(); // Welcome + Snapshot, and nothing else

        trace.emit(trace_opened(99, "live after attach"));
        log.write_line(EngineLogStream::Stdout, b"[web] after-attach\n");
        assert_eq!(
            client.read::<Frame>(),
            Frame::Trace(Trace {
                service: "web".into(),
                event: TraceEvent::Opened {
                    node: TraceNode {
                        id: 99,
                        parent: None,
                        kind: NodeKind::Workflow,
                        label: "live after attach".into(),
                        detail: String::new(),
                    },
                    at: trace_stamp_wire(),
                },
            }),
            "the first frame after the snapshot is the live event, not a backfill"
        );
        assert_eq!(
            client.read::<Frame>(),
            Frame::Log(Log {
                service: "web".into(),
                stream: LogStream::Stdout,
                line: "[web] after-attach".into(),
                node: None,
            }),
            "and the next is the live line — the pre-attach one was never buffered"
        );
        drop(host);
    }

    /// Decodes the pre-framed served lines into [`Frame`]s — the test reader for the served
    /// backfill's tree+log burst.
    fn served_frames(runs_base: &Path, services: &[(String, bool)]) -> Vec<Frame> {
        served_backfill_lines(&RunBases::kept(runs_base), services)
            .iter()
            .map(|line| {
                proto::from_line::<Frame>(line.trim_end())
                    .unwrap_or_else(|e| panic!("a served line must decode: {e:?}"))
            })
            .collect()
    }

    /// The [`BackfillLog`] payloads among `frames`, in order.
    fn served_logs(frames: &[Frame]) -> Vec<&BackfillLog> {
        frames
            .iter()
            .filter_map(|f| match f {
                Frame::BackfillLog(bl) => Some(bl),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_served_log_tail_carries_the_busy_flag_and_nothing_without_a_log() {
        // The served tail's seam-arm marker: a busy service's tail carries `busy = true` on
        // every line, so a remote client arms its `LogSeam` from those texts, and a not-busy
        // one carries `false`. A real run with **no** `run.log`, or an empty one, serves zero
        // log frames — best-effort, never a fault — while its tree burst is served regardless.
        let home = tempfile::tempdir().unwrap();
        let dir = afkd_wire::testutil::run_dir(home.path(), "web", "260716-093015-m");
        afkd_wire::testutil::write_trace_jsonl(&dir, &afkd_wire::testutil::parity_events());
        afkd_wire::testutil::set_mtime(&dir, 2_000);
        let base = home.path().join(afkd_wire::paths::RUNS_LEAF);

        for (run_log, busy, lines) in [
            (None, true, 0),
            (Some(""), true, 0),
            (Some("260716 09:30:15.250 [web] polling\n"), true, 1),
            (Some("260716 09:30:15.250 [web] polling\n"), false, 1),
        ] {
            match run_log {
                Some(text) => fs::write(dir.join(RUN_LOG_FILE), text).unwrap(),
                None => {
                    let _ = fs::remove_file(dir.join(RUN_LOG_FILE));
                }
            }
            let frames = served_frames(&base, &[("web".to_owned(), busy)]);
            assert!(
                frames.iter().any(|f| matches!(f, Frame::Backfill(_))),
                "{run_log:?}: the tree burst is served"
            );
            let logs = served_logs(&frames);
            assert_eq!(logs.len(), lines, "{run_log:?}");
            assert!(
                logs.iter().all(|bl| bl.busy == busy),
                "{run_log:?}, busy {busy}"
            );
        }
    }

    // --- TCP endpoint + password auth (ADR-0060 §5/§6) ------------------------------

    #[test]
    fn a_tcp_endpoint_debug_leaves_out_its_password() {
        let endpoint = TcpEndpoint {
            listen: "127.0.0.1:8787".parse().expect("a socket address"),
            auth: AuthPolicy::Password(Arc::from("hunter2-Ünïcode-🔑")),
        };
        let printed = format!("{endpoint:?}");
        assert!(printed.contains("auth: Password(..)"), "{printed}");
        assert!(!printed.contains("hunter2"), "{printed}");
        assert_eq!(format!("{:?}", AuthPolicy::Open), "Open");
        assert_eq!(format!("{:?}", AuthPolicy::LocalTrust), "LocalTrust");
    }

    #[test]
    fn the_bind_and_the_client_resolve_one_address_the_same_way() {
        // Behaviourally: the daemon's `bind { listen … }` and the client's address
        // are two surfaces over the same datum, and a single constant backs both. Assert
        // they *agree* over one shared fixture list rather than pinning two hand-written
        // expected strings — a second, divergent default would have to be introduced and
        // kept equal to escape this.
        use afkd_lang::{BindSetting, SettingsEntry, SettingsTree, SettingsValue};
        for addr in [
            "0.0.0.0",
            "::",
            "::1",
            "198.51.100.39",
            "2001:db8::1",
            "0.0.0.0:9000",
            "[::1]:9000",
        ] {
            // A `bind { listen <addr>; password none }`, the minimum the host parse needs.
            let bind = BindSetting {
                settings: SettingsTree::from_entries(vec![SettingsEntry {
                    key: "listen".into(),
                    line: 2,
                    value: Some(SettingsValue::Scalar(addr.into())),
                    block: None,
                }]),
                password_none: true,
                line: 1,
            };
            let bound = parse_tcp_endpoint(&bind, Path::new("/tmp/afkd.conf"))
                .unwrap_or_else(|e| panic!("the bind side should accept `{addr}`: {e}"));
            assert_eq!(
                bound.listen.to_string(),
                resolve_target(Some(addr.into())).expect("an arg is a TCP address"),
                "the bind and the client disagree about `{addr}`"
            );
        }
    }

    #[test]
    fn parse_tcp_endpoint_reads_each_bind_shape() {
        // The wiring parser. A bare `listen` binds `DEFAULT_TOP_PORT` — asserted against the
        // constant, never a literal, so a second divergent default cannot slip past — an
        // explicit port always wins, and IPv6 defaults or honours a port exactly like IPv4 (a
        // bare `::1` is a *host*, `[::1]:9000` is not). The parse-time `password none` flag
        // resolves to `AuthPolicy::Open`, but the `listen` parse stays fault-first: the escape
        // hatch widens the *auth* rule only. Fail-closed (§6): no password, or an empty one,
        // binds nothing. Every fault is stamped `path:line` — the key's own line, or the
        // `bind` keyword's when the key is absent.
        let port = DEFAULT_TOP_PORT;
        for (bind, listen, open) in [
            (
                bind_block(&[("listen", "0.0.0.0:8787", 2), ("password", "s3cret", 3)]),
                "0.0.0.0:8787".to_owned(),
                false,
            ),
            (
                bind_block(&[("listen", "0.0.0.0", 2), ("password", "s3cret", 3)]),
                format!("0.0.0.0:{port}"),
                false,
            ),
            (
                bind_block(&[("listen", "0.0.0.0:9000", 2), ("password", "s3cret", 3)]),
                "0.0.0.0:9000".to_owned(),
                false,
            ),
            (
                bind_block(&[("listen", "::1", 2), ("password", "s3cret", 3)]),
                format!("[::1]:{port}"),
                false,
            ),
            (
                bind_block(&[("listen", "[::1]:9000", 2), ("password", "s3cret", 3)]),
                "[::1]:9000".to_owned(),
                false,
            ),
            (
                bind_block(&[("listen", "2001:db8::1", 2), ("password", "s3cret", 3)]),
                format!("[2001:db8::1]:{port}"),
                false,
            ),
            (
                bind_block_open(&[("listen", "198.51.100.4:7777", 2)]),
                "198.51.100.4:7777".to_owned(),
                true,
            ),
        ] {
            let ep = parse_tcp_endpoint(&bind, Path::new("/tmp/afkd.conf"))
                .unwrap_or_else(|e| panic!("`{listen}` should parse: {e}"));
            assert_eq!(ep.listen.to_string(), listen);
            if open {
                assert!(matches!(ep.auth, AuthPolicy::Open), "{listen}");
            } else {
                assert!(
                    matches!(&ep.auth, AuthPolicy::Password(p) if &**p == "s3cret"),
                    "{listen}"
                );
            }
        }

        for (bind, prefix, names) in [
            (
                bind_block(&[("listen", "not-an-address", 4), ("password", "s3cret", 5)]),
                "/tmp/afkd.conf:4: ",
                "host:port",
            ),
            (
                bind_block_open(&[("listen", "not-an-address", 4)]),
                "/tmp/afkd.conf:4: ",
                "host:port",
            ),
            (
                bind_block(&[("listen", "0.0.0.0:8787", 2)]),
                "/tmp/afkd.conf:",
                "requires a non-empty `password`",
            ),
            (
                bind_block(&[("listen", "0.0.0.0:8787", 2), ("password", "", 3)]),
                "/tmp/afkd.conf:3: ",
                "",
            ),
            (
                bind_block(&[("password", "s3cret", 2)]),
                "/tmp/afkd.conf:1: ",
                "",
            ),
        ] {
            let err = parse_tcp_endpoint(&bind, Path::new("/tmp/afkd.conf"))
                .expect_err("a malformed bind block is rejected");
            assert!(err.starts_with(prefix), "stamped {prefix}: {err}");
            assert!(err.contains(names), "names {names:?}: {err}");
        }
    }

    #[test]
    fn accept_stream_arms_keepalive_on_a_tcp_connection() {
        // The leaked-mux-thread side: every accepted TCP connection carries keepalive, so a
        // half-open client is eventually detected instead of parking its writer thread
        // forever. Prove it at the seam — `<TcpListener as AcceptStream>::accept_stream`.
        use std::os::fd::AsRawFd;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let _client = TcpStream::connect(addr).unwrap();

        let accepted = listener
            .accept_stream()
            .expect("accepts the loopback connection");
        let ControlStream::Tcp(stream) = &accepted else {
            panic!("a TCP listener yields a TCP stream");
        };
        let mut value: i32 = -1;
        let mut len = size_of::<i32>() as libc::socklen_t;
        // SAFETY: a live socket fd + valid integer out-params, per `getsockopt`'s contract.
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_KEEPALIVE,
                (&raw mut value).cast::<libc::c_void>(),
                &raw mut len,
            )
        };
        assert_eq!(rc, 0, "getsockopt: {}", io::Error::last_os_error());
        assert_eq!(
            value, 1,
            "the host armed SO_KEEPALIVE on the accepted TCP socket"
        );
    }

    /// One scripted `accept`: the result to hand back, after an optional pause that lets a
    /// test cross [`ACCEPT_RECOVERY_QUIET`] without a real socket or a wall-clock race.
    struct Step {
        pause: Duration,
        result: io::Result<ControlStream>,
    }

    /// A listener that pops scripted `accept` results off a queue, so an accept loop can be
    /// driven over an exact sequence of errors with no real socket under fd pressure. An
    /// exhausted script yields `EBADF` — fatal — so a mis-scripted test ends the loop
    /// instead of hanging the suite.
    struct ScriptedListener {
        script: Mutex<std::collections::VecDeque<Step>>,
    }

    impl ScriptedListener {
        fn new(script: Vec<Step>) -> Self {
            Self {
                script: Mutex::new(script.into()),
            }
        }

        /// How much of the script is still unread — 0 means the loop drained it.
        fn remaining(&self) -> usize {
            lock(&self.script).len()
        }
    }

    impl AcceptStream for ScriptedListener {
        fn accept_stream(&self) -> io::Result<ControlStream> {
            let Some(step) = lock(&self.script).pop_front() else {
                return Err(io::Error::from_raw_os_error(libc::EBADF));
            };
            std::thread::sleep(step.pause);
            step.result
        }
    }

    /// Driving the loop by reference, for the one test that reads the script back after it
    /// returns.
    impl AcceptStream for &ScriptedListener {
        fn accept_stream(&self) -> io::Result<ControlStream> {
            (**self).accept_stream()
        }
    }

    /// One scripted accept error, by errno.
    fn accept_err(errno: i32) -> Step {
        Step {
            pause: Duration::ZERO,
            result: Err(io::Error::from_raw_os_error(errno)),
        }
    }

    /// A scripted *successful* accept whose peer half is dropped, so the handler thread the
    /// loop spawns reads EOF at once and returns without writing anything to `daemon.log`
    /// (rather than parking for `HANDSHAKE_READ_TIMEOUT`).
    fn accept_ok() -> Step {
        let (server, _peer) = UnixStream::pair().unwrap();
        accepted(server)
    }

    /// A scripted successful accept of `server`, so a test can keep the peer half.
    fn accepted(server: UnixStream) -> Step {
        Step {
            pause: Duration::ZERO,
            result: Ok(ControlStream::Uds(server)),
        }
    }

    /// The same step, reached only after the pressure has demonstrably let go — the one way
    /// a test crosses [`ACCEPT_RECOVERY_QUIET`] deterministically.
    fn after_the_quiet(step: Step) -> Step {
        Step {
            pause: ACCEPT_RECOVERY_QUIET,
            ..step
        }
    }

    /// A `Shared` whose registry carries a real `DaemonLog` over a tempdir home, plus the
    /// pieces `accept_loop` needs. The `TempDir` is returned so `daemon.log` can be read
    /// back; `_rx` keeps the control channel alive.
    fn accept_loop_fixture() -> (
        Shared,
        tempfile::TempDir,
        ControlSender,
        Receiver<ControlRequest>,
        Triggers,
    ) {
        let home = tempfile::tempdir().unwrap();
        let daemon = Arc::new(DaemonLog::start(
            home.path(),
            crate::LogFormat::Console,
            Arc::new(afkd_system::SystemLogClock::new()),
        ));
        let (sender, rx) = control_channel();
        let shared = registry(Vec::new(), Some(daemon));
        (shared, home, sender, rx, Triggers::inert())
    }

    /// `daemon.log`'s lines that this loop wrote, in order.
    fn accept_lines(home: &Path) -> Vec<String> {
        fs::read_to_string(home.join("daemon.log"))
            .unwrap()
            .lines()
            .filter(|l| l.contains("accept "))
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn accept_is_fatal_reads_the_errno_not_the_kind() {
        // The classifier's core claim, locked so nobody "simplifies" it back to `kind()`: the
        // transient ENOBUFS (105) and the fatal EBADF (9), ENOTSOCK (88) and EFAULT (14) all map to
        // `ErrorKind::Uncategorized`, which is `#[non_exhaustive]` and unmatchable on stable — so
        // `kind()` cannot tell a transient stumble from a dead listener. EMFILE (24) and ENFILE
        // (23) have their own `TooManyOpenFiles` since rustc 1.99, which is why the pair is
        // ENOBUFS/EBADF.

        // Transient: the loop must survive every one of these.
        for errno in [
            libc::EMFILE,
            libc::ENFILE,
            libc::ENOBUFS,
            libc::ENOMEM,
            libc::ECONNABORTED,
            libc::EINTR,
        ] {
            let err = io::Error::from_raw_os_error(errno);
            assert!(
                !accept_is_fatal(&err),
                "errno {errno} ({err}) is transient and must not end an accept loop"
            );
        }
        // An error carrying no errno at all retries too — the inversion's whole point is
        // that an unclassified error costs 50ms, not the operator's control plane.
        assert!(
            !accept_is_fatal(&io::Error::other("no errno")),
            "an error with no raw_os_error() is not fatal"
        );

        // Fatal: the listener is gone, or was never a listening socket.
        for errno in [
            libc::EBADF,
            libc::EINVAL,
            libc::ENOTSOCK,
            libc::EOPNOTSUPP,
            libc::EFAULT,
        ] {
            let err = io::Error::from_raw_os_error(errno);
            assert!(
                accept_is_fatal(&err),
                "errno {errno} ({err}) means the listener is gone and must end the loop"
            );
        }
    }

    #[test]
    fn an_accept_loop_serves_the_connection_after_a_transient_error() {
        // An EMFILE does not end the loop, so the connection *after*
        // it is genuinely served. The `Ok` peer is kept (write-shutdown so the handler sees
        // EOF at once) and read back — `Ok(0)` means the handler thread ran the connection
        // and closed the server side, which only the loop's `Ok` arm can produce.
        let (shared, home, control, _rx, triggers) = accept_loop_fixture();
        let (server, mut peer) = UnixStream::pair().unwrap();
        peer.shutdown(std::net::Shutdown::Write).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let listener = ScriptedListener::new(vec![
            accept_err(libc::EMFILE),
            accept_err(libc::EAGAIN),
            accepted(server),
            accept_err(libc::EBADF),
        ]);
        let stop = AtomicBool::new(false);

        accept_loop(
            &listener,
            &AuthPolicy::LocalTrust,
            &shared,
            &control,
            &triggers,
            &stop,
            ENDPOINT_UDS,
        );

        let mut buf = [0u8; 1];
        assert_eq!(
            peer.read(&mut buf).unwrap(),
            0,
            "the connection accepted after the EMFILE was handed to a handler, which \
             closed it at EOF"
        );
        // The EMFILE opened a run and the idle window (EAGAIN) neither counted nor closed
        // it; only the EBADF ended the loop, and it said so.
        let lines = accept_lines(home.path());
        assert!(
            lines
                .iter()
                .any(|l| l.contains(&format!("accept {ENDPOINT_UDS}: deferred"))),
            "the EMFILE opened a deferral run: {lines:?}"
        );
        assert!(
            lines.iter().any(|l| l.contains(&format!(
                "accept {ENDPOINT_UDS}: stopped (Bad file descriptor"
            ))),
            "and only the EBADF ended the loop, naming why: {lines:?}"
        );
    }

    #[test]
    fn transient_accept_errors_are_edge_logged_once_per_run() {
        // Counted rather than `contains`-ed: however long the pressure lasts, a run of
        // transient errors writes exactly ONE line at its start and ONE when it clears, so
        // an fd storm cannot write twenty lines a second.
        let (shared, home, control, _rx, triggers) = accept_loop_fixture();
        let listener = ScriptedListener::new(vec![
            accept_err(libc::EMFILE),
            accept_err(libc::EMFILE),
            after_the_quiet(accept_ok()),
            accept_err(libc::EBADF),
        ]);
        let stop = AtomicBool::new(false);

        accept_loop(
            &listener,
            &AuthPolicy::LocalTrust,
            &shared,
            &control,
            &triggers,
            &stop,
            ENDPOINT_UDS,
        );

        let lines = accept_lines(home.path());
        let count = |needle: &str| lines.iter().filter(|l| l.contains(needle)).count();
        assert_eq!(
            count(&format!("accept {ENDPOINT_UDS}: deferred")),
            1,
            "one line opens the run, whatever its length: {lines:?}"
        );
        assert_eq!(
            count(&format!(
                "accept {ENDPOINT_UDS}: recovered (2 accepts deferred)"
            )),
            1,
            "one line closes it, naming the count: {lines:?}"
        );
        assert_eq!(
            count(&format!(
                "accept {ENDPOINT_UDS}: stopped (Bad file descriptor (os error 9))"
            )),
            1,
            "and the exit names the error that ended the loop: {lines:?}"
        );
        assert_eq!(
            lines.len(),
            3,
            "nothing at all between the first deferral and the recovery: {lines:?}"
        );
    }

    #[test]
    fn flapping_pressure_still_writes_one_pair_of_lines() {
        // A daemon under `ulimit -n 64` taking a 120-connection burst does NOT fail
        // steadily — it sits exactly at the ceiling, where every `STOP_POLL` slice frees one
        // fd, serves one connection and fails the next. A counter alone reads that as a run
        // of length 1 over and over, and the edge trigger would write a `deferred`/`recovered`
        // pair per slice, dozens of lines a second. `ACCEPT_RECOVERY_QUIET` is what makes the
        // run one run.
        let (shared, home, control, _rx, triggers) = accept_loop_fixture();
        let mut script = Vec::new();
        for _ in 0..6 {
            script.push(accept_err(libc::EMFILE));
            script.push(accept_ok());
        }
        script.push(accept_err(libc::EBADF));
        let stop = AtomicBool::new(false);

        accept_loop(
            &ScriptedListener::new(script),
            &AuthPolicy::LocalTrust,
            &shared,
            &control,
            &triggers,
            &stop,
            ENDPOINT_TCP,
        );

        let lines = accept_lines(home.path());
        let count = |needle: &str| lines.iter().filter(|l| l.contains(needle)).count();
        assert_eq!(
            count(&format!("accept {ENDPOINT_TCP}: deferred")),
            1,
            "six deferrals interleaved with six served connections are ONE episode of \
             pressure, not six: {lines:?}"
        );
        assert_eq!(
            count(&format!("accept {ENDPOINT_TCP}: recovered")),
            0,
            "and none of those served connections is a recovery — the pressure never let \
             go for a whole ACCEPT_RECOVERY_QUIET: {lines:?}"
        );
    }

    #[test]
    fn consecutive_deferrals_cost_one_stop_poll_each() {
        // No hot spin: each deferral backs off the same `STOP_POLL` every stop-flag loop in
        // the daemon parks for, so N retries cost at least N × STOP_POLL rather than
        // burning a core on `accept` syscalls.
        let (shared, _home, control, _rx, triggers) = accept_loop_fixture();
        let listener = ScriptedListener::new(vec![
            accept_err(libc::EMFILE),
            accept_err(libc::ENFILE),
            accept_err(libc::EBADF),
        ]);
        let stop = AtomicBool::new(false);

        let started = Instant::now();
        accept_loop(
            &listener,
            &AuthPolicy::LocalTrust,
            &shared,
            &control,
            &triggers,
            &stop,
            ENDPOINT_UDS,
        );
        let elapsed = started.elapsed();

        assert!(
            elapsed >= 2 * STOP_POLL,
            "two deferrals park two STOP_POLL slices, got {elapsed:?}"
        );
    }

    #[test]
    fn a_set_stop_flag_ends_the_loop_without_draining_the_script() {
        // Shutdown still wins: the stop check stays first in the loop body, so a flipped
        // flag returns before a single accept is attempted — daemon shutdown and the thread
        // joins are as fast as they were before the back-off existed.
        let (shared, home, control, _rx, triggers) = accept_loop_fixture();
        let listener = ScriptedListener::new(vec![
            accept_err(libc::EMFILE),
            accept_err(libc::EMFILE),
            accept_err(libc::EMFILE),
        ]);
        let stop = AtomicBool::new(true);

        let started = Instant::now();
        // The listener is borrowed back after the loop, so drive it by reference.
        accept_loop(
            &listener,
            &AuthPolicy::LocalTrust,
            &shared,
            &control,
            &triggers,
            &stop,
            ENDPOINT_UDS,
        );
        let elapsed = started.elapsed();

        assert_eq!(
            listener.remaining(),
            3,
            "a stopping loop pops nothing off the script"
        );
        assert!(
            elapsed < STOP_POLL,
            "and it returns without parking a single slice, got {elapsed:?}"
        );
        assert!(
            accept_lines(home.path()).is_empty(),
            "an ordinary shutdown writes no accept-health line at all"
        );
    }
}
