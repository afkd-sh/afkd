//! The daemon-side control socket for the `afkd top` client/server split
//! (ADR-0060 §4): a per-home unix-domain listener a running daemon **always**
//! hosts, a **broadcasting** [`Reporter`] that fans each engine event out to every
//! attached client, a **broadcasting** [`LogSink`] sibling that fans each child
//! output line out as a `log` frame (ADR-0063), and a **command mux** that funnels
//! every client's inbound commands into the single control receiver the supervisor
//! selects on.
//!
//! This is the **backend** half of the split — it lives in the app layer, on top of
//! the pure part-B codec ([`crate::proto`]), so `afkd-engine` stays serializer-free
//! (ADR-0059). It speaks the two seams the engine already exposes as-is: the
//! read-only [`Reporter`](afkd_engine::report::Reporter) outbound, and the
//! write-side [`ServiceControl`](afkd_engine::control::ServiceControl) inbound.
//!
//! **Two transports, one handler (ADR-0060 §6).** The host always binds the per-home
//! `~/.local/state/afkd/sock` `0600` unix-domain listener, and — when the afkd.conf `bind { listen
//! … password … }` block is present — additionally binds a TCP listener. The UDS trusts the
//! per-home dir + socket perms as the authority (§6 "the local UDS does not need the
//! password"), so its `Hello` is welcomed with `auth: none` and any carried password is
//! ignored; the TCP endpoint **requires** a password, checked server-side with a
//! constant-time [`ct_eq`] against the configured secret (never a short-circuiting `==`,
//! ADR-0055). Both transports feed the one [`handle_connection`] over a [`ControlStream`],
//! sharing a single client registry, control mux, and reload seam. TLS is out of scope for
//! v1 (§6 — front a TCP endpoint with an SSH tunnel or TLS terminator on an untrusted
//! network).
//!
//! ## Attach is atomic w.r.t. events
//!
//! A **single** mutex covers both the client list and the per-service seed state
//! ([`Inner`]). An event (update the state + broadcast) and an attach (build the
//! seed snapshot from the states + register the client) can never interleave, so a
//! newly-attached client's snapshot reflects every event up to its registration and
//! it then receives every event after — no gap, no duplicate. `try_send` under the
//! lock is non-blocking, so no socket I/O ever happens while it is held.
//!
//! ## Best-effort per client
//!
//! Each client has a dedicated writer thread draining a bounded
//! [`sync_channel`](std::sync::mpsc::sync_channel); the broadcaster `try_send`s and
//! **prunes** any client whose queue is full or gone. A slow or dead client is
//! dropped, never back-pressures the supervisor hot path (the fire-and-forget
//! [`Reporter`] contract: methods must not block or fault).

use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use afkd_engine::control::{
    AckWaiter, ControlRequest, ControlScope, ControlSender, LifecycleOutcome, ServiceControl,
};
use afkd_engine::log::{LogSink, LogStream as EngineLogStream, RUN_LOG_FILE};
use afkd_engine::logclock::StampTime;
use afkd_engine::logtext::sanitize_log_line;
use afkd_engine::queue::QueueRegistry;
use afkd_engine::report::Reporter;
use afkd_engine::secret::ct_eq;
use afkd_engine::sync::{lock, StopToken, STOP_POLL};
use afkd_engine::trace::{
    NodeKind as EngineNodeKind, NodeStatus as EngineNodeStatus, OutSize as EngineOutSize,
    TraceEvent as EngineTraceEvent, TraceNode as EngineTraceNode, TraceSink,
};
use afkd_lang::BindSetting;
use afkd_system::clock::SystemClock;
// The order rule the client's live fold uses, so the snapshot registry cannot drift from it.
use afkd_tui::{config_order_rank, LOG_RING_CAPACITY};
use serde::Serialize;

use crate::backfill;
use crate::endpoint::{with_default_port, DEFAULT_TOP_PORT};
use crate::logfile;
use crate::proto::{
    self, Auth, BackfillLog, Command, Event, Frame, Handshake, Log, LogStream, Meta, NodeKind,
    NodeStatus, OutSize, ReloadOutcome, ServiceState, Trace, TraceEvent, TraceNode, TraceStamp,
    MAX_LINE, PROTO_VERSION,
};
use crate::reconcile::OrphanStash;
use crate::DaemonLog;

/// How long the daemon waits for a freshly-accepted connection to send its `Hello`
/// before dropping it. Without this a silent peer (one that connects and never speaks)
/// parks a connection thread and fd forever — an unauthenticated resource-exhaustion
/// vector on the TCP endpoint (slowloris). A `Hello` is sub-millisecond on the UDS and
/// well under a second on any live TCP link, so 2s is generous for a real client while
/// evicting a non-authenticating peer promptly. Cleared the instant the handshake
/// succeeds — an idle *attached* client is legitimately silent for long stretches.
const HANDSHAKE_READ_TIMEOUT: Duration = Duration::from_secs(2);

/// How long an ack thread parks on an awaited `start`/`stop`/`restart` before giving up.
/// It never decides the outcome we act on: a
/// [`NoOp`](afkd_engine::control::LifecycleOutcome::NoOp) is resolved **synchronously**
/// inside the supervisor's `dispatch_control`, so it lands long before this. The bound
/// only caps the life of a thread parked on a genuinely long-running (or wedged) stop,
/// whose non-`NoOp` outcome the thread discards anyway.
const CONTROL_ACK_WAIT: Duration = Duration::from_secs(30);

/// A daemon-level config-reload trigger (ADR-0060 §2): the host calls it when a
/// client sends a `reload` command, and it feeds the daemon's config-reload path
/// (the SIGHUP counterpart). A bare `Fn()` — reload carries no service and no ack
/// (unlike [`ControlSender`]), so the host stays decoupled from the reload mechanism
/// and closes over nothing but this. The headless daemon builds one over its
/// `SignalListener::request_reload`; a unit test hands in a trivial counter closure.
pub(crate) type ReloadTrigger = Arc<dyn Fn() + Send + Sync>;

/// How many runs the lane named `lane` admits at once, or `None` when nothing has minted
/// that lane.
fn lane_capacity(lanes: &QueueRegistry, lane: &str) -> Option<u32> {
    lanes.existing(lane).map(|slot| slot.capacity() as u32)
}

/// Set the lane's capacity (clamped into `0..=MAX_QUEUE_CAPACITY`) and return the
/// value it now holds, or `None` when there is no such lane — which the caller answers as
/// a refusal rather than minting a phantom lane to widen. The **clamp** lives here, so no
/// caller — and no second front-end — re-derives the bound for itself.
pub(crate) fn set_lane_capacity(lanes: &QueueRegistry, lane: &str, want: u32) -> Option<u32> {
    let slot = lanes.existing(lane)?;
    // The one place the bound is applied: the client sends an absolute target with no
    // bound of its own (it may be showing a stale number, or none at all), so a request
    // past the top settles on it rather than being refused. There is no floor here — `0`
    // is a capacity, not silence (ADR-0079 §2h) — and what a lane does with a zero capacity is
    // the slot's own business. Read back off the slot afterwards: the answer is what the
    // lane *holds*, not what was asked for.
    let want = (want as usize).min(afkd_lang::MAX_QUEUE_CAPACITY);
    slot.set_capacity(want);
    Some(slot.capacity() as u32)
}

/// A live connection over either transport: a local unix-domain stream or a TCP one. Both
/// ends of the wire own one rather than a concrete socket: the host's one
/// [`handle_connection`] serves both transports with it, so the handshake / register / mux
/// body is written once, and the `afkd top` client ([`crate::top`]) and the one-shot control
/// client ([`crate::control`]) dial through it. Concrete enum (not a `dyn` object) so
/// `try_clone` and the read-timeout toggling stay inherent — the writer half needs an owned
/// clone.
#[derive(Debug)]
pub(crate) enum ControlStream {
    Uds(UnixStream),
    Tcp(TcpStream),
}

impl ControlStream {
    /// Clone the underlying socket handle (same connection, independent fd) for the writer
    /// half — the reader keeps the original.
    pub(crate) fn try_clone(&self) -> io::Result<ControlStream> {
        match self {
            ControlStream::Uds(s) => s.try_clone().map(ControlStream::Uds),
            ControlStream::Tcp(s) => s.try_clone().map(ControlStream::Tcp),
        }
    }

    /// Set (or clear, with `None`) the read timeout on this connection, on either transport.
    /// Applied to the reader half to bound the handshake read, then cleared for streaming.
    pub(crate) fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        match self {
            ControlStream::Uds(s) => s.set_read_timeout(dur),
            ControlStream::Tcp(s) => s.set_read_timeout(dur),
        }
    }
}

impl Read for ControlStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            ControlStream::Uds(s) => s.read(buf),
            ControlStream::Tcp(s) => s.read(buf),
        }
    }
}

impl Write for ControlStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            ControlStream::Uds(s) => s.write(buf),
            ControlStream::Tcp(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            ControlStream::Uds(s) => s.flush(),
            ControlStream::Tcp(s) => s.flush(),
        }
    }
}

/// A listener the [`accept_loop`] can accept a [`ControlStream`] from, generic over the
/// transport so the stop-flag / `WouldBlock` / `STOP_POLL` body is identical for the UDS
/// and TCP loops.
trait AcceptStream {
    /// Accept one connection (mapping it into a [`ControlStream`]), or the accept error.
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
            // Arm TCP keepalive so a half-open client (a slept laptop, a dropped NAT
            // mapping) is eventually detected — the streaming loop clears its read
            // timeout, so without this a dead peer leaks its mux/writer thread forever.
            // Best-effort: a failed setsockopt must not refuse an otherwise-good client.
            let _ = crate::keepalive::arm_tcp_keepalive(&stream);
            ControlStream::Tcp(stream)
        })
    }
}

/// How a given accept loop authenticates its connections (§6): the UDS loop trusts the
/// local per-home boundary and welcomes with `auth: none`; the TCP loop requires the
/// configured shared secret, constant-time matched, unless the bind opted out. Explicit
/// rather than an `Option<Arc<str>>`, so "the operator opted out" can never be read as "the
/// password was absent" — the two are the whole difference between §6's fail-closed default
/// and its one deliberate escape hatch. Cloned per accepted connection.
#[derive(Clone, Debug)]
pub(crate) enum AuthPolicy {
    /// The local UDS trust boundary: no password, any carried one ignored.
    LocalTrust,
    /// A shared password gates TCP; the connection's `Hello` password must [`ct_eq`] this.
    Password(Arc<str>),
    /// An **unauthenticated** TCP endpoint: the `bind` block opted out with `password
    /// none` (§6 amendment). Any carried password is ignored and never compared — the
    /// trust boundary is the network, and the welcome says so with [`Auth::Open`].
    Open,
}

/// A resolved TCP endpoint the host binds when afkd.conf carries a `bind { listen … password
/// … }` block (§5/§6): the parsed listen address and how it authenticates. Built by
/// [`parse_tcp_endpoint`] in the wiring layer, so the config core stays address-blind.
#[derive(Debug)]
pub(crate) struct TcpEndpoint {
    /// The address to bind the TCP listener on.
    pub listen: SocketAddr,
    /// The shared secret, or the explicit opt-out — never [`AuthPolicy::LocalTrust`].
    pub auth: AuthPolicy,
}

/// Parse the opaque `bind { … }` block into a [`TcpEndpoint`], or a `path:line`-stamped
/// problem string (§5: "an unparseable address is a fault stamped with `path:line`"). The
/// config core stores the block verbatim; the address grammar and the fail-closed
/// "TCP **requires** a password" rule (§6) live here, in the wiring layer.
///
/// `listen` is a `host[:port]`: the port is optional and defaults to
/// [`DEFAULT_TOP_PORT`] via [`with_default_port`], the same seam the client's address
/// passes through.
///
/// Fail-closed, with **one** explicit escape hatch: a `bind` with no `listen`, an
/// unparseable one, or a missing/empty `password` returns `Err` — the caller warns and
/// stays UDS-only — unless the block wrote the bare-word `password none` sentinel
/// (`BindSetting::password_none`, §6 amendment), which resolves to [`AuthPolicy::Open`].
/// Only that deliberate spelling opens an unauthenticated endpoint; a typo, a
/// half-written edit, or an `@`-reference that expands to `none` still fails closed.
pub(crate) fn parse_tcp_endpoint(
    bind: &BindSetting,
    config_path: &Path,
) -> Result<TcpEndpoint, String> {
    let settings = &bind.settings;
    let stamp = |key: &str, problem: String| {
        crate::setting_stamp(config_path, settings, bind.line, key, problem)
    };
    let listen = settings.scalar("listen").map_err(|_| {
        stamp(
            "listen",
            "a `bind` block requires a `listen` address".to_string(),
        )
    })?;
    // The `:port` is optional: a portless address binds `DEFAULT_TOP_PORT`, the same
    // normalization the client's address goes through, so both ends agree on what
    // "portless" means. The `SocketAddr` parse still requires a numeric address — the
    // bind binds one address rather than resolving a name — so a hostname is refused
    // here even though the client accepts it.
    let listen: SocketAddr = with_default_port(listen).parse().map_err(|_| {
        stamp(
            "listen",
            format!(
                "`{listen}` is not a valid `host:port` address (the `:port` is optional and \
                 defaults to {DEFAULT_TOP_PORT})"
            ),
        )
    })?;
    // The explicit opt-out, decided at parse time so quotedness is load-bearing: this is
    // set only by a bare-word `password none`, never by a quoted or interpolated value.
    if bind.password_none {
        return Ok(TcpEndpoint {
            listen,
            auth: AuthPolicy::Open,
        });
    }
    // Otherwise TCP requires a password (§6). An empty or absent one is fail-closed — no TCP.
    let password = settings.opt_scalar("password").unwrap_or_default();
    if password.is_empty() {
        return Err(stamp(
            "password",
            "a TCP `bind` requires a non-empty `password` (the TCP endpoint stays disabled without one)"
                .to_string(),
        ));
    }
    Ok(TcpEndpoint {
        listen,
        auth: AuthPolicy::Password(Arc::from(password)),
    })
}

/// The bound depth of each client's outbound queue. A client that fills this
/// whole queue is pruned on the next *event* broadcast rather than buffered
/// unboundedly — the ADR's stated posture (a slow client is dropped, never
/// trades the supervisor's memory for a laggard). Reconnect is the client card's
/// story.
///
/// **Backpressure decision (daemon↔top audit, seam 4).** The event fan-out keeps
/// **drop-client-on-full**, not drop-a-frame. A client's card model is a *fold*
/// over the event stream seeded from the attach snapshot, so a *lost* event
/// (whether the oldest or newest) desyncs that fold and leaves the card
/// permanently wrong until the next reseed — strictly worse than a clean
/// reconnect, which rebuilds a correct model via `seed_from_snapshot`. That is
/// why the reporter diverges from the log/trace sinks (see [`BroadcastLogSink`]),
/// which *can* drop a frame because logs/traces are lossy. Drop-frame is thus
/// rejected for events, and drop-client stays as the memory-exhaustion floor.
///
/// The one sound softening is a **deeper queue**: it raises the threshold so a
/// normal event storm (a reload/reconcile burst, many concurrent runs, a brief
/// writer-thread stall) no longer trips the prune, while a persistently-unread
/// client still fills even the deeper bound and is reclaimed. 4096 absorbs a
/// ~680-service reconcile burst (~6 lifecycle frames/service) plus wakeup
/// latency — comfortably past any realistic local config.
///
/// This is **not** free: a bounded `sync_channel::<Arc<str>>(n)` pre-allocates
/// its whole ring at creation (~16 B/slot for the fat pointer), so every
/// connected client pays ~64 KiB up front at connect (`4096 * 16 B`), backed up
/// or not; a fully-stalled client additionally holds up to ~4096 framed lines
/// before it is pruned. For a local dashboard's handful of clients that fixed
/// cost is small — the reason 4096 is preferred over 16384 (~256 KiB/client) for
/// headroom no local config needs.
const CLIENT_QUEUE: usize = 4096;

/// One attached client: its stable id (for pruning by identity on disconnect) and the
/// sender onto its writer thread's queue. Lines are **pre-framed** (`\n`-terminated).
struct Client {
    /// A monotonic id assigned at registration, used to prune this client on EOF.
    id: u64,
    /// The bounded queue its dedicated writer thread drains to the socket.
    tx: SyncSender<Arc<str>>,
}

/// Frame `msg` as one pre-framed (`\n`-terminated) wire line, the form every client queue
/// carries.
fn framed<T: Serialize>(msg: &T) -> Arc<str> {
    format!("{}\n", proto::to_line(msg)).into()
}

/// The shared registry: the attached clients plus the per-service seed the snapshot
/// is built from. One lock covers both so attach is atomic w.r.t. an event (see the
/// module docs).
struct Inner {
    /// The currently-attached clients, in attach order.
    clients: Vec<Client>,
    /// Each service's seed entry, in config order — the seed every attached client's
    /// dashboard cards are drawn from. The immutable trigger/sandbox fields come from the
    /// app-side seed; only each entry's coarse `state` is folded from the events the host
    /// sees.
    services: Vec<ServiceState>,
    /// When each currently-running service's run started, keyed by name — set on
    /// `run_started`, cleared when the run settles (`run_ok`/`run_failed`/crash).
    /// The snapshot reads it to stamp each busy service's in-flight elapsed so a late
    /// client seeds the run at its real start (a drain keeps the marker — a stopping
    /// service may still be running).
    run_started_at: HashMap<String, Instant>,
    /// Each armed service's next-run/next-check **deadline** on the daemon's monotonic
    /// clock (ADR-0070), keyed by name — set from the `service_next_run(Some(remaining))`
    /// the drive loop reports each beat (`Instant::now() + remaining`), cleared on
    /// `None`/busy/stopped/crashed. The snapshot reads it to stamp each armed service's
    /// remaining `next_ms` fresh at attach time, so a late client sees a live countdown
    /// rather than a boot-time value. Storing the absolute `Instant` (not the remaining)
    /// is what keeps the stamped countdown current between reports.
    next_run_at: HashMap<String, Instant>,
    /// When each service last emitted a log line or trace event **from a run**, keyed by name —
    /// the daemon-side twin of the client's `apply_log`/`apply_trace` activity stamp, set at the
    /// broadcasting log/trace sinks' fan-out seams. The snapshot reads it to cross each
    /// service's `last_activity_ms` (idle-since), the **only** source of that column on either
    /// transport: the local client keeps no second opinion of its own. Stamped on every fanned
    /// line/event regardless of attached clients, so a run that finished before any client
    /// attached still leaves its last-emit time — but only while [`run_started_at`] holds the
    /// service, so the boot lifecycle's narration and `init`/`cleanup` (which emit no
    /// run-boundary events) never re-anchor a service on the daemon's own boot.
    ///
    /// **Boot-seeded** from the run dirs ([`boot_activity_seed`], the sibling of the
    /// `state_entered_at` seed below): a service that ran before a restart and has not run
    /// since reads its own last run's age, not the restart's. A live in-run emit overwrites the
    /// seed as usual. An entry lives exactly as long as its name is in `services`: [`prune_service`]
    /// drops it with the name, so a pool copy re-minted onto a **reused** index (ADR-0047) starts
    /// blank rather than reading the retired copy's age. A reload-*added* service likewise has no
    /// seed until its first run (the seed runs once, at `start`).
    last_activity_at: HashMap<String, Instant>,
    /// When each service **entered its current coarse state**, keyed by name — stamped at
    /// boot for every seeded service (the seed's `starting`/`stopped` is entered when the
    /// daemon starts) and thereafter in `emit`'s state fold, on a real *change* only, so a
    /// repeated same-state emit never resets the dwell. The snapshot reads it to cross each
    /// service's `state_ms`, so a late attach seeds the card's state anchor at the true
    /// transition rather than at the attach instant — the `busy_ms` treatment for the
    /// states with no run clock. Pruned alongside a reload's dropped services.
    state_entered_at: HashMap<String, Instant>,
    /// When the daemon booted, on the daemon's own monotonic clock — stamped once at
    /// [`SocketHost::start`]. The attach snapshot crosses `now − started_at` as a
    /// **duration** (`uptime_ms`) so the client can anchor the header `up` to the daemon's
    /// uptime without ever subtracting the two machines' wall clocks (ADR-0060 §3).
    started_at: Instant,
    /// The next client id to hand out (monotonic; never reused).
    next_id: u64,
    /// When the daemon crossed its drain edge (`BroadcastReporter::draining`), `None`
    /// before it does. The single source of truth for the shutdown — one value, not a flag
    /// plus a stamp: its presence gates the mux (a control command arriving mid-drain is
    /// refused, not forwarded into a loop that drops it) and its *age* stamps the attach
    /// snapshot, so a client attaching after the drain seeds `Quitting` **and** reads the
    /// drain's true age rather than the age of its own connection.
    quitting_since: Option<Instant>,
    /// The dashboard fold state the attached clients share (ADR-0066 amendment): the last
    /// [`Frame::View`](proto::Frame::View) any client pushed, replayed on every attach
    /// snapshot so a reconnect restores its expanded groups and open peeks. **In-memory
    /// only** — never written to disk, so a daemon restart legitimately loses it — and never
    /// validated against `services`: the daemon stores the client's names opaquely and the
    /// restoring client treats an unknown one as inert. One shared, **last-writer-wins**
    /// blob (afkd has no client identity): two attached dashboards fold each other's boards,
    /// which a single-operator daemon accepts. `None` until a client pushes one. Bounded by
    /// the codec's [`MAX_LINE`] cap on the inbound line, and *stored* (not accumulated), so
    /// an adversarial push costs one capped allocation.
    view_state: Option<proto::ViewState>,
    /// The daemon's own `<state dir>/runs` base, when an anchor is set — the disk a **TCP**
    /// attach's run-tree backfill is served from (ADR-0068 decision 5's remote amendment),
    /// and the corpus a [`Command::Runs`] query is answered off (ADR-0079 §2d).
    /// Injected at [`SocketHost::start`] rather than read from the environment here, so the
    /// env read stays in the caller (the convention `tracefile::resolve_target` sets) and the
    /// host's own tests stay hermetic. `None` — no home anchor, or a non-daemon path
    /// (`validate`/`doctor`, unit tests) — serves nothing, and answers the run query with its
    /// own "no anchor" reason.
    runs_base: Option<PathBuf>,
    /// The daemon log (ADR-0065), when a daemon started one: client attach/detach,
    /// handshake refusals, and control commands (with the sending client's id) are
    /// recorded here. `None` on the non-daemon paths (unit tests, `validate`/`doctor`),
    /// so those never touch a log. Cloned out under the lock, emitted outside it.
    daemon_log: Option<Arc<DaemonLog>>,
    /// The daemon's own status handle (ADR-0059), the document a
    /// [`Command::Status`] query is answered from (ADR-0079 §2b). Set by `run_headless`
    /// through [`SocketHost::set_status`] the moment the handle is minted; `None` until
    /// then, and for good on a daemon whose home path did not resolve (and on every
    /// non-daemon path), which answers the query `Meta::Error` instead. Cloned out under
    /// the lock and **serialized outside it**, like every other I/O this registry hands
    /// out.
    status: Option<Arc<crate::status::StatusHandle>>,
    /// The daemon's live queue lanes, the registry a
    /// [`Command::QueueCapacity`] moves and the attach snapshot reads each card's
    /// `queue_capacity` off. Set by `run_headless` through [`SocketHost::set_lanes`] once
    /// the boot build has returned the retained registry; `None` until then and on every
    /// non-daemon path (unit tests, `validate`/`doctor`), which answers the command with the
    /// unknown-lane refusal and stamps no capacity at all.
    lanes: Option<Arc<QueueRegistry>>,
    /// The most recent host-load frame the sampler broadcast (ADR-0080), **already
    /// serialized** — the same `Arc<str>` line the fan-out sent, replayed onto the seed queue
    /// right after the attach `Snapshot` so a newly-attached client is seeded with the latest
    /// reading instead of staring at a blank strip for a cadence. `None` until the first
    /// sample lands (and for good on a daemon whose `/proc` never parsed), which is the same
    /// blank strip a client sees before the first tick.
    ///
    /// Stored as the serialized line rather than as a [`Meta`] or a sample: the seed queue is
    /// a `Sender<Arc<str>>`, so the seed is a straight `try_send` of the very value the
    /// fan-out already built — one `proto::to_line` per tick, and no chance of the seeded
    /// bytes drifting from the broadcast ones.
    host_load: Option<Arc<str>>,
    /// The config file **this daemon loaded**, the one a [`Command::Doctor`] query runs its
    /// readiness pass against (ADR-0079 §2f) and a [`Command::Validate`] query re-reads
    /// (ADR-0079 §2g). Set by `run_headless` through [`SocketHost::set_config_path`]; `None` on
    /// every non-daemon path (unit tests, `validate`/`doctor`), which answers either query
    /// `Meta::Error` instead.
    ///
    /// A path rather than the built `Config`: both queries re-load the file
    /// ([`crate::doctor`], [`crate::validate_report`]), so each answers for the config as it
    /// stands **now** — which is also what a reload would load. A remote `doctor`/`validate`
    /// can therefore report a fault the running daemon is not yet suffering from, which is the
    /// honest reading of both questions and is written down in ADR-0079 §2f/§2g.
    config_path: Option<PathBuf>,
    /// Whether a readiness pass is in flight, the single-flight guard a [`Command::Doctor`]
    /// query takes (ADR-0079 §2f). The one served query that **executes**: a client that asked
    /// repeatedly would otherwise make the daemon spawn probe processes repeatedly, so at most
    /// one pass runs at a time and a query arriving while one is in flight is refused with
    /// `Meta::Error` rather than queued.
    ///
    /// An `Arc<AtomicBool>` rather than a plain `bool` in `Inner`: it is cloned out from under
    /// the registry lock and cleared by the pass's **own** thread through an RAII guard, so a
    /// panicking or wedged pass cannot leave the daemon refusing every later query, and no
    /// clear ever needs to retake the lock the log/trace fan-out contends for.
    doctor_running: Arc<AtomicBool>,
}

impl Inner {
    /// Fan one pre-framed line out to every attached client, **pruning** any whose queue is
    /// full or gone — the event rule: a lost event desyncs the client's fold, so the client
    /// goes rather than the frame. Non-blocking under the lock (`try_send`).
    fn broadcast(&mut self, line: &Arc<str>) {
        self.clients.retain(|c| c.tx.try_send(line.clone()).is_ok());
    }

    /// Offer one line of `service`'s run output (a `log` or `trace` frame) to every attached
    /// client, **retaining** them all — the lossy rule (ADR-0063 §3, ADR-0068 decision 4):
    /// a full or gone client drops this frame but keeps its slot.
    ///
    /// Stamps the daemon's last-emit time for `service` first (the twin of the client's
    /// `apply_log`/`apply_trace` activity stamp), so the attach snapshot's
    /// `last_activity_ms` reflects this line even when no client is attached to receive the
    /// frame — but only while a run is in flight (`run_started_at` holds the service).
    /// `init`/`cleanup` and the boot lifecycle's sandbox narration emit no run-boundary
    /// events, so they leave no entry there and their output does not re-anchor the column
    /// on the daemon's boot.
    fn offer_run_output(&mut self, service: &str, line: &Arc<str>) {
        if self.run_started_at.contains_key(service) {
            self.last_activity_at
                .insert(service.to_string(), Instant::now());
        }
        for client in &self.clients {
            let _ = client.tx.try_send(line.clone());
        }
    }
}

/// Stamp `state`'s `queue_capacity` from the **live** lane, never from the config: a client
/// attaching (or a card crossing) after a runtime `+`/`-` must read the runtime number.
///
/// Applied on the way *out* of [`Inner`] rather than written into `Inner::services`, at each of
/// the three points a [`ServiceState`] leaves the host — the attach snapshot, an applied
/// reload's `added`/`changed` vectors, and a pool copy's `Meta::Spawned`. A lane-less service,
/// a lane nothing has minted yet, and a host with no registry at all all leave the field
/// `None`, which the client renders as the bare lane.
///
/// **Unconditional**, deliberately: a lane-less service is not skipped but stamped `None` (a
/// registry never mints the empty name, so the lookup misses). Skipping it would let a card
/// whose lane a reload *removed* — the `changed` merge writes the entry's fresh `queue` and
/// nothing else — cross with the capacity its old lane happened to have.
fn stamp_capacity(lanes: Option<&Arc<QueueRegistry>>, state: &mut ServiceState) {
    state.queue_capacity = lanes.and_then(|lanes| lane_capacity(lanes, &state.queue));
}

/// The registry behind an `Arc<Mutex<…>>`, shared by the [`SocketHost`], its accept
/// thread's per-connection handlers, and the [`BroadcastReporter`].
type Shared = Arc<Mutex<Inner>>;

/// The boot seed for [`Inner::last_activity_at`]: each seeded service's last **real** run's
/// last write, re-anchored on the daemon's own monotonic clock at `boot` (ADR-0068 decision 5 —
/// the durable run dirs *are* the record, so the daemon needs no new state to answer "when did
/// this service last run" across a restart). Without it the map starts empty and every service
/// that has not emitted since boot crosses `last_activity_ms: None`, blanking the column — or,
/// for a service whose boot lifecycle happened to narrate, reporting the restart instant.
///
/// One bounded `read_dir` per configured service, plus two `stat`s on the dir it picks
/// ([`backfill::newest_recorded_run_dir`] + [`backfill::recorded_activity_age`], the *same* readers
/// and the same "a real run is a dir whose trace recorded a run" filter the tree backfill uses, so
/// local and remote cannot diverge on which dir counts). Called from [`SocketHost::start`] **before**
/// `Inner` is built, so this I/O is structurally outside the registry lock the log/trace
/// fan-out takes.
///
/// Best-effort throughout: no `runs_base` (no home anchor, `validate`/`doctor`, unit tests), no
/// service dir, no real run dir, or unstattable files ⇒ **no key** ⇒ the snapshot crosses
/// `None` ⇒ a blank cell, which is the honest reading for a service that has never run. Never a
/// fault. `checked_sub` saturates an age older than this process's `CLOCK_MONOTONIC` origin
/// back to `boot`, exactly as the client's anchor does.
fn boot_activity_seed(
    runs_base: Option<&Path>,
    seed: &[ServiceState],
    boot: Instant,
) -> HashMap<String, Instant> {
    let Some(runs_base) = runs_base else {
        return HashMap::new();
    };
    seed.iter()
        .filter_map(|s| {
            // The registry name and the run dir are one identity, folded through
            // `afkd_lang::name_segment`, so this lands on the exact dir `scratch_root` wrote
            // — the same derivation the backfill reader uses.
            let service_runs = runs_base.join(afkd_lang::name_segment(&s.name));
            let run_dir = backfill::newest_recorded_run_dir(&service_runs)?;
            let age = backfill::recorded_activity_age(&run_dir)?;
            Some((s.name.clone(), boot.checked_sub(age).unwrap_or(boot)))
        })
        .collect()
}

/// The per-home control-socket host (ADR-0060 §4): the bound listener, its accept
/// loop, and the shared client/state registry. Constructed only inside the run
/// wiring, so the hermetic `validate`/`doctor` build never binds a socket.
pub(crate) struct SocketHost {
    /// The client + state registry the accept handlers and the broadcaster share.
    shared: Shared,
    /// Flipped on drop to wind the accept loops down.
    stop: Arc<AtomicBool>,
    /// The accept threads (the UDS loop plus the optional TCP loop), joined on drop.
    handles: Mutex<Vec<JoinHandle<()>>>,
    /// The bound socket path, unlinked on clean shutdown.
    socket_path: PathBuf,
    /// The TCP listener's bound address, when one was bound (test observability — a
    /// port-0 `listen` resolves to a concrete port here, which tests connect to).
    #[cfg(test)]
    tcp_addr: Option<SocketAddr>,
}

impl SocketHost {
    /// Bind the control socket at `socket_path` and start accepting clients, seeding
    /// the snapshot registry from `seed` (one entry per config service, in config
    /// order, each carrying its dashboard fields and initial coarse state). Client
    /// commands are funneled into `control`; a `reload` command instead runs
    /// `reload` (the daemon's config-reload path, §2 — not a `ServiceControl`).
    ///
    /// Creates the parent dir, unlinks any stale socket first (the same rebind
    /// discipline the run-lock uses — safe because `run_headless` already holds the
    /// per-home run-lock, so no live daemon owns it), binds, and `chmod`s the socket
    /// `0600` (local trust is the authority, §6). Each accept loop runs on its own
    /// thread; per-connection handlers are spawned detached.
    ///
    /// When `tcp` is `Some`, additionally binds a password-gated TCP listener (§6). A TCP
    /// bind failure **degrades, never fails the run**: it prints a warning and stays
    /// UDS-only, the same best-effort posture the UDS host takes — no unauthenticated
    /// endpoint is ever exposed, so degrading is fail-closed-safe.
    ///
    /// `runs_base` is the daemon's own `<state dir>/runs` (`None` off the daemon path): the disk a
    /// **TCP** client's on-attach run-tree backfill is served from, since a remote client has no
    /// filesystem path of its own (ADR-0068 decision 5's remote amendment), and the corpus a
    /// [`Command::Runs`] query is listed from (ADR-0079 §2d). It is also read
    /// **once, here** to boot-seed [`Inner::last_activity_at`] from each seeded service's last
    /// real run ([`boot_activity_seed`]), so `Last Activity` survives a daemon restart on both
    /// transports instead of collapsing onto the restart instant.
    pub(crate) fn start(
        socket_path: &Path,
        control: ControlSender,
        reload: ReloadTrigger,
        seed: &[ServiceState],
        tcp: Option<TcpEndpoint>,
        runs_base: Option<PathBuf>,
        daemon_log: Option<Arc<DaemonLog>>,
    ) -> io::Result<SocketHost> {
        if let Some(parent) = socket_path.parent() {
            fs::create_dir_all(parent)?;
        }
        // Stale-rebind: a crashed daemon leaves its socket behind; bind cannot reuse a
        // path, so unlink it first (best-effort — a missing path is fine).
        let _ = fs::remove_file(socket_path);
        let listener = UnixListener::bind(socket_path)?;
        fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;

        let boot = Instant::now();
        // Read the run dirs for the last-activity seed *here*, before `Inner` exists — so the
        // one filesystem walk this map costs can never end up inside the registry lock the
        // log/trace fan-out takes (the same discipline the served backfill states below).
        let last_activity_at = boot_activity_seed(runs_base.as_deref(), seed, boot);
        // …and, off the same dirs and in the same pre-`Inner` window, each service's whole
        // **run history** (`Runs`/`Failures`/`Total run time`/`Avg run time`): the counters a
        // client attaching to a just-booted daemon must read on its first frame, since none of
        // them can be recovered from a client-session fold. Stamped onto the seed copy that
        // becomes `Inner::services`, whence the attach snapshot's `..s.clone()` carries it out;
        // every run of *this* daemon generation is folded live instead (`emit_guarded`), so
        // nothing is counted twice.
        let history = backfill::run_history_seed(runs_base.as_deref(), seed);
        let mut services = seed.to_vec();
        for entry in &mut services {
            if let Some(folded) = history.get(&entry.name) {
                entry.runs_total = folded.runs_total;
                entry.run_failures_total = folded.run_failures_total;
                entry.run_time_total_ms = folded.run_time_total_ms;
                entry.ok_run_time_total_ms = folded.ok_run_time_total_ms;
            }
        }
        // Kept for the TCP bind narration below — `daemon_log` itself moves into `Inner`.
        let tcp_log = daemon_log.clone();
        let shared: Shared = Arc::new(Mutex::new(Inner {
            clients: Vec::new(),
            services,
            run_started_at: HashMap::new(),
            next_run_at: HashMap::new(),
            last_activity_at,
            // The seed states (`starting` for an autostart service that has not armed yet,
            // `stopped` for one that never will) are entered *now*, at boot — and nothing
            // re-emits them on the **boot** path (the reporter's `starting` belongs to a
            // re-arm, which by definition has not happened yet), so without this stamp those
            // two states would have no entry and a late attach would fall back to the attach
            // instant for exactly the badge this field exists to fix.
            state_entered_at: seed
                .iter()
                .map(|s| (s.name.clone(), boot))
                .collect::<HashMap<_, _>>(),
            started_at: boot,
            next_id: 0,
            view_state: None,
            quitting_since: None,
            runs_base,
            daemon_log,
            status: None,
            lanes: None,
            host_load: None,
            config_path: None,
            doctor_running: Arc::new(AtomicBool::new(false)),
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let mut handles = Vec::new();

        // The UDS accept loop: local trust, welcomes with `auth: none`.
        {
            let shared = Arc::clone(&shared);
            let stop = Arc::clone(&stop);
            let control = control.clone();
            let reload = Arc::clone(&reload);
            if let Ok(handle) =
                std::thread::Builder::new()
                    .name("afkd-host".into())
                    .spawn(move || {
                        accept_loop(
                            listener,
                            AuthPolicy::LocalTrust,
                            &shared,
                            &control,
                            &reload,
                            &stop,
                            ENDPOINT_UDS,
                        )
                    })
            {
                handles.push(handle);
            }
        }

        // The optional TCP accept loop: password-gated, unless the bind opted out (§6
        // amendment). A bad address / bind error degrades to UDS-only with a warning, never
        // aborts the daemon (observability plumbing).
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
                    let reload = Arc::clone(&reload);
                    // Say what was bound, and — for an open endpoint — that anyone who can
                    // reach the address can attach. The stderr line names a non-loopback
                    // address specifically: this is the layer that *has* the parsed
                    // `SocketAddr`, so the static config warning stays address-blind.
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
                                tcp_listener,
                                ep.auth,
                                &shared,
                                &control,
                                &reload,
                                &stop,
                                ENDPOINT_TCP,
                            )
                        })
                    {
                        handles.push(handle);
                    }
                }
                Err(err) => eprintln!(
                    "afkd: cannot bind the TCP endpoint {}: {err}; afkd top TCP endpoint disabled",
                    ep.listen
                ),
            }
        }

        Ok(SocketHost {
            shared,
            stop,
            handles: Mutex::new(handles),
            socket_path: socket_path.to_path_buf(),
            #[cfg(test)]
            tcp_addr,
        })
    }

    /// Wrap `inner` in a [`BroadcastReporter`] over this host's registry: it forwards
    /// every event to `inner` (so the daemon's `HeadlessReporter` — status file,
    /// running set, daemon log — keeps working) and fans it out to every attached
    /// client. This is the one `Reporter` the run wires to **both** `build_first` and
    /// the supervisor, so trigger-origin diagnostics and run/lifecycle events alike
    /// reach clients.
    ///
    /// `orphans` is the run's shared orphan stash (the config-of-record's half): the
    /// reporter releases a stopped orphan's entry and drops its card on that edge. Passed
    /// per-reporter rather than through [`SocketHost::start`] so the host itself stays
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

    /// Broadcast a config-reload outcome to every attached client as a
    /// [`Frame::Meta(Meta::Reloaded)`], so `Ctrl+R` lands in the client footer
    /// (the daemon narrates the same text to its own stderr). The host stays a
    /// pure relay: it is handed a finished outcome and `String`, never a config. Folds no
    /// per-service state (a reload message carries none), so it cannot desync a
    /// client's card model — it only posts a transient flash. Best-effort: a
    /// full or gone client is pruned on a failed `try_send`, and a broadcast with
    /// zero clients attached is a no-op.
    ///
    /// This is the arm both **failures** and the no-change fast path take, so the outcome
    /// is a parameter: the caller in `headless.rs` is the one that knows which. So are the
    /// config's `warnings`: the no-change fast path carries the daemon's, a failure none.
    pub(crate) fn broadcast_reload(
        &self,
        outcome: ReloadOutcome,
        message: String,
        warnings: Vec<String>,
    ) {
        let line = framed(&Frame::Meta(Meta::Reloaded {
            message,
            outcome,
            added: Vec::new(),
            changed: Vec::new(),
            orphaned: Vec::new(),
            adopted: Vec::new(),
            dropped: Vec::new(),
            stale: Vec::new(),
            order: Vec::new(),
            warnings,
        }));
        lock(&self.shared).broadcast(&line);
    }

    /// Broadcast one host-load reading to every attached client as a
    /// [`Frame::Meta(Meta::HostLoad)`] (ADR-0080), and **retain** it as the seed a client
    /// attaching before the next tick is given.
    ///
    /// Takes the sample, not a frame: [`broadcast_reload`](Self::broadcast_reload) takes
    /// domain values and builds the `Meta` itself, and doing the same here keeps `proto` out
    /// of the daemon caller's signature and puts the one `hostload::HostLoad → Meta` mapping
    /// in the host, where the frame is built.
    ///
    /// The store and the fan-out share **one** lock acquisition, so a client attaching
    /// between them cannot be seeded with a reading it is also about to receive live — and if
    /// it were, a duplicate load frame is idempotent by construction (last write wins).
    /// Best-effort like every other broadcast: a full or gone client is pruned on a failed
    /// `try_send`, losing a frame costs nothing (another lands next second), and a broadcast
    /// with zero clients attached is a no-op — the sampler ticks regardless of who is
    /// watching, so the delta after a quiet stretch is still "now".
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

    /// Broadcast an **applied** reload's outcome plus its per-service reconcile
    /// verdicts (ADR-0028 across the ADR-0060 split): a [`Meta::Reloaded`] carrying
    /// the `added` services with their full seed metadata, the `changed` services
    /// whose wire metadata drifted, the `orphaned` names (the client lights the 🪦
    /// orphan marker), and the `adopted` names (which clear it). Unlike the message-only
    /// [`broadcast_reload`](Self::broadcast_reload), an added service also **upserts**
    /// into the seed registry under the one lock, so a *late-attaching* client's
    /// `Snapshot` carries the real trigger label/detail + sandbox flag rather than the
    /// blank husk `BroadcastReporter::emit` would otherwise append for a name the boot
    /// seed never saw. A changed service **metadata-merges** onto its existing entry —
    /// only the metadata fields, never the live `state`/`busy_ms` — so a late attach
    /// reads the new group without a client's in-flight run being clobbered.
    /// `orphaned`/`adopted` set/clear the snapshot entry's `orphan` bit under the same
    /// lock — a removed-but-still-**running** service stays in the registry, so a late
    /// attach snapshots the sigil the broadcast lit (and re-adoption clears it). Each
    /// `stale` name sets the entry's durable `stale` bit the same way (the 🕸️ marker for a
    /// changed running service), cleared later on the re-arm rather than by a reconcile. The
    /// `dropped` names (removed-and-not-running services)
    /// ride the frame *and* are **retained out** of the seed registry under the same
    /// lock — so a *late attach* / reconnect no longer re-seeds the ghost row a
    /// live-event-only fix would leave behind. The post-reload `order` (every configured
    /// service name in config order) rides the frame *and* re-sorts the seed registry under
    /// the same lock, so neither the live view nor a late attach renders an added service
    /// appended past its config position (ADR-0066). Best-effort fan-out, pruning a full or
    /// gone client on a failed `try_send`.
    ///
    /// The frame's [`ReloadOutcome`] is hard-coded [`Applied`](ReloadOutcome::Applied)
    /// rather than taken as a ninth parameter: this **is** the applied arm — reaching it
    /// means the config built, reconciled and swapped — so a parameter that could only ever
    /// carry the one value would be a lie in the signature.
    // Six reconcile verdict lists + the config order + the message + the config's warnings:
    // one param per independent verdict class (added/changed/orphaned/adopted/dropped/stale),
    // mirroring `Meta::Reloaded`'s fields.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn broadcast_reload_result(
        &self,
        message: String,
        mut added: Vec<ServiceState>,
        mut changed: Vec<ServiceState>,
        orphaned: Vec<String>,
        adopted: Vec<String>,
        dropped: Vec<String>,
        stale: Vec<String>,
        order: Vec<String>,
        warnings: Vec<String>,
    ) {
        // Each crossing card's lane capacity comes off the live registry, exactly as the attach
        // snapshot's does — the reload has already re-asserted the declared capacities by now, so
        // an added service on a lane an operator had widened crosses with the reset value.
        let lanes = lock(&self.shared).lanes.clone();
        for svc in added.iter_mut().chain(changed.iter_mut()) {
            stamp_capacity(lanes.as_ref(), svc);
        }
        let line = framed(&Frame::Meta(Meta::Reloaded {
            message,
            outcome: ReloadOutcome::Applied,
            added: added.clone(),
            changed: changed.clone(),
            orphaned: orphaned.clone(),
            adopted: adopted.clone(),
            dropped: dropped.clone(),
            stale: stale.clone(),
            order: order.clone(),
            warnings,
        }));
        let mut inner = lock(&self.shared);
        // Upsert each added service's full metadata so a late attach snapshots it
        // correctly: overwrite a pre-existing (husk) entry's fields on a name match,
        // else push the full entry.
        for svc in added {
            // An added service enters its seed state at the reload, so (re-)stamp its dwell:
            // the upsert replaces any husk entry's coarse `state` wholesale.
            inner
                .state_entered_at
                .insert(svc.name.clone(), Instant::now());
            match inner.services.iter_mut().find(|s| s.name == svc.name) {
                Some(entry) => *entry = carry_run_history(entry, svc),
                None => inner.services.push(svc),
            }
        }
        // Merge each changed service's fresh **metadata** onto its snapshot entry so a
        // late attach reads the new group/trigger/sandbox/lane rather than the boot seed —
        // leaving the entry's live coarse `state`/`busy_ms` (a client's in-flight run)
        // untouched — and, with the state, its `state_entered_at` dwell: a metadata merge is
        // not a transition. A name the seed never saw is pushed whole as a fallback.
        for svc in changed {
            match inner.services.iter_mut().find(|s| s.name == svc.name) {
                Some(entry) => {
                    entry.trigger_label = svc.trigger_label;
                    entry.trigger_detail = svc.trigger_detail;
                    entry.trigger_fields = svc.trigger_fields;
                    entry.confined = svc.confined;
                    entry.group = svc.group;
                    entry.icon = svc.icon;
                    entry.description = svc.description;
                    entry.queue = svc.queue;
                    entry.queue_priority = svc.queue_priority;
                    entry.is_poller = svc.is_poller;
                }
                None => inner.services.push(svc),
            }
        }
        // Prune each dropped service from the seed registry so a late attach / reconnect
        // agrees with the live view — the snapshot half of the fix. A name is never both
        // added/changed and dropped, so this runs after the upserts safely. The very same
        // prune the stop-edge drop performs (`prune_service`), so the two drop paths cannot
        // drift.
        for name in &dropped {
            prune_service(&mut inner, name);
        }
        // Fold the two reconcile verdicts that leave the service *running* into the
        // snapshot entry's durable `orphan` bit: an orphaned name lights it, an adopted
        // name clears it — so the daemon's replayed truth matches its broadcast truth and
        // a late attach / reconnect draws the 🪦 marker (or clears it) from the snapshot
        // alone.
        // Orphaned/adopted names are removed-but-running, hence disjoint from
        // added/changed/dropped, so this fold runs after the upserts safely.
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
        // Fold the reconcile "stale" verdict into the snapshot entry's durable `stale` bit,
        // exactly as `orphaned` folds `orphan`: a changed-but-running service lights the 🕸️
        // stale marker so a late attach / reconnect draws it from the snapshot alone. Cleared
        // not by a reconcile event but by the re-arm (`BroadcastReporter::service_armed`) —
        // adoption is a runtime act, not a reconcile verdict. Stale names are running (the changed subset), hence
        // disjoint from dropped, so this fold runs after the upserts safely.
        for name in stale {
            if let Some(entry) = inner.services.iter_mut().find(|s| s.name == name) {
                entry.stale = true;
            }
        }
        // Finally, with every upsert/merge/prune settled, restore the registry to the
        // post-reload **config order** — the same stable sort by `config_order_rank` the
        // client's live fold runs, so a late attach / reconnect snapshots the order the
        // attached clients already render rather than the append order the upserts left
        // (ADR-0066). An empty `order` (no-change/failed reload) leaves the registry alone.
        if !order.is_empty() {
            inner
                .services
                .sort_by_key(|svc| config_order_rank(&order, &svc.name));
        }
        inner.broadcast(&line);
    }

    /// Broadcast a **minted** `instances auto` copy (ADR-0047): a [`Meta::Spawned`]
    /// carrying the copy's full seed metadata plus the pool-spliced `order`, and the
    /// registry upsert that makes a *late* attach snapshot the same card at the same
    /// position. The `added`-handling of [`broadcast_reload_result`](Self::broadcast_reload_result)
    /// for exactly one service, under one lock: stamp the entry's dwell, upsert it (a
    /// husk entry `BroadcastReporter::emit` may have appended is overwritten wholesale),
    /// re-sort by the carried order, then fan the frame out.
    pub(crate) fn broadcast_spawned(&self, mut service: ServiceState, order: Vec<String>) {
        // The minted copy shares its base's lane, so it must cross with that lane's live
        // capacity — a pool copy arriving on a widened lane renders the widened number.
        stamp_capacity(lock(&self.shared).lanes.clone().as_ref(), &mut service);
        let line = framed(&Frame::Meta(Meta::Spawned {
            service: Box::new(service.clone()),
            order: order.clone(),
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
                .sort_by_key(|svc| config_order_rank(&order, &svc.name));
        }
        inner.broadcast(&line);
    }

    /// Pull a **retired** `instances auto` copy's card (ADR-0047), through the same
    /// [`drop_card`] seam the orphan-stopped edge uses — one drop path, two callers.
    /// `reason` is what the daemon log records beside the drop.
    pub(crate) fn drop_service(&self, service: &str, reason: &str) {
        drop_card(&self.shared, service, reason);
    }

    /// Publish this host's registry as the process-global log-broadcast target
    /// (ADR-0063), so the per-service sinks minted deep in the build path
    /// ([`tap_log_broadcast`]) fan their lines out to attached clients. Set **once**
    /// by the headless daemon; the `OnceLock` ignores a second call. Never set by the
    /// hermetic `validate`/`doctor` build, so its `build_service` stays a transparent
    /// pass-through (see [`tap_log_broadcast`]).
    pub(crate) fn install_log_broadcast(&self) {
        let _ = LOG_BROADCAST.set(Arc::clone(&self.shared));
    }

    /// Hand the registry the daemon's status handle (ADR-0079 §2b), so a
    /// [`Command::Status`] query is answered from the *live* model rather than from the
    /// file it happens to have flushed. Called once by `run_headless` where the handle is
    /// minted; a host that is never given one answers the query with a `Meta::Error`.
    pub(crate) fn set_status(&self, status: Arc<crate::status::StatusHandle>) {
        lock(&self.shared).status = Some(status);
    }

    /// Hand the registry the config file this daemon loaded (ADR-0079 §2f), so a
    /// [`Command::Doctor`] query has a config to run its readiness pass against. Called once
    /// by `run_headless` beside [`set_status`](Self::set_status), for the same reason it is a
    /// setter and not a [`SocketHost::start`] parameter: it is a collaborator only the daemon
    /// path has, and `start` already sits at clippy's argument threshold. A host that is never
    /// given one answers the query with a `Meta::Error`.
    pub(crate) fn set_config_path(&self, path: &Path) {
        lock(&self.shared).config_path = Some(path.to_path_buf());
    }

    /// Hand the registry the daemon's live queue lanes, so a [`Command::QueueCapacity`]
    /// moves the lane the runs actually wait on and the attach snapshot reads each card's
    /// capacity off it. Called once by `run_headless` with the retained registry the boot
    /// build returned; a host that is never given one refuses the command as an unknown lane
    /// and stamps no capacity.
    ///
    /// A setter rather than a [`SocketHost::start`] parameter, like
    /// [`install_log_broadcast`](Self::install_log_broadcast) and [`set_status`](Self::set_status):
    /// it is a collaborator only the daemon path has, and `start` already sits at clippy's
    /// argument threshold.
    pub(crate) fn set_lanes(&self, lanes: Arc<QueueRegistry>) {
        lock(&self.shared).lanes = Some(lanes);
    }

    /// Broadcast one lane's **effective** capacity to every attached client as a
    /// [`Meta::QueueCapacity`], so every dashboard's cards on that lane — and therefore
    /// every operator's next `+`/`-` — start from the same number.
    ///
    /// One lane per call: the two callers (the mux's queue command and the reload's
    /// re-assert) share exactly one broadcaster, and each decides for itself which lanes are
    /// worth a frame. Best-effort, pruning a full or gone client on a failed `try_send`, like
    /// every other fan-out here.
    pub(crate) fn broadcast_queue_capacity(&self, queue: &str, capacity: u32) {
        broadcast_lane(&self.shared, queue, capacity);
    }

    /// The seed registry's service names, in registry order — what a **late** attach
    /// snapshots (test observability, read by this module's own tests and by the reload
    /// tests in `headless`, which assert the pool-spliced order lands here).
    #[cfg(test)]
    pub(crate) fn registry_order(&self) -> Vec<String> {
        lock(&self.shared)
            .services
            .iter()
            .map(|s| s.name.clone())
            .collect()
    }

    /// The seed registry's **cards**, in registry order — the same list [`registry_order`]
    /// names, entries and all (test observability, read by the `headless` reload tests,
    /// which assert a cosmetic-only reload's fresh `icon` lands on the snapshot a late
    /// attach reads and not merely on the broadcast frame).
    ///
    /// [`registry_order`]: Self::registry_order
    #[cfg(test)]
    pub(crate) fn registry_cards(&self) -> Vec<ServiceState> {
        lock(&self.shared).services.clone()
    }

    /// The number of currently-attached clients (test observability).
    #[cfg(test)]
    fn client_count(&self) -> usize {
        lock(&self.shared).clients.len()
    }

    /// The TCP listener's bound address, when one was bound (test observability — also read
    /// by the `top` two-sided integration tests, hence `pub(crate)`).
    #[cfg(test)]
    pub(crate) fn tcp_addr(&self) -> Option<SocketAddr> {
        self.tcp_addr
    }
}

impl Drop for SocketHost {
    /// Wind the accept loops down, join them, and unlink the socket (clean-shutdown
    /// removal, §4). The optional TCP listener needs no unlink (a port, not a path).
    /// Per-connection handlers are detached and die on client EOF / process exit.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        for handle in lock(&self.handles).drain(..) {
            let _ = handle.join();
        }
        let _ = fs::remove_file(&self.socket_path);
    }
}

/// The broadcasting [`Reporter`] (§4 fan-out): each call forwards to the daemon's base
/// reporter, then folds the coarse per-service state onto its seed entry and broadcasts
/// the framed [`Frame::Event`] line to every attached client — pruning any whose queue
/// is full or gone (best-effort, never blocking).
struct BroadcastReporter {
    /// The daemon's base reporter (the `HeadlessReporter`), forwarded to untouched.
    inner: Arc<dyn Reporter>,
    /// The shared client + state registry.
    shared: Shared,
    /// The daemon's orphan stash, shared with the config-of-record: an orphan's stop edge
    /// releases its entry here and drops its card in the same act (ADR-0028 amendment).
    /// Off the daemon path — and when the UDS cannot bind, where no `BroadcastReporter`
    /// exists at all — nothing releases the stash until the next reload, today's
    /// behaviour: that path has no attached clients and no snapshot registry, so there is
    /// no card to drop either.
    orphans: Arc<OrphanStash>,
}

impl BroadcastReporter {
    /// Frame `event` as a JSONL line, then under the one lock apply the optional coarse
    /// state update for `service` and broadcast to every client, pruning on a failed
    /// `try_send`. The line is built **before** the lock; only the non-blocking
    /// state-insert + `try_send` fan-out happen while it is held.
    fn emit(&self, service: &str, state: Option<&str>, event: Event) {
        self.emit_guarded(service, None, state, event);
    }

    /// [`emit`](Self::emit) under a **compare-and-set** precondition: with `only_if` set,
    /// the fold *and* the broadcast happen only while the stored coarse state still reads
    /// it — otherwise nothing at all happens, not the fold and not the frame.
    ///
    /// For a signal that closes a window the service may already have left: a poller's
    /// `check_finished` arrives after the run its check started has finished (`armed`) or
    /// after a drain cut it (`stopping`), and in neither case may it emit a duplicate frame
    /// or drag the service back. The compare is read under the **one** lock `emit` already
    /// takes, so no window exists between it and the set. A service with no registry entry
    /// fails the compare — there is nothing to close.
    fn emit_guarded(
        &self,
        service: &str,
        only_if: Option<&str>,
        state: Option<&str>,
        event: Event,
    ) {
        // Extract the cumulative-usage delta before `event` moves into the frame, so it can
        // be folded under the *same* lock that broadcasts (below). `emit`'s lock also guards
        // the attach handler's snapshot build, so a concurrent attach is serialized against
        // this fold: it either sees the delta in the snapshot (and, not yet registered,
        // misses the broadcast) or registers first (and receives the broadcast, its snapshot
        // lacking the delta) — the client counts each finish exactly once.
        let usage = match &event {
            Event::AgentFinished {
                turns,
                tokens,
                cost,
                ..
            } => Some((
                turns.unwrap_or(0) as u64,
                tokens.unwrap_or(0),
                cost.unwrap_or(0.0),
            )),
            _ => None,
        };
        // The same extraction for a **completed run**, whose `(succeeded, elapsed_ms)` extends
        // the boot-seeded run history ([`backfill::run_history_seed`]) from this generation on.
        // Same lock, same entry, so the usage fold's exactly-once argument carries over verbatim:
        // a concurrent attach either sees this delta in the snapshot or receives the broadcast,
        // never both and never neither.
        let completed = match &event {
            Event::RunOk { elapsed_ms, .. } => Some((true, *elapsed_ms)),
            Event::RunFailed { elapsed_ms, .. } => Some((false, *elapsed_ms)),
            _ => None,
        };
        // A poisoned force-abandon rides `ServiceCrashed { poisoned: true }`: capture the bit
        // before `event` moves into the frame, so it can be made durable on the stored entry
        // (below) under the same lock that guards the attach snapshot — a reconnect then reads
        // the poison from the snapshot, not only the transient live edge (blocking #2).
        let poison = matches!(&event, Event::ServiceCrashed { poisoned: true, .. });
        // …and the edge that lifts it again: `ServicePaused { paused: true }` is the
        // supervisor's terminal-stop edge, which a poisoned service reaches by exactly one
        // route — `finish_stop`'s reclaim, once the abandoned thread finally joined. So a
        // reconnect after a reclaim reads a plain `stopped` entry, not a stale poison.
        let reclaim = matches!(&event, Event::ServicePaused { paused: true, .. });
        let line = framed(&Frame::Event(event));
        let mut inner = lock(&self.shared);
        if let Some(only_if) = only_if {
            // The compare, first thing under the lock the set below runs in: a service that
            // has moved on (or was never registered) closes nothing.
            if !inner
                .services
                .iter()
                .any(|s| s.name == service && s.state == only_if)
            {
                return;
            }
        }
        if let Some((turns, tokens, cost)) = usage {
            // Accumulate onto the seed entry (the preceding `busy` state event created it via
            // the append path below), leaving the coarse `state` untouched — usage folds
            // independently of the state machine.
            if let Some(entry) = inner.services.iter_mut().find(|s| s.name == service) {
                entry.turns += turns;
                entry.tokens += tokens;
                entry.cost += cost;
            }
        }
        if let Some(state) = state {
            // Stamp the state-entry instant on a real *change* only (the `CardModel::enter`
            // rule, ADR-0034): a no-op re-emit of the state a service is already in must not
            // reset its dwell, or a long `Stopping` would read as freshly entered. Read before
            // the fold below, which is what overwrites the state being compared against.
            let changed = inner
                .services
                .iter()
                .find(|s| s.name == service)
                .is_none_or(|entry| entry.state != state);
            if changed {
                inner
                    .state_entered_at
                    .insert(service.to_string(), Instant::now());
            }
            // Fold onto the matching entry's coarse state, leaving its immutable seed
            // metadata intact. A reload-added service the seed never saw is appended
            // with default metadata (name + state only) so its events still surface.
            match inner.services.iter_mut().find(|s| s.name == service) {
                Some(entry) => {
                    entry.state = state.to_string();
                    // Persist the poison bit on the entry so the attach snapshot carries it
                    // (blocking #2), and clear it on the reclaim — the poison lasts exactly
                    // as long as the abandoned thread does. Every other state fold leaves it
                    // alone: only those two edges say anything about that thread.
                    if poison {
                        entry.poisoned = true;
                    } else if reclaim {
                        entry.poisoned = false;
                    }
                }
                // A husk names a service the boot seed never saw, so it has no config
                // metadata, no run history (the boot scan never walked its dirs; the live fold
                // below counts its runs from here on) and no stored `state_ms` (the stamp for
                // this first state went into `state_entered_at` just above, and the snapshot
                // crosses it).
                None => inner.services.push(ServiceState {
                    name: service.to_string(),
                    state: state.to_string(),
                    poisoned: poison,
                    ..ServiceState::default()
                }),
            }
            // Track the in-flight run's start so the snapshot can stamp its elapsed. A
            // run begins at `busy` and settles at `armed`/`stopped`/`crashed`, or is
            // discarded at `starting` (a re-arm spawns a fresh thread, so no run of the
            // instance the restart interrupted can still be in flight — and without this
            // the restart route `busy → stopping → starting` would leave the marker
            // standing, so a reconnect would read a growing `busy_ms` under a `Starting`
            // badge and the served backfill would arm run seams for a run that ended);
            // `stopping` (a drain) leaves the marker, since the run may still be running.
            // The two pre-run states, `queued` and `checking`, touch it deliberately in
            // **neither** direction: the run has not begun, so there is nothing to stamp,
            // and the `busy` that follows a claim is what starts the clock — which is what
            // keeps the lane wait and the board check out of `busy_ms`.
            match state {
                "busy" => {
                    inner
                        .run_started_at
                        .entry(service.to_string())
                        .or_insert_with(Instant::now);
                }
                "armed" | "starting" | "stopped" | "crashed" => {
                    inner.run_started_at.remove(service);
                }
                _ => {}
            }
            // Manage the next-run deadline in lock-step (ADR-0070 §5 "exactly one timing
            // cell live"): a run in flight (`busy`), a beat waiting at a lane's door
            // (`queued`) and one looking at its board (`checking`) all have no next run,
            // a service still running its `init` (`starting`) is not armed yet, and a stopped
            // or crashed one is not armed at all — clear all six. `armed` leaves it
            // alone: the drive loop re-reports the fresh deadline via
            // `service_next_run` on its next beat, and `stopping` (a drain, the daemon
            // exiting) is a harmless transient.
            match state {
                "busy" | "queued" | "checking" | "starting" | "stopped" | "crashed" => {
                    inner.next_run_at.remove(service);
                }
                _ => {}
            }
        }
        // Fold the completed run onto the entry, **after** the state block above — both run
        // events carry `state = Some("armed")`, and that block is what *appends* an entry for a
        // service the boot seed never saw, so folding afterwards counts a husk's first completed
        // run instead of dropping it. Both verdicts bump the run count and the cumulative wall
        // time (a failed run really did spend it running); only a failure bumps the fault count,
        // and only a success feeds the average's numerator — so `failures ⊆ runs` and
        // `ok_run_time ⊆ run_time` hold on this half exactly as they do on the boot seed's.
        if let Some((succeeded, elapsed_ms)) = completed {
            if let Some(entry) = inner.services.iter_mut().find(|s| s.name == service) {
                entry.runs_total += 1;
                entry.run_time_total_ms += elapsed_ms;
                if succeeded {
                    entry.ok_run_time_total_ms += elapsed_ms;
                } else {
                    entry.run_failures_total += 1;
                }
            }
        }
        // Prune-on-failure: a full or disconnected client is dropped (best-effort).
        inner.broadcast(&line);
    }
}

impl Reporter for BroadcastReporter {
    fn service_armed(&self, service: &str) {
        self.inner.service_armed(service);
        // A re-arm adopts the staged recipe (the operator's `r`), so the drift is now zero:
        // clear the durable `stale` bit on the snapshot entry, the once-per-rearm counterpart
        // to `orphaned`/`adopted`. Hooked here — not on the coarse `"armed"` state fold in
        // `emit`, which also runs on `run_ok`/`run_failed` — so a plain finished run never
        // clears the sigil while the instance still runs the old recipe.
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
                service: service.to_string(),
            },
        );
    }

    fn service_paused(&self, service: &str, paused: bool) {
        self.inner.service_paused(service, paused);
        // `rearm` emits `paused(false)` **before** it spawns the thread, so the resume
        // mirror is `starting`, not `armed`: `init` has not run yet, and the engine's own
        // `service_armed` (post-`init`) is what lands `armed`. Folding it to `armed` here
        // made the coarse state actively false for the whole of a blocking `init`, so a
        // client attaching mid-start read `Idle`.
        let state = if paused { "stopped" } else { "starting" };
        self.emit(
            service,
            Some(state),
            Event::ServicePaused {
                service: service.to_string(),
                paused,
            },
        );
        // A **stopped orphan** has nothing left to show — it is out of the config and no
        // longer running — so its card goes now rather than at a reload that may never come
        // (ADR-0028 amendment). `release` is both the test and the act: a name is stashed iff
        // it is a removed-but-still-running service, so a configured (parked) service and a
        // second stop edge for the same orphan both take the false branch. That is also what
        // makes the hook inert at the `service_paused(true)` emitters this is *not* aimed at
        // (a boot-park, a stop of an unknown name, a stop of an already-`Stopped` entry): the
        // stash cannot hold those names. Deliberately *after* `emit`, whose husk-append arm
        // would otherwise re-create the very registry entry the drop prunes.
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
                service: service.to_string(),
            },
        );
    }

    fn queue_waiting(&self, service: &str, queue: &str) {
        self.inner.queue_waiting(service, queue);
        // A wait is not a run: the coarse state is its own `queued`, and the `busy` the
        // acquire's `run_started` folds next is what starts the run clock. So the
        // snapshot's `busy_ms` — and with it the info view's `Total run time` and `afkd
        // status`'s `run` — stays free of the wait, while the badge's elapsed rides the
        // `state_ms` `emit` stamps for free on a real change.
        self.emit(
            service,
            Some("queued"),
            Event::ServiceQueued {
                service: service.to_string(),
                queue: queue.to_string(),
            },
        );
    }

    fn check_started(&self, service: &str) {
        self.inner.check_started(service);
        // A check is not a run either: its own coarse state, folded exactly as `queued` is
        // — `run_started_at` untouched in both directions, so the tens of seconds a board
        // read costs never enter `busy_ms`, the info view's `Total run time` or `afkd
        // status`'s `run`. The badge's elapsed rides the `state_ms` `emit` stamps on the
        // change, and the fold clears the countdown the drive loop already blanked.
        self.emit(
            service,
            Some("checking"),
            Event::ServiceChecking {
                service: service.to_string(),
            },
        );
    }

    fn check_finished(&self, service: &str) {
        self.inner.check_finished(service);
        // Back to the coarse `armed` the check interrupted — but only if the check is still
        // what the service is doing. The guard that raises this spans the beat, so it lands
        // *after* whatever the check started: a beat that claimed a unit is already `armed`
        // from its `run_ok` (so the close must be silent, not a duplicate frame), and one a
        // stop cut is `stopping`/`stopped` from the drain (so the close must not resurrect
        // it). Deliberately **not** through `service_armed`, whose re-arm hook clears the
        // durable `stale` sigil: looking at a board says nothing about which recipe the
        // instance runs, so erasing that warning here would be silent. The `"armed"` fold in
        // `emit` is right on its own terms: it clears `run_started_at` (no run began) and
        // leaves `next_run_at` for the drive loop's next beat to re-report.
        self.emit_guarded(
            service,
            Some("checking"),
            Some("armed"),
            Event::ServiceCheckDone {
                service: service.to_string(),
            },
        );
    }

    fn run_started(&self, service: &str) {
        self.inner.run_started(service);
        self.emit(
            service,
            Some("busy"),
            Event::RunStarted {
                service: service.to_string(),
            },
        );
    }

    fn step_entered(&self, service: &str, breadcrumb: &str) {
        self.inner.step_entered(service, breadcrumb);
        // A step within a run does not move the coarse state (it stays `busy`).
        self.emit(
            service,
            None,
            Event::StepEntered {
                service: service.to_string(),
                breadcrumb: breadcrumb.to_string(),
            },
        );
    }

    fn run_ok(&self, service: &str, elapsed: Duration) {
        self.inner.run_ok(service, elapsed);
        self.emit(
            service,
            Some("armed"),
            Event::RunOk {
                service: service.to_string(),
                elapsed_ms: elapsed.as_millis() as u64,
            },
        );
    }

    fn run_failed(&self, service: &str, reason: &str, elapsed: Duration) {
        self.inner.run_failed(service, reason, elapsed);
        // A failed run leaves the service armed and idle (not crashed).
        self.emit(
            service,
            Some("armed"),
            Event::RunFailed {
                service: service.to_string(),
                reason: reason.to_string(),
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
                service: service.to_string(),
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
                service: service.to_string(),
                reason: reason.to_string(),
            },
        );
    }

    fn service_crashed(&self, service: &str, reason: &str) {
        self.inner.service_crashed(service, reason);
        self.emit(
            service,
            Some("crashed"),
            Event::ServiceCrashed {
                service: service.to_string(),
                reason: reason.to_string(),
                poisoned: false,
            },
        );
    }

    fn service_abandoned(&self, service: &str, reason: &str) {
        self.inner.service_abandoned(service, reason);
        // A force-abandon rides the same coarse `crashed` state + `ServiceCrashed` event as a
        // plain crash, but carries `poisoned: true` — so the client renders a Crashed card
        // that refuses `[s]`, and `emit` makes the poison durable on the stored entry (so a
        // reconnect re-seeds it from the snapshot, blocking #2).
        self.emit(
            service,
            Some("crashed"),
            Event::ServiceCrashed {
                service: service.to_string(),
                reason: reason.to_string(),
                poisoned: true,
            },
        );
    }

    fn quit_requested(&self, service: &str) {
        // Forward only — the inbox raise the daemon selects on. `afkd_quit` reaches the
        // supervisor's drain edge like any other interrupt, and the drain announces itself
        // once via `draining` → `Meta::Quitting`; a per-service quit event would be a
        // redundant second trigger, so it is no longer put on the wire.
        self.inner.quit_requested(service);
    }

    fn reload_requested(&self, service: &str) -> Result<(), String> {
        // Forward only — the inner `HeadlessReporter` enqueues onto the existing
        // coalescing reload channel (or refuses, quitting), and the reload's verdicts
        // already reach clients via `broadcast_reload_result`; no new per-service wire
        // frame is needed.
        self.inner.reload_requested(service)
    }

    fn queue_capacity_requested(&self, service: &str, queue: &str, capacity: usize) {
        // Forward first: the inner `HeadlessReporter` is where the apply and the transcript
        // line live. Then — unlike the two verbs above — **broadcast**, because a capacity
        // changed from a config body must reach every attached dashboard exactly as one
        // changed with `+` does, or two operators disagree about the same lane. The
        // effective capacity is read back off the registry rather than taken from the request:
        // the clamp lives one layer in, and the lane's own state is the truth.
        self.inner
            .queue_capacity_requested(service, queue, capacity);
        let lanes = lock(&self.shared).lanes.clone();
        if let Some(effective) = lanes.and_then(|lanes| lane_capacity(&lanes, queue)) {
            broadcast_lane(&self.shared, queue, effective);
        }
    }

    fn draining(&self) {
        self.inner.draining();
        // The daemon crossed its drain edge: stamp the shared fact (so a client attaching
        // after this seeds `Quitting` from the snapshot) and broadcast the announcement
        // once to every attached client, pruning any whose queue is full or gone — the same
        // best-effort fan-out `emit` uses.
        let line = framed(&Frame::Meta(Meta::Quitting));
        let mut inner = lock(&self.shared);
        inner.quitting_since = Some(Instant::now());
        inner.broadcast(&line);
    }

    fn service_next_run(&self, service: &str, remaining: Option<Duration>) {
        self.inner.service_next_run(service, remaining);
        // Store the deadline (not the remaining) so the attach snapshot can recompute a
        // fresh countdown at any later instant (ADR-0070 §2) **and** broadcast the fresh
        // remaining as a live frame so an already-attached client re-anchors between
        // snapshots. A poller re-reports a fresh short interval every beat; without the live
        // push the client's one-time snapshot stamp decays to `0s` and sticks. The frame is
        // additive over the durable map — a late attach still seeds fresh from the snapshot.
        let next_ms = remaining.map(|d| d.as_millis() as u64);
        let line = framed(&Frame::Event(Event::ServiceNextRun {
            service: service.to_string(),
            next_ms,
        }));
        let mut inner = lock(&self.shared);
        match remaining {
            Some(d) => {
                inner
                    .next_run_at
                    .insert(service.to_string(), Instant::now() + d);
            }
            None => {
                inner.next_run_at.remove(service);
            }
        }
        // Best-effort fan-out + prune, the same posture every other broadcaster uses.
        inner.broadcast(&line);
    }
}

/// The process-global log-broadcast target (ADR-0063): the headless daemon's client
/// registry, published once via [`SocketHost::install_log_broadcast`] and read deep in
/// the build path by [`tap_log_broadcast`]. A `OnceLock` — not a per-service param —
/// because `LogSink::write_line` carries no service name, so the broadcasting sink must
/// be minted per service where the base sink already is, without threading a param
/// through the whole `build_*` chain. Mirrors the `set_claim_journal` daemon-singleton
/// precedent (`claims.rs`); left unset by every non-daemon path, so their taps are
/// transparent pass-throughs.
static LOG_BROADCAST: OnceLock<Shared> = OnceLock::new();

/// Wrap `inner` in a [`BroadcastLogSink`] over the installed daemon registry, or return
/// `inner` unchanged when no daemon has published one (ADR-0063). Minted per service in
/// `build_service`, so the sink captures its `service` name for the wire frame. The
/// `None` arm is the hermetic `validate`/`doctor` build (the global is never set there),
/// a zero-behaviour-change pass-through.
pub(crate) fn tap_log_broadcast(service: &str, inner: Arc<dyn LogSink>) -> Arc<dyn LogSink> {
    match LOG_BROADCAST.get() {
        Some(shared) => Arc::new(BroadcastLogSink {
            service: service.to_string(),
            inner,
            shared: Arc::clone(shared),
        }),
        None => inner,
    }
}

/// The broadcasting [`LogSink`] (ADR-0063 §3): the sibling of [`BroadcastReporter`] for
/// the third engine seam. Each `write_line` forwards to the base `inner` sink first (this
/// wrapper contributes nothing of its own to the headless console), then fans each physical
/// line out as a
/// [`Frame::Log`] to every attached client. Captures `service` at construction because
/// `LogSink::write_line` carries only `(stream, bytes)`.
///
/// The **one** deliberate divergence from the reporter is the prune rule: the reporter
/// drops a client on a failed `try_send` (a lost event desyncs its fold), the log sink
/// **retains every client** — a dropped log frame is fine (logs are lossy by ADR-0027
/// contract), so the *frame* is dropped, not the client (§3). A backed-up client is
/// still pruned by the next *event* or by EOF. `try_send` is non-blocking under the
/// lock, so the supervisor hot path is never back-pressured (the `LogSink` contract).
struct BroadcastLogSink {
    /// The service whose lines this sink tags on the wire (captured at construction).
    service: String,
    /// The base sink (the daemon's per-service console `StdioSink`), handed the line
    /// byte-for-byte so this wrapper changes nothing about what it writes.
    inner: Arc<dyn LogSink>,
    /// The shared client + state registry (the same one the reporter fans over).
    shared: Shared,
}

impl BroadcastLogSink {
    /// Frame one already-split physical `chunk` as a [`Frame::Log`] JSONL line and
    /// `try_send` it to every client, retaining all of them (drop-the-frame-not-the
    /// -client, §3). Lossy-decodes and trims the single trailing `\r?\n` — exactly as
    /// `ChannelLogSink::send_one` does, minus `sanitize` (a render concern the client
    /// applies on fold, §1). The line is built **before** the lock; only the
    /// non-blocking `try_send` fan-out happens while it is held.
    fn broadcast(&self, stream: LogStream, chunk: &[u8], node: Option<u64>) {
        let text = String::from_utf8_lossy(chunk);
        let trimmed = text.trim_end_matches('\n').trim_end_matches('\r');
        let line = framed(&Frame::Log(Log {
            service: self.service.clone(),
            stream,
            line: trimmed.to_string(),
            node,
        }));
        lock(&self.shared).offer_run_output(&self.service, &line);
    }

    /// Forward to the base sink byte-for-byte, then fan each physical line out as a `log`
    /// frame carrying `node` (ADR-0068). The one fan-out site both `write_line` (the
    /// node-blind case, `None`) and `write_line_tagged` share, so the split rule stays in
    /// one place.
    fn fan_out(&self, stream: EngineLogStream, line: &[u8], node: Option<u64>) {
        // 1. Preserve the base sink byte-for-byte — the headless console (or JSON
        //    stream) is unchanged; the broadcast is purely additive.
        self.inner.write_line(stream, line);
        // 2. Fan each physical line out as a `log` frame. `split_inclusive` mirrors
        //    `ChannelLogSink`/`StampingSink` so no wire frame ever holds an embedded
        //    newline; an empty write emits one empty line, matching those sinks.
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
        // The tagged fan-out (ADR-0068): the daemon child branch taps `file_sink()` and
        // routes each `run_cmd`/agent line through here, so an attached client receives a
        // `Frame::Log` carrying the emitting node — while the base sink (the `run.log` file
        // half) records the line node-blind, unchanged.
        self.fan_out(stream, line, node);
    }
}

/// Wrap `inner` in a [`BroadcastTraceSink`] over the installed daemon registry — the same
/// [`LOG_BROADCAST`] registry the log tap reuses (clients are shared, so no second global
/// is needed) — or return `inner` unchanged when no daemon has published one (ADR-0068).
/// The exact analogue of [`tap_log_broadcast`]: minted per service in `build_service` so the
/// sink captures its `service` name for the wire frame, and the `inner` (the on-disk
/// `JsonlTraceSink`) is forwarded to **first**, so `trace.jsonl` is byte-for-byte unchanged.
/// The `None` arm is the hermetic `validate`/`doctor` build (the global is never set
/// there), a zero-behaviour-change pass-through.
pub(crate) fn tap_trace_broadcast(service: &str, inner: Arc<dyn TraceSink>) -> Arc<dyn TraceSink> {
    match LOG_BROADCAST.get() {
        Some(shared) => Arc::new(BroadcastTraceSink {
            service: service.to_string(),
            inner,
            shared: Arc::clone(shared),
        }),
        None => inner,
    }
}

/// The broadcasting [`TraceSink`] (ADR-0068): the fifth-seam sibling of
/// [`BroadcastLogSink`]. Each [`emit`](TraceSink::emit) forwards to the base `inner` sink
/// first (the on-disk `JsonlTraceSink`, so `trace.jsonl` is unchanged), then maps the engine
/// [`TraceEvent`](afkd_engine::trace::TraceEvent) into a [`Frame::Trace`] (tagged with the
/// captured `service`, since the engine event is serviceless) and `try_send`s it to every
/// attached client.
///
/// It takes the **lossy** prune rule (ADR-0068 decision 4, the log rule, *not* the
/// reporter's): a full client drops the **frame**, not the connection — a busy agent bursts
/// many nodes, and the client's fold reconciles the loss, so a slow client's disconnection
/// would be routine. A backed-up client is still pruned by the next *event* or by EOF.
/// `try_send` is non-blocking under the lock, so the interpreter's hot path is never
/// back-pressured (the [`TraceSink`] contract).
struct BroadcastTraceSink {
    /// The service whose events this sink tags on the wire (captured at construction).
    service: String,
    /// The base sink (the on-disk `JsonlTraceSink`), forwarded to first so the persisted
    /// `trace.jsonl` is byte-for-byte unchanged.
    inner: Arc<dyn TraceSink>,
    /// The shared client + state registry (the same one the reporter and log sink fan over).
    shared: Shared,
}

impl TraceSink for BroadcastTraceSink {
    fn emit(&self, ev: EngineTraceEvent) {
        // 1. The on-disk surface first, byte-for-byte the pre-existing behaviour — the wire
        //    fan-out is purely additive.
        self.inner.emit(ev.clone());
        // 2. Fan the event out as a `trace` frame, tagged with this sink's service.
        let line = framed(&Frame::Trace(Trace {
            service: self.service.clone(),
            event: trace_event_to_wire(ev),
        }));
        lock(&self.shared).offer_run_output(&self.service, &line);
    }
}

/// Map an engine [`TraceEvent`](afkd_engine::trace::TraceEvent) to its proto wire mirror —
/// the inverse of `top::trace_to_engine`, kept inline like `BroadcastLogSink`'s stream map.
/// `Opened` carries the node's identity + civil stamp; `Closed` its outcome + usage;
/// `Relabeled` an open node's new headline label.
fn trace_event_to_wire(ev: EngineTraceEvent) -> TraceEvent {
    match ev {
        EngineTraceEvent::Opened { node, at } => TraceEvent::Opened {
            node: trace_node_to_wire(node),
            at: stamp_to_wire(at),
        },
        EngineTraceEvent::Closed {
            id,
            status,
            elapsed_ms,
            out,
            cost,
            turns,
            tokens,
        } => TraceEvent::Closed {
            id,
            status: status_to_wire(status),
            elapsed_ms,
            out: out.map(outsize_to_wire),
            cost,
            turns,
            tokens,
        },
        EngineTraceEvent::Relabeled { id, label } => TraceEvent::Relabeled { id, label },
    }
}

/// Map an engine [`TraceNode`](afkd_engine::trace::TraceNode) to its wire mirror.
fn trace_node_to_wire(node: EngineTraceNode) -> TraceNode {
    TraceNode {
        id: node.id,
        parent: node.parent,
        kind: kind_to_wire(node.kind),
        label: node.label,
        detail: node.detail,
    }
}

/// Map an engine [`NodeKind`](afkd_engine::trace::NodeKind) to its wire mirror. The engine
/// enum has no `Unknown` variant (it only *emits* real kinds); the wire `Unknown` is
/// decode-only, so it never appears here.
fn kind_to_wire(kind: EngineNodeKind) -> NodeKind {
    match kind {
        EngineNodeKind::Workflow => NodeKind::Workflow,
        EngineNodeKind::Agent => NodeKind::Agent,
        EngineNodeKind::Cmd => NodeKind::Cmd,
        EngineNodeKind::Tool => NodeKind::Tool,
        EngineNodeKind::Sandbox => NodeKind::Sandbox,
        EngineNodeKind::Worktree => NodeKind::Worktree,
        EngineNodeKind::Guard => NodeKind::Guard,
        EngineNodeKind::Parallel => NodeKind::Parallel,
        EngineNodeKind::Repeat => NodeKind::Repeat,
        EngineNodeKind::Sleep => NodeKind::Sleep,
        EngineNodeKind::Fs => NodeKind::Fs,
        EngineNodeKind::Lifecycle => NodeKind::Lifecycle,
    }
}

/// Map an engine [`NodeStatus`](afkd_engine::trace::NodeStatus) to its wire mirror. The
/// engine never emits the client-only `Unknown` reconciliation status, so it never appears
/// here.
fn status_to_wire(status: EngineNodeStatus) -> NodeStatus {
    match status {
        EngineNodeStatus::Ok => NodeStatus::Ok,
        EngineNodeStatus::Failed => NodeStatus::Failed,
        EngineNodeStatus::Skipped => NodeStatus::Skipped,
        EngineNodeStatus::Killed => NodeStatus::Killed,
        EngineNodeStatus::Running => NodeStatus::Running,
    }
}

/// Map an engine [`OutSize`](afkd_engine::trace::OutSize) to its wire mirror — the newtype
/// `Lines`/`Bytes` re-spelled as the wire's struct variants (so the wire enum admits an
/// `Unknown` catch-all).
fn outsize_to_wire(out: EngineOutSize) -> OutSize {
    match out {
        EngineOutSize::Lines(n) => OutSize::Lines { n },
        EngineOutSize::Bytes(n) => OutSize::Bytes { n },
        EngineOutSize::Diff { added, removed } => OutSize::Diff { added, removed },
    }
}

/// Map an engine [`StampTime`](afkd_engine::logclock::StampTime) to its serializable wire
/// mirror.
fn stamp_to_wire(at: StampTime) -> TraceStamp {
    TraceStamp {
        year: at.year,
        month: at.month,
        day: at.day,
        hour: at.hour,
        minute: at.minute,
        second: at.second,
        millis: at.millis,
    }
}

/// The name an accept loop writes into its daemon-log lines: which of the two control-plane
/// endpoints is speaking. Consts rather than literals so the call sites below and the tests
/// share one spelling.
const ENDPOINT_UDS: &str = "uds";
/// The TCP endpoint's counterpart to [`ENDPOINT_UDS`].
const ENDPOINT_TCP: &str = "tcp";

/// How long an accept loop must go without a transient error before a successful accept
/// closes the deferral run and writes its `recovered` line. Without it a loop pinned at the
/// process fd ceiling *flaps* rather than failing steadily — each `STOP_POLL` slice frees
/// one fd, serves one connection and fails the next — so the edge trigger degenerates into a
/// `deferred`/`recovered` pair per slice: measured at **40 lines in one second** against a
/// daemon under `ulimit -n 64` taking a 120-connection burst. Twenty `STOP_POLL` slices is
/// long enough to bridge that flap and short enough that a real recovery is still prompt in
/// the transcript.
const ACCEPT_RECOVERY_QUIET: Duration = Duration::from_secs(1);

/// Whether an `accept` error ends the loop. Fatal is the closed set — the listener is
/// gone, or was never one; everything else is a stumble the loop must survive, because a
/// silent, permanent loss of the control plane is worse than a 50ms retry cadence.
/// `ENOBUFS` shares `ErrorKind::Uncategorized` with the fatal `EBADF`/`ENOTSOCK`/`EFAULT`,
/// so `kind()` cannot tell a stumble from a dead listener — which is why this reads the errno.
fn accept_is_fatal(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::EBADF | libc::EINVAL | libc::ENOTSOCK | libc::EOPNOTSUPP | libc::EFAULT)
    )
}

/// The accept loop: on a non-blocking listener, spawn a detached handler per accepted
/// connection, waking every `STOP_POLL` to honour the stop flag. Generic over the transport
/// (UDS or TCP) via [`AcceptStream`], with the connection's [`AuthPolicy`] cloned into each
/// handler, and named by `endpoint` (`uds`/`tcp`) in everything it records.
///
/// Only a listener that is gone ends the loop ([`accept_is_fatal`]), and that exit says so:
/// every other accept error — `EMFILE` at the process fd ceiling above all — backs off the
/// same `STOP_POLL` and keeps accepting, because the pending connection waits in the listen
/// backlog and the daemon becomes reachable again the moment the pressure passes. Transient
/// errors are edge-logged — one line when a run of them starts, one when it *clears*
/// ([`ACCEPT_RECOVERY_QUIET`], not merely the next success, because pressure at the fd
/// ceiling flaps) — so an fd storm cannot write twenty lines a second.
fn accept_loop<L: AcceptStream>(
    listener: L,
    auth: AuthPolicy,
    shared: &Shared,
    control: &ControlSender,
    reload: &ReloadTrigger,
    stop: &AtomicBool,
    endpoint: &'static str,
) {
    // The daemon log (ADR-0065), cloned out of the registry once as `handle_connection`
    // does. `None` off the daemon path, so every write below is best-effort.
    let daemon = lock(shared).daemon_log.clone();
    // How many accepts the current run of transient errors has deferred (0 between runs),
    // and when the last of them was. Together they are the whole edge trigger: the count
    // gates the `deferred` line and is named by the `recovered` one; the stamp is what
    // decides a run has *ended* rather than merely paused for one served connection.
    let mut deferred: u64 = 0;
    let mut last_deferral: Option<Instant> = None;
    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        match listener.accept_stream() {
            Ok(stream) => {
                // Close the run only once the pressure has actually let go: a single
                // success in the middle of an fd storm is the flap, not the recovery.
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
                let reload = Arc::clone(reload);
                let auth = auth.clone();
                if std::thread::Builder::new()
                    .name("afkd-host-conn".into())
                    // It answers `validate` by loading the config, which a debug build
                    // needs more than a default 2 MiB stack for at the nesting bound.
                    .stack_size(afkd_lang::parser::LOAD_STACK)
                    .spawn(move || handle_connection(stream, auth, shared, control, reload))
                    .is_err()
                {
                    // A dropped connection leaves a record rather than vanishing.
                    if let Some(daemon) = &daemon {
                        daemon.accept(endpoint, "dropped", Some("cannot spawn a handler thread"));
                    }
                }
            }
            // No connection this window: loop and re-check the stop flag. The idle path
            // neither counts nor logs — `WouldBlock` is not a stumble.
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(STOP_POLL),
            // The listener itself is gone: the one thing that ends the loop, and it says so.
            Err(e) if accept_is_fatal(&e) => {
                if let Some(daemon) = &daemon {
                    daemon.accept(endpoint, "stopped", Some(&e.to_string()));
                }
                return;
            }
            // Everything else — including an error carrying no errno at all — is transient:
            // back off one `STOP_POLL` and keep accepting.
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

/// Serve one client: handshake, authenticate per the transport's [`AuthPolicy`], register +
/// seed atomically, then mux its inbound commands into `control` until it disconnects.
fn handle_connection(
    stream: ControlStream,
    auth: AuthPolicy,
    shared: Shared,
    control: ControlSender,
    reload: ReloadTrigger,
) {
    // The writer thread takes a clone; the reader half keeps the original.
    let Ok(mut write_half) = stream.try_clone() else {
        return;
    };
    // Only a **TCP** client is served the run-tree backfill (below): a UDS client shares the
    // daemon's filesystem and reads the very same run dirs itself, cheaper and off the wire.
    // Read before `stream` moves into the reader.
    let remote = matches!(stream, ControlStream::Tcp(_));
    let mut reader = BufReader::new(stream);

    // The daemon log (ADR-0065), cloned out of the registry once: client attach/detach,
    // refusals, and control commands are recorded through it. `None` off the daemon path.
    let daemon = lock(&shared).daemon_log.clone();

    // Guard the handshake read against a silent peer that never sends a `Hello`
    // (slowloris): a bounded timeout on the reader fd so the connection thread is not
    // parked forever. Cleared the instant the handshake succeeds (below), so an idle
    // *attached* client is never affected. The writer thread's cloned fd is independent,
    // so fan-out is not timed out.
    let _ = reader
        .get_ref()
        .set_read_timeout(Some(HANDSHAKE_READ_TIMEOUT));

    // 1. Handshake. Read one line, expect a `Hello` at a matching version. A non-Hello,
    //    a malformed line, or a version skew is refused with a `Reject` and the stream
    //    is closed (no snapshot). The read is capped at `MAX_LINE` so an over-cap line is
    //    truncated (then fails to decode → refused), never buffered unboundedly.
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
    let (their_proto, password) = match proto::from_line::<Handshake>(line.trim_end()) {
        Ok(Handshake::Hello { proto, password }) => (proto, password),
        _ => {
            refuse(
                &mut write_half,
                daemon.as_deref(),
                "expected a hello handshake",
            );
            return;
        }
    };
    if let Err(err) = proto::check_proto(their_proto) {
        refuse(&mut write_half, daemon.as_deref(), &err.to_string());
        return;
    }

    // 2. Authenticate (§6). UDS trusts the local boundary and ignores any carried password
    //    (welcomes `auth: none`); an opted-out TCP endpoint likewise ignores it, and says so
    //    with `auth: open`. Otherwise TCP requires the shared secret, constant-time matched.
    //    A *wrong* password is refused with one generic message — no missing-vs-wrong
    //    oracle — but a wholly **absent** one earns a `Challenge` instead, so a client that
    //    dialled first can prompt and redial rather than being told its (unsent) secret was
    //    wrong. The challenge leaks nothing: the client already knew it sent nothing. Each
    //    arm pairs the welcome's `Auth` with its label for the attach record.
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
                // Not a refusal: nothing was wrong with the client, it simply has a
                // password to send and has not been asked yet (§6 amendment).
                let _ = crate::top::write_frame(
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
    // …and, from the same value, whether this connection may ask for a readiness pass
    // (ADR-0079 §2f). Every other served query is a file or a memory read; that one **forks**,
    // so an endpoint the operator explicitly declared public (`password none` ⇒ `Auth::Open`)
    // must not be able to make the daemon spawn processes. A UDS connection is the local trust
    // boundary and a password-gated TCP one has proved its credential, so both may.
    let doctor_gated = matches!(auth_used, Auth::Open);

    // 3. Register + seed. Spawn the writer thread, enqueue the `Welcome` (naming the auth
    //    the connection used), then under the one lock enqueue the seed `Snapshot` and
    //    register this client — atomically, so Welcome→Snapshot→events ordering holds and no
    //    event slips between the snapshot and registration.
    //
    //    Two queues, one writer. The **seed** queue carries the handshake-time lines (Welcome,
    //    Snapshot, and a TCP client's served backfill burst) and is drained to completion before
    //    the writer touches the **live** queue the registry fans out on — which is what makes
    //    "backfilled content precedes live content" true by construction even though the disk
    //    read below happens *after* registration (register-first/read-second is deliberate: the
    //    inverse order leaves a window in which an event is on neither path, and a missed
    //    ancestor permanently orphans its live children). The seed queue is also sent on
    //    **blockingly**, so no backfill frame joins the live stream's lossy prune class.
    let (seed_tx, seed_rx) = sync_channel::<Arc<str>>(CLIENT_QUEUE);
    let (tx, rx) = sync_channel::<Arc<str>>(CLIENT_QUEUE);
    std::thread::Builder::new()
        .name("afkd-host-write".into())
        .spawn(move || writer_loop(write_half, seed_rx, rx))
        .ok();

    let welcome = framed(&Handshake::Welcome {
        proto: PROTO_VERSION,
        // Test-only seam (NOT a user feature): e2e spawns daemon + client from the same
        // binary, so their baked versions always match and the skew display can't be
        // exercised. AFKD_DAEMON_VERSION forces the daemon's reported version so a test can
        // observe daemon≠client. Falls back to the compile-time version when unset.
        daemon: std::env::var("AFKD_DAEMON_VERSION")
            .unwrap_or_else(|_| env!("CARGO_PKG_VERSION").to_string()),
        auth: auth_used,
    });
    if seed_tx.try_send(welcome).is_err() {
        return; // the writer already went away — abandon this connection
    }

    // A sender back to this client, set when it registers below — used by the mux for the
    // two frames addressed to *this* connection alone: the drain refusal that replies
    // `Meta::Error` on the very connection whose command it drops, and the `Meta::Status`
    // answer to a status query (ADR-0079 §2b). Cloned from the **live** sender: `seed_tx` is
    // dropped the moment the seed is written, long before either can be sent.
    let reply_tx: SyncSender<Arc<str>>;
    // Every seeded service's name **and** its busy state, cloned out of the snapshot walk under
    // the one lock so the served backfill below never retakes it (nor re-walks `inner.services`),
    // and the runs base it reads them from. The busy bit rides along so the served **log** tail
    // can flag which services' seams a remote client must arm (a busy service's run can still
    // re-stream), the wire twin of the local log path's `busy = busy_ms != 0` gate.
    let backfill_targets: Vec<(String, bool)>;
    let runs_base: Option<PathBuf>;
    let id = {
        let mut inner = lock(&shared);
        let now = Instant::now();
        let services: Vec<ServiceState> = inner
            .services
            .iter()
            .map(|s| {
                let busy_ms = inner.run_started_at.get(&s.name).map_or(0, |start| {
                    now.saturating_duration_since(*start).as_millis() as u64
                });
                // Recompute the remaining to the next run fresh from the stored deadline
                // (ADR-0070 §2), so the countdown is current at attach time, not frozen at
                // its last report. A deadline already in the past reads `0` (due any moment);
                // an unarmed / no-schedule service has no entry → `None`.
                let next_ms = inner
                    .next_run_at
                    .get(&s.name)
                    .map(|dl| dl.saturating_duration_since(now).as_millis() as u64);
                // Cross each service's idle-since fresh from the daemon's last-emit stamp
                // (same `now`, one clock — no cross-machine subtraction), so a late attach
                // seeds the card's last-activity for busy and idle services alike. A service
                // that has never emitted has no entry → `None` → stays blank.
                let last_activity_ms = inner
                    .last_activity_at
                    .get(&s.name)
                    .map(|at| now.saturating_duration_since(*at).as_millis() as u64);
                // Cross each service's state age fresh from its transition stamp (same `now`,
                // one clock), so a late attach anchors the `Stopping`/`Starting` badge elapsed
                // — and the info view's dwell row — at the real transition rather than at the
                // attach instant. No entry (a name the boot seed and every emit missed) →
                // `None` → the client falls back to the attach instant.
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
                // Read each lane's capacity off the **live** registry here, on the way out, so a
                // client attaching after a runtime `+`/`-` seeds the runtime number rather
                // than the declared one (nothing ever writes it into `inner.services`).
                stamp_capacity(inner.lanes.as_ref(), &mut state);
                state
            })
            .collect();
        // Seed the drain state too: a client attaching after the drain edge must read
        // `Quitting`, since the `Meta::Quitting` broadcast is transient and never replayed.
        // Crossed as an age off the *same* `now` as `busy_ms`/`uptime_ms` below, so the
        // client can back-date the drain's start onto its own clock and show its true age.
        let quitting_ms = inner
            .quitting_since
            .map(|at| now.saturating_duration_since(at).as_millis() as u64);
        // Cross the daemon's uptime as a duration on its own clock (same `now` and same
        // daemon `Instant` as `busy_ms` above — one clock, no cross-machine subtraction) so
        // the client can anchor the header `up` to the daemon it watches.
        let uptime_ms = now.saturating_duration_since(inner.started_at).as_millis() as u64;
        // Replay the fold state a client last pushed (ADR-0066 amendment), under this same
        // lock, so a reconnecting dashboard restores its expanded groups and open peeks
        // instead of booting fully collapsed. `None` on a daemon nobody has pushed to yet.
        let view = inner.view_state.clone();
        // The names the served backfill reads run dirs for, taken from the very list the
        // snapshot just seeded — cloned before `services` moves into the frame.
        backfill_targets = services
            .iter()
            .map(|s| (s.name.clone(), s.busy_ms != 0))
            .collect();
        let snapshot = framed(&Frame::Meta(Meta::Snapshot {
            services,
            quitting_ms,
            uptime_ms,
            view,
        }));
        if seed_tx.try_send(snapshot).is_err() {
            return; // the writer already went away — do not register
        }
        // Seed the latest host-load reading (ADR-0080) so the strip is populated at attach
        // rather than blank for a cadence. Strictly **after** the snapshot, which is what the
        // client's `classify_snapshot` requires — it treats any frame other than
        // `Meta::Snapshot` immediately after `Welcome` as a protocol breach. A failed
        // `try_send` here is deliberately non-fatal, unlike the snapshot's: abandoning a
        // connection over a telemetry frame would be absurd when the next second's broadcast
        // covers it.
        if let Some(load) = &inner.host_load {
            let _ = seed_tx.try_send(Arc::clone(load));
        }
        // The disk the backfill burst below reads, cloned out under this same lock.
        runs_base = inner.runs_base.clone();
        let id = inner.next_id;
        inner.next_id += 1;
        // Keep a sender to this client for the mux's own replies (below) — `tx` itself
        // moves into the registry here, but a refusal or an answer must reach this same
        // client and no other.
        reply_tx = tx.clone();
        inner.clients.push(Client { id, tx });
        id
    };
    // Record the attach outside the registry lock (ADR-0065), naming the auth used.
    if let Some(daemon) = &daemon {
        daemon.client(Some(id), "attached", Some(auth_label));
    }

    // 3b. Serve a **TCP** client its run-tree backfill (ADR-0068 decision 5's remote
    //     amendment): the read a local client performs on the shared disk, performed here
    //     instead and bursted on the seed queue. Outside the registry lock — the disk I/O must
    //     never back-pressure the log/trace fan-out — and *after* registration, so an event
    //     racing the read is queued live rather than lost. The overlap that produces is
    //     duplicates only, which `TraceTree::open` folds once (an identical same-id `Opened` is
    //     a no-op), exactly as the local path's `[register, read]` window does. The send is
    //     **blocking** — a dropped ancestor would permanently orphan every live child under it,
    //     so the seed is lossless where the live stream is lossy (decision 4) — which means a
    //     client that attaches and never reads parks *its own* connection thread here, holding
    //     no lock and blocking no other client, until its socket faults (TCP keepalive is armed)
    //     and the writer drops the queue. A failed send means exactly that: stop seeding and
    //     fall through to the mux loop, which EOFs and runs the usual prune.
    if remote {
        if let Some(base) = &runs_base {
            for line in served_backfill_lines(base, &backfill_targets) {
                if seed_tx.send(line).is_err() {
                    break;
                }
            }
        }
    }
    // Seeding is done: dropping the seed sender is what lets the writer move on to the live
    // queue, so every backfilled node is on the wire before the first live frame.
    drop(seed_tx);

    // Handshake done: clear the read timeout so an idle attached client (legitimately
    // silent for long stretches) is never dropped mid-session. The `MAX_LINE` cap stays
    // on every mux-loop read below.
    let _ = reader.get_ref().set_read_timeout(None);

    // 4. Read/mux loop: decode each inbound line. `reload` routes into the daemon's
    //    config-reload path (§2 — not a `ServiceControl`); every other `Command` maps
    //    to a `ServiceControl` and is funneled into the shared receiver; everything else
    //    (event/meta/unknown/unknown-command) is ignored (the §3 skew rule). Each read is
    //    capped at `MAX_LINE`: an over-cap line is drained in bounded chunks (each failing
    //    to decode, ignored) rather than buffered unboundedly — no wedge, no OOM. Every
    //    operator verb additionally carries an ack (see `spawn_ack_watch`), whose waits hang
    //    off this connection's own stop token so they die with the connection.
    let conn_stop = StopToken::new();
    loop {
        let mut line = String::new();
        match reader.by_ref().take(MAX_LINE as u64).read_line(&mut line) {
            Ok(0) => break, // EOF: the client disconnected
            Ok(_) => match proto::from_line::<Frame>(line.trim_end()) {
                Ok(Frame::Command(command)) => {
                    // Record the control command acted on, naming this client (ADR-0065);
                    // an unrecognised command tag is not logged (nothing was acted on).
                    if let Some(daemon) = &daemon {
                        if let Some(label) = command_label(&command) {
                            daemon.control(id, &label);
                        }
                    }
                    match command {
                        // An unrecognised command was never acted on — ignore it (§3 skew),
                        // draining or not.
                        Command::Unknown => {}
                        // The status query (ADR-0079 §2b), answered on this client's own
                        // queue and nobody else's. Placed **before** the drain guard on
                        // purpose: that guard exists so a *mutating* command is not forwarded
                        // into a loop that would silently drop it, and a read-only query has
                        // nothing to drop — "what is it doing?" is exactly the question asked
                        // of a daemon that is winding down, and the report's own `state`
                        // column shows the drain.
                        Command::Status => {
                            let _ = reply_tx.try_send(status_answer(&shared));
                        }
                        // The run listing (ADR-0079 §2d), on the same terms as the status
                        // query above and beside it for the same reason: it is read-only, so
                        // it has nothing for the drain guard to drop, and "which runs are
                        // there?" is a fair question of a daemon that is winding down.
                        Command::Runs { service } => {
                            let _ = reply_tx.try_send(runs_answer(&shared, service));
                        }
                        // The readiness pass (ADR-0079 §2f), beside its two read-only siblings
                        // and ahead of the drain guard for the same reason: it mutates no
                        // daemon state, so there is nothing for the guard to drop, and "can
                        // this host still run it?" is a fair question of a daemon that is
                        // winding down. Unlike them it *executes*, which is what
                        // `doctor_gated` and the single-flight guard inside `doctor_answer`
                        // bound — never anything the client sent, since the query carries no
                        // field at all.
                        Command::Doctor => {
                            let _ = reply_tx.try_send(doctor_answer(&shared, doctor_gated));
                        }
                        // The config dry run (ADR-0079 §2g), beside the three above and ahead
                        // of the drain guard for the same reason: it applies nothing, so there
                        // is nothing for the guard to drop, and "would this config still load?"
                        // is a fair question of a daemon that is winding down. Unlike `doctor`
                        // it does not execute — one bounded read of a small file — so it needs
                        // neither the endpoint gate nor a single-flight guard, and it carries
                        // no field for a client to widen the work with.
                        Command::Validate => {
                            let _ = reply_tx.try_send(validate_answer(&shared));
                        }
                        // While draining, refuse `reload` rather than kick off a reconcile
                        // against a quitting supervisor — the restart reads the config
                        // anyway (ADR-0026's 2026-10-07 amendment). Reply `Meta::Error` so
                        // the client flashes a reason instead of failing silently. Operator
                        // verbs and lane capacity changes are **not** refused here: a quit serves each
                        // per service, by its stage, and the supervisor answers a refused
                        // verb itself (`Meta::ControlRefused`, below).
                        Command::Reload if lock(&shared).quitting_since.is_some() => {
                            let _ = reply_tx.try_send(error_answer(DRAINING_REFUSAL));
                        }
                        Command::Reload => reload(),
                        // A lane's capacity (the dashboard's `+`/`-`): not a
                        // `ServiceControl` — it names a lane, carries no recipe, and is
                        // applied straight to the live registry — so, like `reload`, it is
                        // handled here rather than forwarded to the supervisor. It is served
                        // during a quit too: a lane whose services' stage has not been
                        // reached still runs work (ADR-0026's 2026-10-07 amendment). The
                        // effective capacity is broadcast to every client (a second dashboard's
                        // next keypress must start from the truth); an unknown lane is
                        // refused to the asker alone and moves nothing.
                        Command::QueueCapacity { queue, capacity } => {
                            // Cloned out from under the registry lock, so the slot's own lock
                            // (and the `notify_all` a widen wakes the line with) is never
                            // taken while the client registry is held.
                            let lanes = lock(&shared).lanes.clone();
                            let effective =
                                lanes.and_then(|l| set_lane_capacity(&l, &queue, capacity));
                            match effective {
                                Some(effective) => broadcast_lane(&shared, &queue, effective),
                                None => {
                                    let _ = reply_tx.try_send(error_answer(format!(
                                        "Queue {queue} does not exist"
                                    )));
                                }
                            }
                        }
                        // An operator verb: await the outcome so a `NoOp` — which emits no
                        // event at all, and would otherwise leave a dashboard's optimistic
                        // badge ticking forever and a scripted client waiting out its accept
                        // deadline — is reported back to *this* client.
                        other => {
                            if let Some((service, control_command)) = to_service_control(other) {
                                spawn_ack_watch(
                                    control_command,
                                    service,
                                    &control,
                                    &conn_stop,
                                    reply_tx.clone(),
                                );
                            }
                        }
                    }
                }
                // The client's dashboard fold state (ADR-0066 amendment): store it
                // verbatim, last-writer-wins, for the next attach snapshot to replay. It is
                // client view state, not an operator verb — so it is stored while draining
                // too (there is nothing to refuse) and never recorded to the daemon log,
                // which stays a log of controls.
                Ok(Frame::View(view)) => lock(&shared).view_state = Some(view),
                // Everything else — an outbound frame kind, a meta, an unrecognised type —
                // is ignored (the §3 skew rule), as is a malformed line.
                Ok(_) | Err(_) => {}
            },
            Err(_) => break,
        }
    }

    // The client is gone: remove it by id. Dropping its `tx` disconnects the writer
    // thread's `rx`, which exits its loop. Flip the connection's stop first, so any ack
    // thread still parked on a slow command wakes and exits instead of outliving the
    // client it would have written to.
    conn_stop.stop();
    lock(&shared).clients.retain(|c| c.id != id);
    if let Some(daemon) = &daemon {
        daemon.client(Some(id), "detached", None);
    }
}

/// Drain a client's pre-framed line queues to its socket, exiting when a queue disconnects
/// (the client was pruned / disconnected) or a write faults. Runs on its own detached thread,
/// off the supervisor's hot path.
///
/// Two queues, drained **in order**: `seed_rx` first, to completion, then `live_rx`. The seed
/// queue carries the attach-time lines (Welcome, Snapshot, and a TCP client's served run-tree
/// backfill) and is closed by [`handle_connection`] the moment seeding ends; the live queue is
/// the one the registry fans events out on. Draining them in sequence rather than selecting
/// between them is what orders "backfilled content precedes live content" on the wire, even
/// though the daemon registers the client *before* it reads the disk.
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

/// The on-attach run backfill for `services` (each a `(name, busy)` pair), as pre-framed wire
/// lines (ADR-0068 decision 5's remote amendment) — what a **local** client reads off the shared
/// disk itself, read here on the daemon's own `runs_base` instead and handed to a TCP client that
/// has no filesystem path. Two bursts per service, in the order the local
/// [`backfill::backfill_latest_runs`] folds them: the **tree** ([`Frame::Backfill`], one per
/// event) then the **log** tail ([`Frame::BackfillLog`], one per line).
///
/// Reuses the client's reader wholesale: [`crate::backfill::tree_backfill_window`] applies the same
/// bound — the newest daemon generation, up to `TRACE_TREE_CAPACITY` nodes in whole runs — over the
/// same oldest→newest trace-bearing run dirs, with the same `read_trace_events` parse, so local and
/// remote fold the *same* events, in the same order, and cannot silently diverge. The **log**
/// anchors on `window.dirs.last()`, the exact newest real-run dir the served tree ends on (no
/// second picker, no Bug-A drift), tailed with the same [`logfile::tail_run_log`] and passed
/// through the same
/// [`sanitize_log_line`] as the local path, so one source line yields byte-identical ring text on
/// both transports. The wire hop is the only new thing, through the same engine→proto maps the
/// live stream uses ([`trace_event_to_wire`], [`stamp_to_wire`]). Pure and best-effort: an
/// unreadable runs base / trace / `run.log` yields fewer lines, never a fault.
pub(crate) fn served_backfill_lines(
    runs_base: &Path,
    services: &[(String, bool)],
) -> Vec<Arc<str>> {
    let mut lines = Vec::new();
    for (service, busy) in services {
        // The wire name and the run dir are one identity, folded through
        // `afkd_lang::name_segment`, so the read lands on the exact dir `scratch_root` writes.
        let service_runs = runs_base.join(afkd_lang::name_segment(service));
        let window = crate::backfill::tree_backfill_window(&service_runs);
        for event in window.events {
            lines.push(framed(&Frame::Backfill(Trace {
                service: service.clone(),
                event: trace_event_to_wire(event),
            })));
        }
        // The log tail, after the tree burst and before the live stream — the wire twin of the
        // local path's post-tree log fold. The newest **real** run only (`window.dirs.last()`, the
        // exact dir the served tree ended on), sanitized on this side so the ring text is
        // byte-identical to the local read; `busy` and a `last`-on-final-line marker ride each
        // frame so the client can arm its seam from the served texts. An empty / missing /
        // unreadable `run.log` tails nothing → no `BackfillLog` frames (the tree burst above
        // already ran regardless).
        if let Some(run_dir) = window.dirs.last() {
            let tail = logfile::tail_run_log(&run_dir.join(RUN_LOG_FILE), LOG_RING_CAPACITY);
            let last_i = tail.len().saturating_sub(1);
            for (i, (stamp, line)) in tail.into_iter().enumerate() {
                lines.push(framed(&Frame::BackfillLog(BackfillLog {
                    service: service.clone(),
                    stamp: stamp_to_wire(stamp),
                    line: sanitize_log_line(&line),
                    busy: *busy,
                    last: i == last_i,
                })));
            }
        }
    }
    lines
}

/// Refuse a connection (version skew, a malformed handshake, or a failed auth check):
/// record the refusal in the daemon log (ADR-0065), then write a `Reject` line,
/// best-effort, and let the caller drop the stream to close it.
fn refuse(stream: &mut ControlStream, daemon: Option<&DaemonLog>, message: &str) {
    if let Some(daemon) = daemon {
        daemon.client(None, "refused", Some(message));
    }
    let _ = crate::top::write_frame(
        stream,
        &Handshake::Reject {
            proto: PROTO_VERSION,
            message: message.to_string(),
        },
    );
}

/// A pre-framed [`Meta::Error`] carrying `message`: every refusal a served query or the mux
/// answers its asker with.
fn error_answer(message: impl Into<String>) -> Arc<str> {
    framed(&Frame::Meta(Meta::Error {
        message: message.into(),
    }))
}

/// Frame `meta`, a served query's answer carrying a `document` of that many bytes,
/// refusing — never truncating — a line over the codec's [`MAX_LINE`] frame cap. Measured on
/// the **framed** line, escaping and all — that is what the client's capped `read_line` has to
/// swallow — while the message names the document's own size (`what` names the document),
/// which is the number an operator can act on.
fn document_answer(meta: Meta, document: usize, what: &str) -> Arc<str> {
    let line = framed(&Frame::Meta(meta));
    if line.len() > MAX_LINE {
        return error_answer(format!(
            "the {what} is {document} bytes, over the wire's {MAX_LINE}-byte frame limit"
        ));
    }
    line
}

/// The pre-framed answer to one [`Command::Status`] query (ADR-0079 §2b): the daemon's own
/// status document, served compact, stamped with the daemon's wall clock so every relative
/// age in the report is computed in *this* machine's clock domain.
///
/// Two refusals, both `Meta::Error` so the asking client prints a reason rather than timing
/// out on silence: a daemon holding no status handle (its home path did not resolve —
/// `headless.rs`'s best-effort mint — or a non-daemon host), and a document too large for the
/// codec's [`MAX_LINE`] frame cap. The second bites only past ~150 services, and naming the
/// size is strictly better than writing a line the client cannot decode.
///
/// The handle is cloned out under the registry lock and serialized **outside** it, the
/// discipline this module's docs state for every I/O the registry hands out.
fn status_answer(shared: &Shared) -> Arc<str> {
    let Some(handle) = lock(shared).status.clone() else {
        return error_answer("this daemon has no status snapshot");
    };
    let json = handle.compact_json();
    let document = json.len();
    // An operator over the cap can act on fewer services, or a `top` on this daemon instead.
    let status = Meta::Status {
        json,
        now_ms: crate::status::now_ms(),
    };
    document_answer(status, document, "status document")
}

/// The pre-framed answer to one [`Command::Runs`] query (ADR-0079 §2d): the newest
/// [`RUNS_LIMIT`](crate::RUNS_LIMIT) run-bearing runs per service off **this daemon's own**
/// `<state dir>/runs`, served compact and stamped with the daemon's wall clock so every `WHEN`
/// in the listing is computed in this machine's clock domain.
///
/// The twin of [`status_answer`], down to the refusals: a corpus that cannot be listed answers
/// `Meta::Error` carrying [`RunsError`](crate::RunsError)'s own sentence — a daemon with no
/// home anchor, no `runs/` base, an unknown service, a service that has only ever armed, or a
/// corpus with no run anywhere — and so does a listing too large for the codec's [`MAX_LINE`]
/// frame cap, naming the document's own size rather than writing a line the client cannot
/// decode. The cap bites only past roughly thirty services at the bound.
///
/// `runs_base` is cloned out under the registry lock and the disk walk happens **outside** it,
/// the discipline this module's docs state for every I/O the registry hands out.
fn runs_answer(shared: &Shared, service: Option<String>) -> Arc<str> {
    let runs_base = lock(shared).runs_base.clone();
    let rows =
        match crate::runs::collect(runs_base.as_deref(), service.as_deref(), crate::RUNS_LIMIT) {
            Ok(rows) => rows,
            Err(err) => return error_answer(err.to_string()),
        };
    let json = crate::runs::to_document(&rows);
    let document = json.len();
    // An operator over the cap can name one service instead of listing them all.
    let runs = Meta::Runs {
        json,
        now_ms: crate::status::now_ms(),
    };
    document_answer(runs, document, "run listing")
}

/// How long the daemon gives its **own** readiness pass before it stops waiting and answers a
/// deadline (ADR-0079 §2f). A realistic pass is a handful of `--version`-class spawns and a
/// confine dry-run — tens of milliseconds — and each probe is already bounded one at a time by
/// `readiness::PROBE_TIMEOUT`; this ceiling only catches a pass whose probes are *all* wedged,
/// which on a config declaring several requirements would otherwise outlive any client's
/// patience. It is deliberately **under** the client's own `ANSWER_WAIT`, so a slow daemon is
/// read as a daemon that answered "I could not finish", never as a silent one.
const DOCTOR_DEADLINE: Duration = Duration::from_secs(20);

/// The pre-framed answer to one [`Command::Doctor`] query (ADR-0079 §2f): the readiness pass
/// this daemon runs **on its own host, against its own config**, served compact.
///
/// The one served query that executes, and therefore the one with a refusal ladder rather than
/// a read:
///
/// 1. **`gated`** — the connection authenticated as [`Auth::Open`], a TCP endpoint whose `bind`
///    opted out with `password none` (ADR-0060 §6 amendment). Refused before any work is done:
///    an endpoint the operator declared public must not be able to make the daemon fork.
/// 2. **No config path** — a non-daemon host (unit tests, `validate`/`doctor`), which has no
///    config to answer for.
/// 3. **A pass already in flight** — the single-flight guard. At most one pass runs at a time,
///    so a client asking repeatedly cannot multiply the daemon's spawns; the refusal is
///    immediate rather than queued, since a queued answer would be about a host state minutes
///    old by the time it arrived.
/// 4. **[`DOCTOR_DEADLINE`] expired** — handled by [`pass_answer`], along with the config fault
///    and the frame cap.
///
/// The config path and the guard are cloned out **under** the registry lock and every probe
/// runs outside it, the discipline this module's docs state for every I/O the registry hands
/// out. The pass runs on its own thread rather than inline so the guard can be cleared by an
/// RAII drop that a panicking or over-running pass cannot skip — a wedged pass keeps refusing
/// concurrent queries until it finishes, which is correct, and cannot wedge the daemon into
/// refusing *forever*. Blocking this connection's reader thread for up to the deadline is safe:
/// every connection has its own reader **and** writer thread, so broadcasts to this client and
/// every other keep flowing, and the asking client is doing nothing but waiting for this
/// answer.
fn doctor_answer(shared: &Shared, gated: bool) -> Arc<str> {
    if gated {
        return error_answer(
            "this endpoint is unauthenticated (`password nil`), so it does not run \
             readiness passes - gate it with a `bind { password }`",
        );
    }
    let (config_path, running) = {
        let inner = lock(shared);
        (inner.config_path.clone(), Arc::clone(&inner.doctor_running))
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
        // A pass loads the config, which a debug build needs more than a default 2 MiB
        // stack for at the nesting bound.
        .stack_size(afkd_lang::parser::LOAD_STACK)
        .spawn(move || {
            let _clear = ClearOnDrop(clear);
            // The receiver may already have given up on the deadline; the send is best-effort
            // either way, and the slot keeps this thread from parking on it.
            // Discover the installed-plugin tier here, on the daemon's own answering
            // thread (ADR-0082), so a remote `doctor` and a local one see the same
            // registry and cannot drift. First-fault, exactly as the local arm: a broken
            // manifest is the answer, not a silently narrower probe set.
            let answer = crate::ProviderRegistry::installed_strict()
                .and_then(|providers| crate::doctor(&path, &providers));
            let _ = tx.send(answer);
        });
    if spawned.is_err() {
        // No thread means no RAII clear will ever run, so release the guard here — the one
        // path on which a failed pass must not leave the daemon refusing every later query.
        running.store(false, Ordering::SeqCst);
        return error_answer("this daemon could not start a readiness pass");
    }
    pass_answer(rx.recv_timeout(DOCTOR_DEADLINE))
}

/// Clears the single-flight guard when the readiness pass's thread unwinds or returns — an
/// RAII drop rather than a store at the end of the closure, so a probe that panics past
/// `catch_unwind` still releases it.
struct ClearOnDrop(Arc<AtomicBool>);

impl Drop for ClearOnDrop {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Turn what the readiness pass's thread reported into the pre-framed answer — the pure half
/// of [`doctor_answer`], held apart so all three arms are drivable without a socket or a
/// daemon.
///
/// - A finished pass frames its report ([`report_answer`]).
/// - A **config fault** carries the config's own sentence: [`crate::doctor`] re-reads and
///   re-builds the file, so a config that has gone missing or stopped building since boot
///   surfaces here rather than as a report about a config nobody can load.
/// - A **deadline** names itself. The orphaned pass keeps the single-flight guard until it
///   finishes, so concurrent queries keep being refused — which is the honest state.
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

/// Frame one finished [`ReadinessReport`](crate::ReadinessReport) as the [`Meta::Doctor`] line
/// the asking client reads, refusing — never truncating — a report the codec cannot carry.
///
/// The cap bites only past a config declaring hundreds of requirements (a row is a label, a
/// verdict and a sentence), and naming the size is strictly better than writing a line the
/// client cannot decode. `pub(crate)` so the surface-parity assertion can drive the daemon's
/// **real** framing rather than a hand-built line.
pub(crate) fn report_answer(report: &crate::ReadinessReport) -> Arc<str> {
    let json = crate::doctorclient::to_document(report);
    let document = json.len();
    document_answer(Meta::Doctor { json }, document, "readiness report")
}

/// The pre-framed answer to one [`Command::Validate`] query (ADR-0079 §2g): the findings card
/// for the config **this daemon loaded**, re-read from its own disk right now, served compact.
///
/// Unlike its `doctor` sibling it does not execute either, so it needs no endpoint gate, no
/// single-flight guard and no deadline: a repeated query costs one bounded read of a small file
/// per ask.
///
/// One refusal beyond the frame cap, `Meta::Error` so the operator reads a reason rather than a
/// timeout: a host with no injected config path — a non-daemon host (unit tests, `validate`/
/// `doctor`'s own in-process host), which has no config to answer for.
///
/// The path is cloned out **under** the registry lock and the config walk happens outside it,
/// the discipline this module's docs state for every I/O the registry hands out.
fn validate_answer(shared: &Shared) -> Arc<str> {
    let Some(path) = lock(shared).config_path.clone() else {
        return error_answer("this daemon has no config to check");
    };
    // The daemon answers through the **same** surface the CLI's local arm calls
    // (ADR-0082): discovery, validation and the manifest-fault splice all live in
    // `validate_report_installed`, so a remote card and a local one cannot carry different
    // rows — the same structural-parity argument `validate_card` itself makes.
    let (report, _providers) = crate::validate_report_installed(&path);
    card_answer(&crate::card::validate_card(
        &path.display().to_string(),
        &report,
    ))
}

/// Frame one composed [`ValidateCard`](crate::ValidateCard) as the [`Meta::Validate`] line the
/// asking client reads, refusing — never truncating — a card the codec cannot carry.
///
/// The cap bites only on a config whose faults alone run past 64 KiB, which has more urgent
/// problems than this query; naming the size is strictly better than writing a line the client
/// cannot decode. `pub(crate)` so the surface-parity assertion can drive the daemon's **real**
/// framing rather than a hand-built line.
pub(crate) fn card_answer(card: &crate::ValidateCard) -> Arc<str> {
    let json = crate::card::to_document(card);
    let document = json.len();
    document_answer(Meta::Validate { json }, document, "findings card")
}

/// A stable, human-readable label for a control [`Command`], for the daemon log (ADR-0065).
/// `Unknown` returns `None` — an unrecognised tag is ignored by the mux, so nothing was
/// acted on to record — and so do `status`, `runs`, `doctor` and `validate`: they are read-only
/// queries, not controls, and the attach that carried them is already on the transcript.
/// `reload` is labelled here too (it is logged as a control command even though it routes to
/// the reload path, not a `ServiceControl`).
fn command_label(command: &Command) -> Option<String> {
    Some(match command {
        Command::Start { service } => format!("start {service}"),
        Command::Stop { service } => format!("stop {service}"),
        Command::Restart { service } => format!("restart {service}"),
        Command::Run { service } => format!("run {service}"),
        Command::Abandon { service } => format!("abandon {service}"),
        Command::Reload => "reload".to_string(),
        // A real operator verb, so it is on the transcript: a lane that is surprisingly wide
        // the next morning is explained by the line that widened it, and by nothing else —
        // the change lives only in memory and is written nowhere.
        Command::QueueCapacity { queue, capacity } => queue_capacity_label(queue, *capacity),
        Command::Status
        | Command::Runs { .. }
        | Command::Doctor
        | Command::Validate
        | Command::Unknown => return None,
    })
}

/// The transcript wording for "this lane now admits this many at once" — shared by the two
/// writers that can move a capacity: an operator's `+`/`-` through
/// [`command_label`], and an `afkd_queue` step through the reporter (ADR-0052 §11). One
/// spelling, so the same change reads the same in the daemon log whoever made it, and the
/// subject in front of it is the only difference.
pub(crate) fn queue_capacity_label(queue: &str, capacity: u32) -> String {
    format!("queue {queue} capacity {capacity}")
}

/// Map an inbound wire [`Command`] to the engine's [`ServiceControl`] (§2 operator
/// subset), paired with the service it names. An unknown command is `None` (ignored, the
/// skew rule); `Start` carries no `recipe` (recipe-bearing arms stay daemon-internal, §2).
///
/// Every verb this maps is an **operator** command — one the wire carries for a human to
/// send (`start`/`stop`/`restart`/`run`/`abandon`) — and each gets its outcome awaited, so a
/// [`LifecycleOutcome::NoOp`] is reported back to the client that issued it.
///
/// The awaited set used to be the three *edge-minting* verbs alone (ADR-0026's optimistic
/// badges), on the reasoning that a `Run`/`Abandon` no-op has no badge to revert and awaiting
/// it could only revert an unrelated pending edge for the same service. That reasoning served
/// the dashboard, which is no longer the only client: a **scripted** one
/// ([`run_control`](crate::run_control), ADR-0079's control verbs) has no optimistic badge at
/// all and reads its whole verdict off this connection, so a declined `run` or `abandon` that
/// sent no frame would sit out the client's accept wait and be reported a timeout — a command
/// the daemon consciously refused, reported as a daemon that did not answer.
///
/// The cross-verb revert this opens is accepted, not new: the three edge-minting verbs
/// already race it (an `x` whose late `ControlNoOp` lands after an `s` has overwritten the
/// pending edge reverts the *start*'s badge), a verb on the frame would not disambiguate two
/// invocations of the same verb anyway, and the flicker is transient — the other command's
/// own settle edge restores the badge. `ServiceControl::Crashed` is never produced here: it
/// is engine-internal and has no client to answer.
fn to_service_control(command: Command) -> Option<(String, ServiceControl)> {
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
        // Reload, the lane-capacity verb and the four read-only queries are all intercepted
        // by the mux before this maps (none is a `ServiceControl`: §2, ADR-0079
        // §2b/§2d/§2f/§2g, and the lane verb names no service and carries no recipe); the arms
        // keep the match total.
        Command::Reload
        | Command::Status
        | Command::Runs { .. }
        | Command::Doctor
        | Command::Validate
        | Command::QueueCapacity { .. }
        | Command::Unknown => return None,
    })
}

/// The sentence a quitting daemon answers a refused command with, on every wire surface:
/// a `reload`'s `Meta::Error` and a verb's `Meta::ControlRefused` (ADR-0026's 2026-10-07
/// amendment). The CLI prints it as `afkd <verb>: The daemon is shutting down`.
const DRAINING_REFUSAL: &str = "The daemon is shutting down";

/// Send one awaited command with a completion handle and watch its outcome on a detached
/// thread, writing `Meta::ControlNoOp` back to the **issuing** client if the supervisor
/// resolved it a no-op, or `Meta::ControlRefused` if a quitting supervisor refused it
/// (ADR-0026's 2026-10-07 amendment). Only that client applied the optimistic badge, so
/// only it has something to revert — this is deliberately not a broadcast.
///
/// The wait must not run on the mux thread: a `Stop`'s ack parks until the service thread
/// joins, which would stall every later key from this client. A thread per awaited command
/// matches the host's other detached-thread seams and is bounded by operator keypress rate,
/// by [`CONTROL_ACK_WAIT`], and by `conn_stop`.
///
/// The scope is always [`ControlScope::One`], which is what keeps `afkd top` out of
/// ADR-0047 decision #8: each copy is already its own row with its own keys, and a key
/// silently reaching rows the cursor is not on would be worse than the miss the family
/// rule fixes. A client that wants the family fans out itself
/// ([`run_control`](crate::run_control)) and sends one command per copy.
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
            // Only `NoOp` and `Refused` are actionable: every other outcome (a real
            // `Completed`, a `Superseded`, the drop-resolved `Undelivered`, an `Interrupted`
            // from the connection going away, a `TimedOut`) either settles the card through
            // the event stream or leaves nothing to say.
            let meta = match waiter.wait(&SystemClock, &stop, Some(CONTROL_ACK_WAIT)) {
                LifecycleOutcome::NoOp => Meta::ControlNoOp { service },
                LifecycleOutcome::Refused => Meta::ControlRefused {
                    service,
                    message: DRAINING_REFUSAL.to_string(),
                },
                _ => return,
            };
            let frame = framed(&Frame::Meta(meta));
            // `try_send` like every other write to a client queue: a full queue drops the
            // frame rather than back-pressuring.
            let _ = tx.try_send(frame);
        })
        .ok();
}

/// Drop `name` from the seed registry — its entry, its state-dwell stamp and its last-emit
/// stamp — so a late attach / reconnect agrees with the live view rather than re-seeding a
/// ghost row. The one prune both drop paths run (a reload's `dropped` verdict and an orphan's
/// stop edge), so the two cannot drift. The activity stamp goes with the name because an
/// `instances auto` index is **reused** (ADR-0047): leaving it behind would hand the next copy
/// minted onto that name the retired copy's idle age.
///
/// Deliberately leaves `run_started_at`/`next_run_at` (already cleared by `emit`'s
/// `"stopped"` arm).
fn prune_service(inner: &mut Inner, name: &str) {
    inner.services.retain(|s| s.name != name);
    inner.state_entered_at.remove(name);
    inner.last_activity_at.remove(name);
}

/// `fresh` — a reload-added or pool-spawned service's full seed metadata — carrying over the
/// **run history** the registry entry it replaces already folded. The two upserts that mint a
/// card (`added`, `spawned`) replace the stored entry wholesale, which is right for metadata
/// (the new recipe wins) but would zero counters that are *history*, not config: a reload that
/// re-adds a service would reintroduce exactly the reset-to-zero these counters exist to
/// remove, and the next boot's seed is the only thing that would ever restore them.
///
/// Deliberately narrow: `tokens`/`cost`/`turns` keep their own reload reset (domain, not this one), so the asymmetry is a choice a reader can see rather than an
/// oversight.
fn carry_run_history(entry: &ServiceState, fresh: ServiceState) -> ServiceState {
    ServiceState {
        runs_total: entry.runs_total,
        run_failures_total: entry.run_failures_total,
        run_time_total_ms: entry.run_time_total_ms,
        ok_run_time_total_ms: entry.ok_run_time_total_ms,
        ..fresh
    }
}

/// Pull `service`'s card from every attached client **and** from the seed registry, and
/// narrate the drop with `reason`. The one drop path, two callers: the orphan-stopped
/// edge inside [`BroadcastReporter`] and the `instances auto` retire
/// ([`SocketHost::drop_service`]). The registry prune is the same [`prune_service`] the
/// reload path runs, under the one lock that also fans the [`Meta::Dropped`] frame out —
/// so a client attaching either side of the drop reads one consistent card set.
fn drop_card(shared: &Shared, service: &str, reason: &str) {
    let line = framed(&Frame::Meta(Meta::Dropped {
        service: service.to_string(),
    }));
    let daemon = {
        let mut inner = lock(shared);
        prune_service(&mut inner, service);
        inner.broadcast(&line);
        inner.daemon_log.clone()
    };
    // Narrated outside the registry lock, as every other daemon-log write from here is.
    if let Some(daemon) = daemon {
        daemon.service(service, "dropped", Some(reason));
    }
}

/// Fan one lane's effective capacity out to every attached client — the body behind
/// [`SocketHost::broadcast_queue_capacity`], written as a free function over the registry
/// so the **mux** (which holds a `Shared`, not the host) reaches the same one broadcaster.
/// The [`drop_card`] arrangement exactly.
fn broadcast_lane(shared: &Shared, queue: &str, capacity: u32) {
    let line = framed(&Frame::Meta(Meta::QueueCapacity {
        queue: queue.to_string(),
        capacity,
    }));
    lock(shared).broadcast(&line);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parity::STOPPED_ORPHAN;
    use afkd_engine::control::{control_channel, ControlRequest};
    use afkd_engine::report::NoopReporter;
    use afkd_engine::testutil::RecordingSink;
    use std::sync::mpsc::Receiver;
    use std::time::Instant;

    /// A seed [`ServiceState`] for `name`: default metadata + the `stopped` coarse state,
    /// mirroring how the old name-only seed presented. The one place the test hosts' seed
    /// entries are spelled; tests needing real metadata override the fields they care about
    /// through a `..service_state_seed(..)` spread.
    fn service_state_seed(name: &str) -> ServiceState {
        ServiceState {
            name: name.to_string(),
            state: "stopped".to_string(),
            trigger_label: String::new(),
            trigger_detail: String::new(),
            trigger_fields: Vec::new(),
            confined: false,
            busy_ms: 0,
            group: String::new(),
            icon: String::new(),
            description: String::new(),
            queue: String::new(),
            queue_priority: String::new(),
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
        started_with_runs(seed, None)
    }

    /// [`started`] with an explicit `runs_base` — the disk a served backfill would read.
    /// A UDS host is never served one, which is exactly what one of the tests below proves.
    fn started_with_runs(
        seed: &[&str],
        runs_base: Option<PathBuf>,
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
            sender,
            Arc::new(|| {}),
            &states,
            None,
            runs_base,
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
        started_tcp_auth(AuthPolicy::Password(Arc::from(password)), seed, None)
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
            Some(runs_base),
        )
    }

    /// The shared body of [`started_tcp`]/[`started_tcp_open`], parameterised on how the
    /// TCP endpoint authenticates.
    fn started_tcp_auth(
        auth: AuthPolicy,
        seed: &[&str],
        runs_base: Option<PathBuf>,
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
            sender,
            Arc::new(|| {}),
            &states,
            Some(tcp),
            runs_base,
            None,
        )
        .unwrap();
        let addr = host.tcp_addr().expect("the TCP endpoint bound");
        (host, addr, rx, dir)
    }

    /// A `BindSetting` whose block carries the given scalar entries (`listen`/`password`),
    /// each stamped with a source line — for the `parse_tcp_endpoint` unit tests. The
    /// bare-word `password none` sentinel is off; [`bind_block_open`] is its twin.
    fn bind_block(entries: &[(&str, &str, usize)]) -> afkd_lang::BindSetting {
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
        afkd_lang::BindSetting {
            settings: SettingsTree::from_entries(entries),
            password_none: false,
            line: 1,
        }
    }

    /// [`bind_block`] with the bare-word `password none` sentinel set — the shape the
    /// grammar produces for `bind { listen "…"; password none }`: the flag on, and **no**
    /// `password` entry in the tree at all.
    fn bind_block_open(entries: &[(&str, &str, usize)]) -> afkd_lang::BindSetting {
        afkd_lang::BindSetting {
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
        /// Connect to the host's UDS socket, with a read timeout so a stuck test fails fast
        /// rather than hanging.
        fn connect(path: &Path) -> Self {
            Self::from_stream(ControlStream::Uds(UnixStream::connect(path).unwrap()))
        }

        /// Connect to the host's TCP endpoint (the port-0 bound address).
        fn connect_tcp(addr: SocketAddr) -> Self {
            Self::from_stream(ControlStream::Tcp(TcpStream::connect(addr).unwrap()))
        }

        /// Wrap a connected stream with a bounded read timeout and a cloned write half.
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

        /// Send a `Hello` at `proto` with no password (the UDS / local-trust case).
        fn hello(&mut self, proto: u32) {
            self.send(&Handshake::Hello {
                proto,
                password: None,
            });
        }

        /// Send a `Hello` at `proto` carrying `password` (the TCP auth case).
        fn hello_with_password(&mut self, proto: u32, password: &str) {
            self.send(&Handshake::Hello {
                proto,
                password: Some(password.to_string()),
            });
        }

        /// Send any serializable wire message as one JSONL line.
        fn send<T: serde::Serialize>(&mut self, msg: &T) {
            self.writer
                .write_all(proto::to_line(msg).as_bytes())
                .unwrap();
            self.writer.write_all(b"\n").unwrap();
            self.writer.flush().unwrap();
        }

        /// Read one line, or `None` on EOF / timeout.
        fn read_line(&mut self) -> Option<String> {
            let mut line = String::new();
            match self.reader.read_line(&mut line) {
                Ok(0) | Err(_) => None,
                Ok(_) => Some(line.trim_end().to_string()),
            }
        }

        /// Decode the next line as `T`.
        fn read<T: serde::de::DeserializeOwned>(&mut self) -> T {
            proto::from_line(&self.read_line().expect("a line")).unwrap()
        }

        /// Drive past the Welcome + Snapshot so the client is fully attached (reading
        /// the snapshot proves registration — it and the client push share the lock).
        fn attach(&mut self) {
            self.hello(PROTO_VERSION);
            let _welcome: Handshake = self.read();
            let snapshot: Frame = self.read();
            assert!(matches!(snapshot, Frame::Meta(Meta::Snapshot { .. })));
        }
    }

    /// Receive one control command within a bounded window.
    fn recv(rx: &Receiver<ControlRequest>) -> ServiceControl {
        rx.recv_timeout(Duration::from_secs(2)).unwrap().command
    }

    /// Spin until `cond` holds or a 2s deadline passes (then panic) — for the settles no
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

    #[test]
    fn the_socket_binds_0600_over_a_stale_file_and_unlinks_on_drop() {
        // A crashed daemon leaves its socket path behind: the bind unlinks the stale file and
        // re-binds it owner-only, and a clean shutdown unlinks the socket again.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sock");
        fs::write(&path, b"stale").unwrap();
        let (sender, _rx) = control_channel();
        let host =
            SocketHost::start(&path, sender, Arc::new(|| {}), &[], None, None, None).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o777,
            0o600,
            "the stale file was re-bound as a 0600 socket"
        );
        drop(host);
        assert!(!path.exists(), "a clean shutdown unlinks the socket");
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
            started_tcp_auth(AuthPolicy::Open, &["web"], None);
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
                password: password.map(str::to_string),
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
        let host =
            SocketHost::start(&path, sender, Arc::new(|| {}), &seed, None, None, None).unwrap();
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
        // Blocking #2 (daemon half): `service_abandoned` broadcasts the live
        // `ServiceCrashed { poisoned: true }` edge AND makes the poison **durable** on the
        // stored entry, so a client attaching *after* the abandon (the reconnect case) reads
        // `state: "crashed"` + `poisoned: true` from the snapshot — not a plain re-armable
        // crash. Without the persisted field a reconnect would drop the poison.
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
    fn agent_finished_accumulates_cumulative_usage_into_the_snapshot() {
        // The daemon's per-service cumulative usage (tokens/cost/turns) folds onto the
        // registry entry as each agent run finishes (host `emit`, under the broadcast
        // lock), so a late attach's snapshot carries the running session total — the seam
        // that lets `afkd top` seed the header `tok`/`$` from the daemon's real spend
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

    /// Plant a service's run history on a fresh disk and return the runs base to start a host
    /// with: one ok run of 90s, one failed run of 60s, and a dir killed mid-run (an open root)
    /// that must contribute nothing — the shape a daemon that has been running for days leaves
    /// behind for the *next* daemon to seed from. The shared `parity::run_history_events`
    /// fixture, so the host's expectations cannot drift from the fold's own tests.
    fn planted_history_runs_base(home: &tempfile::TempDir, service: &str) -> PathBuf {
        use afkd_engine::trace::NodeStatus;
        for (run, events, mtime) in [
            (
                "260819-093015-card-70qVKLzs-1",
                crate::parity::run_history_events(NodeStatus::Ok, 90_000),
                1_000,
            ),
            (
                "260819-101500-card-70qVKLzs-2",
                crate::parity::run_history_events(NodeStatus::Failed, 60_000),
                2_000,
            ),
            (
                "260819-110000-card-70qVKLzs-3",
                crate::parity::run_history_events(NodeStatus::Ok, 30_000)[..2].to_vec(),
                3_000,
            ),
        ] {
            let dir = crate::parity::run_dir(home.path(), service, run);
            crate::parity::write_trace_jsonl(&dir, &events);
            crate::parity::set_mtime(&dir, mtime);
        }
        home.path().join(crate::paths::RUNS_LEAF)
    }

    /// Drive `client` through the handshake and return `service`'s entry from its snapshot.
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
    fn a_run_completing_before_the_attach_lands_in_the_snapshot_not_the_stream() {
        // The live fold and the attach snapshot are guarded by the same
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
                _ => continue,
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
        // Both are right to overwrite *metadata* — the new recipe wins — but the run history is
        // history, not config, and zeroing it would reintroduce exactly the reset this change
        // removes (the next boot's seed is the only thing that would ever bring it back).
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
            "Config reloaded · 1 added".to_string(),
            vec![readded.clone()],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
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

        host.broadcast_spawned(readded, Vec::new());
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
            "Config reloaded · 2 added".to_string(),
            vec![worker.clone(), web.clone()],
            Vec::new(),
            vec!["gone".into()],
            vec!["back".into()],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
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
                warnings: Vec::new(),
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
            web.queue_priority = "low".into();
            // And the boot-seed icon — the default a service that names none is seeded with.
            // A recolour is the *only* thing a cosmetic-only reload changes, so a merge that
            // dropped this field would leave a late attach reading the old glyph forever.
            web.icon = "🔹".into();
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
            icon: "🚀".into(),
            description: String::new(),
            queue: "ops.heavy".into(),
            queue_priority: "high".into(),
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
        host.broadcast_reload_result(
            "config reloaded (1 change(s) applied)".to_string(),
            Vec::new(),
            vec![changed.clone()],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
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
                warnings: Vec::new(),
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
            vec![("every".to_string(), "2h".to_string())],
            "the new structured trigger merged onto the durable entry — a late attach reads \
             the fresh block, not the stale boot seed"
        );
        assert!(web.confined, "the new sandbox flag merged in");
        assert_eq!(
            web.icon, "🚀",
            "the new icon merged onto the durable entry — a late attach draws the glyph the \
             reload repainted, not the boot seed's default"
        );
        assert_eq!(
            web.queue, "ops.heavy",
            "the new queue lane merged onto the durable entry — a late attach names the lane \
             the reload moved the service to, not the boot seed"
        );
        assert_eq!(
            web.queue_priority, "high",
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
            icon: String::new(),
            description: String::new(),
            queue: String::new(),
            queue_priority: String::new(),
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
        // Config order puts the added `lunchbox` service *between* the two seeded services;
        // `older.chore` was removed from the config but is still running, so it is orphaned
        // and the order names it nowhere.
        let order: Vec<String> = ["afkd.selfdev", "lunchbox.develop", "printouts"]
            .iter()
            .map(|n| (*n).to_string())
            .collect();
        host.broadcast_reload_result(
            "Config reloaded · 1 added, 1 orphaned".to_string(),
            vec![added],
            Vec::new(),
            vec!["older.chore".into()],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            order.clone(),
            Vec::new(),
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
            "Config reloaded · 1 removed".to_string(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            vec!["worker".to_string()],
            Vec::new(),
            vec!["web".to_string()],
            Vec::new(),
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
                warnings: Vec::new(),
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
                BTreeSet::from(["web".to_string()]),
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

    /// Build a [`StopEdge`]. The stashed defs are **real**
    /// [`crate::reconcile::EffectiveDef`]s the reload path stores, computed from a loaded
    /// config by the same `effective_def` — not a stand-in — so the stash under test holds
    /// what the daemon's really holds. Each stashed name carries the one def a loaded
    /// service has: the stash is keyed by name, and the shared orphan-group snapshot's
    /// packaged identities (`gamla.清理`) are names this config does not spell.
    fn stop_edge(stashed: &[&str]) -> StopEdge {
        let config = crate::testconfig::load_src(
            "import \"core\"; import \"core:interval\"\n\nrutin :: service(interval) {\n  \
             every 1h\n\n  on_run(run: core.Run) {\n    $ true\n  }\n}\n",
        );
        let def = crate::reconcile::effective_def(&config, &config.services[0]);
        let defs = stashed
            .iter()
            .map(|name| ((*name).to_string(), def.clone()))
            .collect();

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sock");
        let (sender, rx) = control_channel();
        let seed = crate::parity::orphan_group_snapshot();
        let host =
            SocketHost::start(&path, sender, Arc::new(|| {}), &seed, None, None, None).unwrap();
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
        // ADR-0047: an `instances auto` copy is a real service the config never named, so
        // its card needs the same full seed a reload-added one gets — and it must land
        // **beside its base**, not appended past every configured service. Both halves are
        // asserted over the one registry: the frame an attached client reads, and the
        // snapshot a client attaching *after* the mint reads.
        let fx = stop_edge(&[]);
        let mut client = TestClient::connect(&fx.path);
        client.attach();

        let base = crate::parity::orphan_group_snapshot()
            .into_iter()
            .find(|s| s.name == "older.chore_backup")
            .expect("the fixture defines the base");
        let copy = ServiceState {
            name: "older.chore_backup.1".to_string(),
            state: "starting".to_string(),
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
        .map(str::to_string)
        .collect();
        fx.host.broadcast_spawned(copy.clone(), order.clone());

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
                service: STOPPED_ORPHAN.to_string(),
                paused: true,
            }),
            "the stop settles on the wire first"
        );
        assert_eq!(
            client.read::<Frame>(),
            Frame::Meta(Meta::Dropped {
                service: STOPPED_ORPHAN.to_string(),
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
                service: STOPPED_ORPHAN.to_string(),
                paused: true,
            }),
            "the repeat still settles…"
        );
        assert_eq!(
            client.read::<Frame>(),
            Frame::Event(Event::ServiceArmed {
                service: "solo".to_string(),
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
                service: "older.chore_backup".to_string(),
                paused: true,
            }),
        );
        // The next frame is the following event, so nothing was emitted in between.
        fx.observer.service_armed("solo");
        assert_eq!(
            client.read::<Frame>(),
            Frame::Event(Event::ServiceArmed {
                service: "solo".to_string(),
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
        assert_eq!(entry.icon, "🔹", "…with its seed metadata intact");
        assert_eq!(entry.trigger_label, "Daily");
        drop(inner);
        drop(fx);
    }

    #[test]
    fn a_crashed_orphan_keeps_its_card() {
        // Decision 1 of the plan, and the carve-out the supervisor already makes: a crash emits
        // no stop edge (`finish_stop`'s `Crashing` arm re-announces `service_crashed` instead of
        // `service_paused(true)`, so the `Crashed` alarm is not folded to a plain stop). A card
        // silently vanishing on a crash would destroy the only evidence the operator has, so the
        // orphan keeps its card *and* its stash entry, pruned at the next reload as today.
        let fx = stop_edge(&[STOPPED_ORPHAN]);
        let mut client = TestClient::connect(&fx.path);
        client.attach();

        fx.observer
            .service_crashed(STOPPED_ORPHAN, "run_cmd exited 137");

        assert_eq!(
            client.read::<Frame>(),
            Frame::Event(Event::ServiceCrashed {
                service: STOPPED_ORPHAN.to_string(),
                reason: "run_cmd exited 137".to_string(),
                poisoned: false,
            }),
            "a crash broadcasts the crash, and nothing else"
        );
        assert!(
            registry_names(&fx.host).contains(&STOPPED_ORPHAN.to_string()),
            "the crashed orphan keeps its card as evidence"
        );
        assert!(
            fx.orphans.snapshot().contains_key(STOPPED_ORPHAN),
            "…and its stash entry, for the next reload to prune"
        );
        drop(fx);
    }

    #[test]
    fn the_orphan_and_stale_bits_last_until_adoption_or_the_rearm() {
        // A removed-but-still-**running** service stays in the seed registry (nothing prunes
        // it — that is the whole point of the orphan sigil), and a changed-but-running one
        // stays on its old recipe (ADR-0028's cold reload). So both reconcile verdicts are
        // folded into the entry's durable bits: a later attach draws the `!` and the 🕸️ from
        // the snapshot alone, not from a live broadcast it never saw. Adoption clears the
        // orphan bit; there is no "un-stale" verdict, so the stale bit clears on the re-arm,
        // when the operator's `r` adopts the staged recipe.
        let (host, _path, _rx, _dir) = started(&["victim", "web"]);
        let bits = |name: &str| {
            let inner = lock(&host.shared);
            let entry = inner
                .services
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("`{name}` stays in the seed registry"));
            (entry.orphan, entry.stale)
        };

        host.broadcast_reload_result(
            "Config reloaded · 1 changed, 1 orphaned".to_string(),
            Vec::new(),
            Vec::new(),
            vec!["victim".into()],
            Vec::new(),
            Vec::new(),
            vec!["web".into()],
            Vec::new(),
            Vec::new(),
        );
        assert_eq!(bits("victim"), (true, false), "the orphan bit is durable");
        assert_eq!(bits("web"), (false, true), "the stale bit is durable");

        host.broadcast_reload_result(
            "Config reloaded · 1 adopted".to_string(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            vec!["victim".into()],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );
        assert_eq!(
            bits("victim"),
            (false, false),
            "adoption clears the orphan bit"
        );
        assert_eq!(bits("web"), (false, true), "a reload does not un-stale");

        let observer = host.reporter(Arc::new(NoopReporter), Arc::new(OrphanStash::default()));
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
        // A service that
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
        observer.service_next_run("web", Some(Duration::from_secs(1800)));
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
        observer.service_next_run("web", Some(Duration::from_secs(1800)));
        assert!(snapshot_service(&path, "web").next_ms.is_some());
        observer.service_paused("web", true);
        assert_eq!(
            snapshot_service(&path, "web").next_ms,
            None,
            "a stopped service clears the countdown"
        );

        // A crash likewise clears it.
        observer.service_next_run("web", Some(Duration::from_secs(1800)));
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

        observer.service_next_run("web", Some(Duration::from_secs(1800)));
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
        // `busy_ms` stays 0, so the info view's `Total run time` and `afkd status`'s `run`
        // never bill a wait or a look at a board that claimed nothing. The badge's own elapsed
        // rides `state_ms`. The check's open is the wait's close (`queued → checking`, never a
        // blink through `armed`), and its own close folds to `armed` — but must NOT go
        // through `service_armed`: that hook clears the durable `stale` sigil, and looking at
        // a board says nothing about which recipe the instance runs.
        let (host, path, _rx, _dir) = started(&["web"]);
        let observer = host.reporter(Arc::new(NoopReporter), Arc::new(OrphanStash::default()));
        observer.service_next_run("web", Some(Duration::from_secs(1800)));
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

    /// Connect a fresh client, read its attach snapshot, and return the named service's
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
        // copy's last-emit stamp is a ghost the next copy minted onto that name would read:
        // the card's operator watched a seconds-old `afkd.discuss.2` report the previous
        // copy's `10m 54s` idle age. The retire drops the stamp with the registry entry, so
        // the re-mint starts blank until its own first in-run emit.
        //
        // The rewinds stay at 3s deliberately — a monotonic `Instant` cannot name a moment
        // before the machine booted (the rule `the_state_age_is_stamped_at_boot_and_on_a_change_only`
        // spells out), and `None` vs. *any* positive age proves the same thing.
        let (host, path, _rx, _dir) = started(&["afkd.discuss"]);
        let copy = ServiceState {
            state: "idle".to_string(),
            ..service_state_seed("afkd.discuss.2")
        };
        let order = vec!["afkd.discuss".to_string(), copy.name.clone()];
        host.broadcast_spawned(copy.clone(), order.clone());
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
        // Asserted at the seam, before any re-mint: the prune this fix owns is what clears
        // the stamp, so moving the clear onto the mint path would still fail here.
        assert!(
            !lock(&host.shared).last_activity_at.contains_key(&copy.name),
            "the retire drops the copy's last-emit stamp with its registry entry",
        );

        // The index comes back: the same name is minted again.
        host.broadcast_spawned(copy.clone(), order.clone());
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
        let host =
            SocketHost::start(&path, sender, Arc::new(|| {}), &seed, None, None, None).unwrap();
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

    /// Plant a **real** (trace-bearing) run dir for `service` under `home`'s runs base and age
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
        let dir = crate::parity::run_dir(home, service, run);
        crate::parity::write_trace_jsonl(&dir, &crate::parity::parity_events());
        std::fs::write(
            dir.join(RUN_LOG_FILE),
            "260722 19:58:51.021 [web] 🚀 部署 cargo build --release\n",
        )
        .expect("write run.log");
        // Ages are modest (seconds to a day) and always well under any runner's host uptime,
        // so the `boot − age` re-anchor never underflows `CLOCK_MONOTONIC`.
        let at = std::time::SystemTime::now() - Duration::from_secs(age_secs);
        for file in [RUN_LOG_FILE, afkd_engine::log::TRACE_FILE] {
            std::fs::File::open(dir.join(file))
                .expect("open run file")
                .set_modified(at)
                .expect("age run file");
        }
        crate::parity::set_mtime(&dir, dir_mtime);
        dir
    }

    /// Plant the **abandoned** arming dir the daemon mints when a service arms and never
    /// runs: a 0-byte `run.log`, no `trace.jsonl`. Reporting its mtime as activity is exactly
    /// what collapsed every row onto the daemon's boot.
    fn plant_arming_dir(home: &Path, service: &str, run: &str, dir_mtime: u64) -> PathBuf {
        let dir = crate::parity::run_dir(home, service, run);
        std::fs::write(dir.join(RUN_LOG_FILE), b"").expect("empty run.log");
        crate::parity::set_mtime(&dir, dir_mtime);
        dir
    }

    /// Plant a runless **sandbox lifecycle** run dir: a lone `Sandbox` scope wrapper
    /// open/close, no work node — the shape an **empty** `init`/`cleanup` under `in_sandbox`
    /// persists when a daemon reload re-arms the service (`Start` re-runs `init`, so a sandboxed
    /// service writes a run-shaped dir whose trace is only the wrapper). Its files carry a real
    /// `run.log`+`trace.jsonl`, so it passes the cheap presence gate; only the content gate
    /// ([`backfill::newest_recorded_run_dir`]) tells it from a run. Reporting its *reload*-instant
    /// mtime as `Last Activity` is the half of the bug the disk seed still leaked. `age_secs`
    /// ages its files; `dir_mtime` orders the picker.
    fn plant_sandbox_lifecycle_dir(
        home: &Path,
        service: &str,
        run: &str,
        dir_mtime: u64,
        age_secs: u64,
    ) -> PathBuf {
        let dir = crate::parity::run_dir(home, service, run);
        crate::parity::write_trace_jsonl(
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
        std::fs::write(
            dir.join(RUN_LOG_FILE),
            "260724 07:39:49.788 [lunchbox.digest] \n",
        )
        .expect("write run.log");
        let at = std::time::SystemTime::now() - Duration::from_secs(age_secs);
        for file in [RUN_LOG_FILE, afkd_engine::log::TRACE_FILE] {
            std::fs::File::open(dir.join(file))
                .expect("open run file")
                .set_modified(at)
                .expect("age run file");
        }
        crate::parity::set_mtime(&dir, dir_mtime);
        dir
    }

    /// The seed-registry entries [`boot_activity_seed`] walks, one per name.
    fn seed_states(names: &[&str]) -> Vec<ServiceState> {
        names
            .iter()
            .map(|name| ServiceState {
                name: (*name).to_string(),
                state: "armed".to_string(),
                trigger_label: "Daily".to_string(),
                trigger_detail: String::new(),
                trigger_fields: Vec::new(),
                confined: false,
                busy_ms: 0,
                group: String::new(),
                icon: String::new(),
                description: String::new(),
                queue: String::new(),
                queue_priority: String::new(),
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
        // newest **real** run's own last-write age, not the boot instant (or a service
        // reads the restart instead). One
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
            Some(&home.path().join(crate::paths::RUNS_LEAF)),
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
            boot_activity_seed(None, &seed_states(&names), boot).is_empty(),
            "no runs base ⇒ an empty seed, never a fault",
        );
    }

    #[test]
    fn uds_and_tcp_snapshots_agree_on_last_activity() {
        // **One** number, identical over both transports. One host, one
        // planted disk, one seed — attached over UDS and over TCP, asserting the two snapshots
        // read the same value rather than two hand-written expectations. The client keeps no
        // second opinion on either path, so this can only hold by construction.
        let home = tempfile::tempdir().unwrap();
        plant_aged_run(home.path(), "web", "260722-195851-m", 1_000, 90);
        let runs = home.path().join(crate::paths::RUNS_LEAF);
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
        // The decided rule (ADR-0030 amendment): `Last Activity` is the age of a service's last
        // output **from a run**. At boot each service opens an init-lifecycle run, and a
        // sandboxed one narrates into it — an emit, on the very sinks that stamp the map. If
        // that counted, the disk seed would be overwritten by the restart instant for every
        // sandboxed service and only the blank rows would be fixed, not the misreporting ones.
        // `init`/`cleanup` emit no run-boundary events, so `run_started_at` is the seam.
        let home = tempfile::tempdir().unwrap();
        plant_aged_run(home.path(), "web", "260722-195851-m", 1_000, 90);
        let runs = home.path().join(crate::paths::RUNS_LEAF);
        let (host, _path, _rx, _dir) = started_with_runs(&["web"], Some(runs));
        let seeded = *lock(&host.shared)
            .last_activity_at
            .get("web")
            .expect("the boot seed ran");

        // The boot lifecycle's own shape: the `[sbox]` narration line and the `Sandbox` node
        // the init run opens and closes — with **no run in flight**.
        let log = log_sink("web", &host);
        let trace = trace_sink("web", &host);
        log.write_line(EngineLogStream::Stdout, b"[sbox] enter afkd.sandbox\n");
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
        log.write_line(EngineLogStream::Stdout, b"[sbox] leave afkd.sandbox\n");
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
        // The between-snapshots re-anchor. A poller re-reports a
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
        // re-arms every beat, not once (the freeze-at-`0s` bug's fix).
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
        // `ControlScope::One` — ADR-0047 #8's carve-out for `afkd top`: each copy is already
        // its own row with its own keys and the cursor is on exactly one, so a key must never
        // reach a row the cursor is not on, including one pressed on the **base** row of a
        // live pool, which is the whole shape the family rule would otherwise catch.
        let (host, path, rx, _dir) = started(&["bosse.0", "bosse.1"]);
        let mut client = TestClient::connect(&path);
        client.attach();

        let service = || "bosse.0".to_string();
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

    /// Receive one control **request** (command + ack) within a bounded window — the
    /// ack-carrying twin of [`recv`], which drops the handle.
    fn recv_request(rx: &Receiver<ControlRequest>) -> ControlRequest {
        rx.recv_timeout(Duration::from_secs(2)).unwrap()
    }

    #[test]
    fn a_control_outcome_answers_only_the_client_that_pressed() {
        // A verb the supervisor resolves `NoOp` emits no event whatsoever, so the issuing
        // client's optimistic badge would tick forever — and a scripted `afkd run <svc>` would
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

        let service = || "lunchbox.develop".to_string();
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
        // (`command_label`, ADR-0065). They are what makes `afkd stop <svc>` auditable as
        // `control from client #N: stop <svc>`, so they are asserted against each other over
        // the shared `ControlVerb::command` mapping rather than as two hand-written strings.
        // A qualified name, since that is what the daemon really knows a service by.
        let service = "lunchbox.develop";
        for verb in [
            crate::ControlVerb::Start,
            crate::ControlVerb::Stop,
            crate::ControlVerb::Restart,
            crate::ControlVerb::Run,
            crate::ControlVerb::Abandon,
        ] {
            assert_eq!(
                command_label(&verb.command(service)),
                Some(format!("{} {service}", verb.word())),
                "the daemon log and the CLI disagree about `{}`",
                verb.word()
            );
        }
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
        // A client's fold-state push is held in memory and replayed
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
                assert_eq!(view, Some(overwritten), "the last push is the one held")
            }
            other => panic!("expected a snapshot, got {other:?}"),
        }
        drop(host);
    }

    #[test]
    fn a_control_command_while_quitting_reaches_the_supervisor_and_a_refusal_answers_it() {
        // ADR-0026 (2026-10-07): a quit serves or refuses each verb per service, so the host
        // no longer refuses operator commands outright — the command reaches the supervisor,
        // and when the supervisor refuses it (that service's quit stage has begun) the
        // issuing client is told why with `Meta::ControlRefused`.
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
    fn a_draining_daemon_answers_read_only_queries_and_lanes_but_refuses_a_reload() {
        // The drain guard (ADR-0026, 2026-10-07). A read-only query has nothing to drop, and
        // "what is it doing / what has it run / can this host still run it / would this
        // config still load?" are fair questions of a daemon that is winding down — so all
        // four are answered ahead of the guard, the drain visible in the status document's
        // own states. A quit stops services band by band, so a lane whose band has not been
        // reached still runs work: the lane verb is served and broadcast. `Ctrl-R` is the one
        // verb refused outright — no reconcile runs against a draining supervisor.
        use std::sync::atomic::AtomicUsize;

        let home = tempfile::tempdir().unwrap();
        let status = Arc::new(crate::status::StatusHandle::new(
            home.path().join("status.json"),
            Path::new("/h/.config/afkd/afkd.conf"),
            &["lunchbox.develop".to_string()],
        ));
        status.stopping("lunchbox.develop");
        let corpus = crate::parity::run_corpus();
        let (_config_dir, config_path) = probeless_config();
        let reloads = Arc::new(AtomicUsize::new(0));
        let trigger = {
            let reloads = Arc::clone(&reloads);
            Arc::new(move || {
                reloads.fetch_add(1, Ordering::SeqCst);
            }) as ReloadTrigger
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sock");
        let (sender, _rx) = control_channel();
        let host = SocketHost::start(
            &path,
            sender,
            trigger,
            &[],
            None,
            Some(corpus.path().join(crate::paths::RUNS_LEAF)),
            None,
        )
        .unwrap();
        host.set_status(status);
        host.set_config_path(&config_path);
        let lane = "ops.媒体-gpu";
        let queues = afkd_engine::queue::QueueRegistry::new();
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
        let corpus = crate::parity::run_corpus();
        let runs_base = corpus.path().join(crate::paths::RUNS_LEAF);
        let (with_corpus, corpus_path, _corpus_rx, _corpus_dir) =
            started_with_runs(&[], Some(runs_base.clone()));
        let no_config = "this daemon has no config to check".to_string();
        for (path, command, message) in [
            (
                &bare_path,
                Command::Status,
                "this daemon has no status snapshot".to_string(),
            ),
            (
                &bare_path,
                Command::Runs { service: None },
                crate::RunsError::AnchorUnset.to_string(),
            ),
            (&bare_path, Command::Doctor, no_config.clone()),
            (&bare_path, Command::Validate, no_config),
            (
                &corpus_path,
                Command::Runs {
                    service: Some("lunchbox.absent".to_string()),
                },
                crate::RunsError::NoSuchService {
                    service: "lunchbox.absent".to_string(),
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
    fn a_runs_query_is_answered_from_the_daemons_own_corpus() {
        // ADR-0079 §2d, two-sided over a real socket: a client attaches, asks `Command::Runs`,
        // and gets the daemon's own run listing back — the same rows the local reader folds
        // off that same disk, stamped with the daemon's clock. Driven over the shared
        // adversarial corpus, so a pool copy, a failed run and an unfinished one all cross.
        let corpus = crate::parity::run_corpus();
        let runs_base = corpus.path().join(crate::paths::RUNS_LEAF);
        let (host, path, _rx, _dir) = started_with_runs(&[], Some(runs_base.clone()));

        let before = crate::status::now_ms();
        let mut client = TestClient::connect(&path);
        client.attach();
        client.send(&Frame::Command(Command::Runs { service: None }));

        let Frame::Meta(Meta::Runs { json, now_ms }) = client.read::<Frame>() else {
            panic!("the query is answered with the run listing");
        };
        assert!(!json.contains('\n'), "the wire spelling is compact: {json}");
        assert_eq!(
            crate::runs::from_document(&json),
            crate::runs::collect(Some(&runs_base), None, crate::RUNS_LIMIT).unwrap(),
            "the served rows are the ones the local reader folds off the same disk",
        );
        assert!(
            (before..=crate::status::now_ms()).contains(&now_ms),
            "the daemon's own clock rides with the listing: {now_ms}"
        );
        // Narrowing crosses too, and is resolved against the daemon's corpus, not the
        // client's.
        client.send(&Frame::Command(Command::Runs {
            service: Some(crate::parity::CORPUS_QUALIFIED.to_string()),
        }));
        let Frame::Meta(Meta::Runs { json, .. }) = client.read::<Frame>() else {
            panic!("a narrowed query is answered with the run listing");
        };
        let narrowed = crate::runs::from_document(&json);
        assert_eq!(narrowed.len(), 3, "{narrowed:?}");
        assert!(narrowed
            .iter()
            .all(|row| row.service == crate::parity::CORPUS_SEGMENT));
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
            "daemon.afkd",
            "import \"core\"; import \"core:manual\"\n\nnoop :: service(manual) {\n  on_run(run: core.Run) {\n    $ true\n  }\n}\n",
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
        let (open, open_addr, _open_rx, _open_dir) = started_tcp_auth(AuthPolicy::Open, &[], None);
        open.set_config_path(&config_path);
        let (gated, gated_addr, _gated_rx, gated_dir) = started_tcp("s3cret", &[]);
        gated.set_config_path(&config_path);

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
        let host =
            SocketHost::start(&path, sender, Arc::new(|| {}), &[], None, None, None).unwrap();
        host.set_config_path(&config_path);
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
        // …and the pass released the guard on its way out, so the daemon is not wedged into
        // refusing forever.
        wait_until(|| !running.load(Ordering::SeqCst));
        drop(host);
    }

    #[test]
    fn every_failed_pass_has_its_own_answer() {
        // D1's failure arms at the pure seam, driven over real values: a config that no
        // longer builds (the daemon re-reads the file, so this is what a config deleted or
        // broken since boot produces) crosses its own sentence, and the deadline its own.
        let (config_dir, _config_path) = probeless_config();
        let gone = config_dir.path().join("gone.afkd");
        let fault = || crate::doctor(&gone, &crate::ProviderRegistry::builtin()).unwrap_err();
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
            target: Some("a-policy-name-of-realistic-length".to_string()),
            outcome: crate::ProbeOutcome::NotReady,
            reason: "no confinement backend on this host · München".to_string(),
        };
        let report = |n: usize| crate::ReadinessReport {
            findings: (0..n).map(finding).collect(),
        };
        let row = |i: usize| crate::CardRow {
            glyph: '✗',
            loc: format!("/home/u/.config/afkd/services/team/fragment-{i:04}.conf:42"),
            body: format!("Unknown step `run_agnt` in service `münchen.deploy-{i:04}`"),
            fix: "Did you mean `run_agent`?".to_string(),
            trail: " (included by /home/u/.config/afkd/afkd.conf)".to_string(),
            block: String::new(),
            json: String::new(),
        };
        let card = |n: usize| crate::ValidateCard {
            config_path: "/home/u/.config/afkd/afkd.conf".to_string(),
            rows: (0..n).map(row).collect(),
            n_errors: n,
            n_warnings: 0,
            stopped_early: false,
            subject: "/home/u/.config/afkd/afkd.conf".to_string(),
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
                crate::doctorclient::to_document(&huge).len()
            )
        );
        assert!(matches!(
            frame(&card_answer(&card(50))),
            Frame::Meta(Meta::Validate { .. })
        ));
        let huge = card(1_000);
        assert_eq!(
            frame(&card_answer(&huge)),
            refusal("findings card", crate::card::to_document(&huge).len())
        );
    }

    // --- ADR-0079 §2g: the served config validation ---------------------------------------

    /// A host wired to a **real** [`QueueRegistry`] holding `lanes` at the given capacities —
    /// the daemon's own arrangement (`run_headless` calls `set_lanes` with the retained
    /// registry), so these tests drive the production routing rather than a stub.
    fn started_with_lanes(
        lanes: &[(&str, usize)],
    ) -> (
        SocketHost,
        PathBuf,
        Arc<afkd_engine::queue::QueueRegistry>,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sock");
        let (sender, _rx) = control_channel();
        let host =
            SocketHost::start(&path, sender, Arc::new(|| {}), &[], None, None, None).unwrap();
        let queues = afkd_engine::queue::QueueRegistry::new();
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
            queue: queue.to_string(),
            // The config-derived seed never carries a capacity (`headless::service_state`
            // spells `None`); everything below has to come off the registry.
            queue_capacity: None,
            ..service_state_seed(name)
        })
        .collect();
        let host =
            SocketHost::start(&path, sender, Arc::new(|| {}), &seed, None, None, None).unwrap();
        let queues = afkd_engine::queue::QueueRegistry::new();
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
        let mut late = TestClient::connect(&path);
        late.hello(PROTO_VERSION);
        let _welcome: Handshake = late.read();
        let Frame::Meta(Meta::Snapshot { services, .. }) = late.read::<Frame>() else {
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
            sender,
            Arc::new(|| {}),
            &[],
            None,
            None,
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
        wait_until(|| {
            std::fs::read_to_string(&log)
                .map(|b| b.contains("detached"))
                .unwrap_or(false)
        });
        let body = std::fs::read_to_string(&log).unwrap();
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
            sender,
            Arc::new(|| {}),
            &[],
            None,
            None,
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
        let body = std::fs::read_to_string(&log).unwrap();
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
            service: service.to_string(),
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
            runs_base: None,
            daemon_log,
            status: None,
            lanes: None,
            host_load: None,
            config_path: None,
            doctor_running: Arc::new(AtomicBool::new(false)),
        }))
    }

    #[test]
    fn a_backed_up_client_loses_log_and_trace_frames_but_an_event_reclaims_it() {
        // §3 asymmetry, the crux (ADR-0027, ADR-0068 decision 4). The deep `CLIENT_QUEUE`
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
            service: service.to_string(),
            inner: Arc::new(afkd_engine::trace::NoopTraceSink),
            shared: Arc::clone(&host.shared),
        }
    }

    // --- The served run-tree backfill (ADR-0068 decision 5, remote amendment) ------------

    /// Plant one service's persisted run under a fresh runs base and return the base — the
    /// disk a served backfill reads. The body is the shared adversarial fixture
    /// ([`crate::parity::parity_events`]: multi-line, unicode/wide and long labels, an empty
    /// and a rich detail, a guard/zero-output node, still-open mid-run nodes), so what crosses
    /// the wire here is what a real in-progress run looks like, not a one-node placeholder.
    fn planted_runs_base(home: &tempfile::TempDir, service: &str) -> PathBuf {
        let dir = crate::parity::run_dir(home.path(), service, "260716-093015-m");
        crate::parity::write_trace_jsonl(&dir, &crate::parity::parity_events());
        crate::parity::set_mtime(&dir, 2_000);
        home.path().join(crate::paths::RUNS_LEAF)
    }

    /// The fixture's events as the wire mirrors them — what the served backfill must carry,
    /// in file order.
    fn planted_wire_events() -> Vec<TraceEvent> {
        crate::parity::parity_events()
            .into_iter()
            .map(trace_event_to_wire)
            .collect()
    }

    #[test]
    fn a_tcp_attach_serves_the_log_tail_over_the_wire() {
        // A real TCP attach delivers the newest run's `run.log` tail as `Frame::BackfillLog` —
        // after the whole tree burst and before the first live frame, on the daemon's own
        // socket, ordered by the lossless seed queue draining ahead of the live one.
        let home = tempfile::tempdir().unwrap();
        let dir = crate::parity::run_dir(home.path(), "web", "260716-093015-m");
        crate::parity::write_trace_jsonl(&dir, &crate::parity::parity_events());
        std::fs::write(
            dir.join(RUN_LOG_FILE),
            "260716 09:30:15.250 [web] \x1b[32mCompiling\x1b[0m afkd\n\
             260716 09:30:15.251 [web] cat wedge.fifo",
        )
        .unwrap();
        crate::parity::set_mtime(&dir, 2_000);
        let runs = home.path().join(crate::paths::RUNS_LEAF);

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
        let (host, path, _rx, _dir) = started_with_runs(&["web"], Some(runs));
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

    /// Decode the pre-framed served lines into [`Frame`]s — the test reader for the served
    /// backfill's tree+log burst.
    fn served_frames(runs_base: &Path, services: &[(String, bool)]) -> Vec<Frame> {
        served_backfill_lines(runs_base, services)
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
        let dir = crate::parity::run_dir(home.path(), "web", "260716-093015-m");
        crate::parity::write_trace_jsonl(&dir, &crate::parity::parity_events());
        crate::parity::set_mtime(&dir, 2_000);
        let base = home.path().join(crate::paths::RUNS_LEAF);

        for (run_log, busy, lines) in [
            (None, true, 0),
            (Some(""), true, 0),
            (Some("260716 09:30:15.250 [web] polling\n"), true, 1),
            (Some("260716 09:30:15.250 [web] polling\n"), false, 1),
        ] {
            match run_log {
                Some(text) => std::fs::write(dir.join(RUN_LOG_FILE), text).unwrap(),
                None => {
                    let _ = std::fs::remove_file(dir.join(RUN_LOG_FILE));
                }
            }
            let frames = served_frames(&base, &[("web".to_string(), busy)]);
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
                "0.0.0.0:8787".to_string(),
                false,
            ),
            (
                bind_block(&[("listen", "0.0.0.0", 2), ("password", "s3cret", 3)]),
                format!("0.0.0.0:{port}"),
                false,
            ),
            (
                bind_block(&[("listen", "0.0.0.0:9000", 2), ("password", "s3cret", 3)]),
                "0.0.0.0:9000".to_string(),
                false,
            ),
            (
                bind_block(&[("listen", "::1", 2), ("password", "s3cret", 3)]),
                format!("[::1]:{port}"),
                false,
            ),
            (
                bind_block(&[("listen", "[::1]:9000", 2), ("password", "s3cret", 3)]),
                "[::1]:9000".to_string(),
                false,
            ),
            (
                bind_block(&[("listen", "2001:db8::1", 2), ("password", "s3cret", 3)]),
                format!("[2001:db8::1]:{port}"),
                false,
            ),
            (
                bind_block_open(&[("listen", "198.51.100.4:7777", 2)]),
                "198.51.100.4:7777".to_string(),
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
        let mut len = std::mem::size_of::<i32>() as libc::socklen_t;
        // SAFETY: a live socket fd + valid integer out-params, per `getsockopt`'s contract.
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_KEEPALIVE,
                &mut value as *mut i32 as *mut libc::c_void,
                &mut len,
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
    #[allow(clippy::type_complexity)]
    fn accept_loop_fixture() -> (
        Shared,
        tempfile::TempDir,
        ControlSender,
        Receiver<ControlRequest>,
        ReloadTrigger,
    ) {
        let home = tempfile::tempdir().unwrap();
        let daemon = Arc::new(DaemonLog::start(
            home.path(),
            crate::LogFormat::Console,
            Arc::new(afkd_system::SystemLogClock::new()),
        ));
        let (sender, rx) = control_channel();
        let shared = registry(Vec::new(), Some(daemon));
        (shared, home, sender, rx, Arc::new(|| {}))
    }

    /// `daemon.log`'s lines that this loop wrote, in order.
    fn accept_lines(home: &Path) -> Vec<String> {
        std::fs::read_to_string(home.join("daemon.log"))
            .unwrap()
            .lines()
            .filter(|l| l.contains("accept "))
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn accept_is_fatal_reads_the_errno_not_the_kind() {
        // EMFILE (24) and ENFILE (23) have their own `TooManyOpenFiles` since rustc 1.99,
        // which is why the pair is ENOBUFS/EBADF.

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
        // The bug, inverted: an EMFILE no longer ends the loop, so the connection *after*
        // it is genuinely served. The `Ok` peer is kept (write-shutdown so the handler sees
        // EOF at once) and read back — `Ok(0)` means the handler thread ran the connection
        // and closed the server side, which only the loop's `Ok` arm can produce.
        let (shared, home, control, _rx, reload) = accept_loop_fixture();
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
            listener,
            AuthPolicy::LocalTrust,
            &shared,
            &control,
            &reload,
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
        let (shared, home, control, _rx, reload) = accept_loop_fixture();
        let listener = ScriptedListener::new(vec![
            accept_err(libc::EMFILE),
            accept_err(libc::EMFILE),
            after_the_quiet(accept_ok()),
            accept_err(libc::EBADF),
        ]);
        let stop = AtomicBool::new(false);

        accept_loop(
            listener,
            AuthPolicy::LocalTrust,
            &shared,
            &control,
            &reload,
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
        // Observed, not imagined: a daemon under `ulimit -n 64` taking a 120-connection
        // burst does NOT fail steadily — it sits exactly at the ceiling, where every
        // `STOP_POLL` slice frees one fd, serves one connection and fails the next. A
        // counter alone therefore reads that as a run of length 1 over and over, and the
        // edge trigger writes a `deferred`/`recovered` pair per slice (measured: 40 lines
        // in one second). `ACCEPT_RECOVERY_QUIET` is what makes the run one run.
        let (shared, home, control, _rx, reload) = accept_loop_fixture();
        let mut script = Vec::new();
        for _ in 0..6 {
            script.push(accept_err(libc::EMFILE));
            script.push(accept_ok());
        }
        script.push(accept_err(libc::EBADF));
        let stop = AtomicBool::new(false);

        accept_loop(
            ScriptedListener::new(script),
            AuthPolicy::LocalTrust,
            &shared,
            &control,
            &reload,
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
        let (shared, _home, control, _rx, reload) = accept_loop_fixture();
        let listener = ScriptedListener::new(vec![
            accept_err(libc::EMFILE),
            accept_err(libc::ENFILE),
            accept_err(libc::EBADF),
        ]);
        let stop = AtomicBool::new(false);

        let started = Instant::now();
        accept_loop(
            listener,
            AuthPolicy::LocalTrust,
            &shared,
            &control,
            &reload,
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
        let (shared, home, control, _rx, reload) = accept_loop_fixture();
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
            AuthPolicy::LocalTrust,
            &shared,
            &control,
            &reload,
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
