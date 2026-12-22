//! The `afk top` wire protocol: a versioned, newline-delimited JSON codec, pure (no I/O,
//! no engine coupling), so its mirror types keep the wire contract apart from the engine's
//! types and it is round-trip-tested in one place (ADR-0060). The socket side is
//! `afkd_app::host`, the client `afkd_client::top`.
//!
//! Two phases: the [`Handshake`], tagged on `afkd`, and the streaming [`Frame`], tagged on
//! `type`. Unknown types and tags decode to `Unknown` catch-alls and unknown fields are
//! ignored, so additive growth needs no version bump; a disagreement on [`PROTO_VERSION`]
//! itself is a hard [`ProtoError::VersionSkew`].

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// The protocol version both sides compare; compatibility is equality. Bump only for a
/// breaking change.
pub const PROTO_VERSION: u32 = 1;

/// The most bytes either end buffers for one inbound line, so a newline-less flood cannot
/// exhaust memory: over-cap lines are read in bounded chunks that fail to decode.
pub const MAX_LINE: usize = 64 * 1024;

/// A codec fault, decode-side only: every wire type serializes.
#[derive(Debug, thiserror::Error)]
pub enum ProtoError {
    /// A line was not valid JSON, or did not match the expected wire type.
    #[error("malformed wire message: {0}")]
    Decode(#[from] serde_json::Error),

    /// The peer's protocol version differs from [`PROTO_VERSION`].
    #[error("protocol version skew: this afkd speaks v{ours}, peer speaks v{theirs}")]
    VersionSkew {
        /// The version this process speaks ([`PROTO_VERSION`]).
        ours: u32,
        /// The version the peer announced in its handshake.
        theirs: u32,
    },
}

/// The phase-1 handshake: the client opens with [`Hello`](Handshake::Hello), the server
/// answers `Welcome`, `Reject`, or `Challenge`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "afkd", rename_all = "snake_case")]
pub enum Handshake {
    /// Client → server: the client's version and password, if any.
    Hello {
        /// The protocol version the client speaks.
        proto: u32,
        /// The optional password, omitted from the wire when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password: Option<String>,
        /// Set by a one-shot verb, which reads no dashboard: the daemon then sends it the
        /// `Welcome` and the live frames, with no attach snapshot, host-load seed or backfill.
        /// Omitted from the wire when false, so a dashboard's `Hello` is unchanged.
        #[serde(default, skip_serializing_if = "is_false")]
        oneshot: bool,
    },

    /// Server → client: the handshake was accepted.
    Welcome {
        /// The protocol version the daemon speaks.
        proto: u32,
        /// The daemon's human-readable version (e.g. the crate version).
        daemon: String,
        /// Which authentication mechanism this connection used.
        auth: Auth,
    },

    /// Server → client: the handshake was refused, with the reason.
    Reject {
        /// The protocol version the daemon speaks.
        proto: u32,
        /// Why the connection was refused.
        message: String,
    },

    /// Server → client: the endpoint is password-gated and the `Hello` carried none. A
    /// wrong password still gets the generic `Reject`, so this is no missing-vs-wrong
    /// oracle; it lets a client that dialled first prompt and redial.
    Challenge {
        /// The protocol version the daemon speaks.
        proto: u32,
    },

    /// An unrecognised tag, so a client that does not know it stops with a clear "unexpected
    /// handshake reply" rather than reading a transport fault and spinning in the reconnect loop.
    #[serde(other)]
    Unknown,
}

// Leaves out the `Hello`'s password.
impl std::fmt::Debug for Handshake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Hello { proto, oneshot, .. } => f
                .debug_struct("Hello")
                .field("proto", proto)
                .field("oneshot", oneshot)
                .finish_non_exhaustive(),
            Self::Welcome {
                proto,
                daemon,
                auth,
            } => f
                .debug_struct("Welcome")
                .field("proto", proto)
                .field("daemon", daemon)
                .field("auth", auth)
                .finish(),
            Self::Reject { proto, message } => f
                .debug_struct("Reject")
                .field("proto", proto)
                .field("message", message)
                .finish(),
            Self::Challenge { proto } => f.debug_struct("Challenge").field("proto", proto).finish(),
            Self::Unknown => f.write_str("Unknown"),
        }
    }
}

/// The auth mechanism a connection used, as reported in the [`Welcome`](Handshake::Welcome).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Auth {
    /// No password required (the local socket).
    None,
    /// A shared password gated the connection (TCP).
    Password,
    /// No password, over TCP: the `bind` opted out with `password none`. Distinct from
    /// [`None`](Auth::None) so a client can tell it from the local socket.
    Open,
    /// An unrecognised mechanism from a newer daemon.
    #[serde(other)]
    Unknown,
}

/// A phase-2 streaming frame; an unknown `type` decodes to [`Unknown`](Frame::Unknown).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Frame {
    /// A [`Reporter`](afkd_engine::report::Reporter) call carried outbound.
    Event(Event),
    /// An operator [`ServiceControl`](afkd_engine::control::ServiceControl) intent, inbound.
    Command(Command),
    /// The client's dashboard fold state, inbound, which the daemon stores opaquely and
    /// hands back in the next [`Meta::Snapshot`] so a reconnect keeps its expanded groups.
    View(ViewState),
    /// Handshake-adjacent metadata: the attach snapshot and errors.
    Meta(Meta),
    /// A [`LogSink`](afkd_engine::log::LogSink) line carried outbound.
    Log(Log),
    /// A [`TraceSink`](afkd_engine::trace::TraceSink) event carried outbound. Lossy like
    /// [`Log`](Frame::Log): a full client drops the frame, and its fold reconciles the loss.
    Trace(Trace),
    /// A replayed run-tree event, a TCP attach's backfill: folded without stamping the
    /// card's last activity, and lossless, since a dropped ancestor would orphan every live
    /// child under it.
    Backfill(Trace),
    /// A served `run.log` tail line, the log twin of [`Backfill`](Frame::Backfill): a
    /// separate variant so the seed burst and the live stream stay distinct, drained
    /// losslessly before the first live frame.
    BackfillLog(BackfillLog),
    /// An unrecognised message type, ignored.
    #[serde(other)]
    Unknown,
}

/// An outbound event: the [`Reporter`](afkd_engine::report::Reporter) surface 1:1, not a
/// TUI-shaped vocabulary. The reconcile verdicts ride [`Meta::Reloaded`] instead.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// [`Reporter::service_armed`](afkd_engine::report::Reporter::service_armed).
    ServiceArmed {
        /// The service the event is about.
        service: String,
    },
    /// [`Reporter::service_paused`](afkd_engine::report::Reporter::service_paused).
    ServicePaused {
        /// The service the event is about.
        service: String,
        /// The service's new pause state.
        paused: bool,
    },
    /// [`Reporter::service_stopping`](afkd_engine::report::Reporter::service_stopping).
    ServiceStopping {
        /// The service the event is about.
        service: String,
    },
    /// [`Reporter::queue_waiting`](afkd_engine::report::Reporter::queue_waiting): the run is
    /// parked at a lane's door, until a [`RunStarted`](Event::RunStarted) or
    /// [`ServiceChecking`](Event::ServiceChecking).
    ServiceQueued {
        /// The service the event is about.
        service: String,
        /// The resolved lane it is waiting on.
        queue: String,
    },
    /// [`Reporter::check_started`](afkd_engine::report::Reporter::check_started): a poller's
    /// beat is about to ask its vendor for work. Also closes a preceding
    /// [`ServiceQueued`](Event::ServiceQueued).
    ServiceChecking {
        /// The service the event is about.
        service: String,
    },
    /// [`Reporter::check_finished`](afkd_engine::report::Reporter::check_finished). It may
    /// land after the run it started finished, so its fold is a compare-and-set.
    ServiceCheckDone {
        /// The service the event is about.
        service: String,
    },
    /// [`Reporter::run_started`](afkd_engine::report::Reporter::run_started).
    RunStarted {
        /// The service the event is about.
        service: String,
    },
    /// [`Reporter::step_entered`](afkd_engine::report::Reporter::step_entered).
    StepEntered {
        /// The service the event is about.
        service: String,
        /// The short, render-agnostic step label.
        breadcrumb: String,
    },
    /// [`Reporter::run_queue_waiting`](afkd_engine::report::Reporter::run_queue_waiting): a
    /// run in flight has a `with queue(…)` block waiting for a place on a lane, until a
    /// [`RunQueueEntered`](Event::RunQueueEntered).
    RunQueueWaiting {
        /// The service the event is about.
        service: String,
        /// The resolved lane the block is waiting on.
        queue: String,
    },
    /// [`Reporter::run_queue_entered`](afkd_engine::report::Reporter::run_queue_entered): the
    /// block's wait ended, its place taken or the wait cut by a stop; the run goes on.
    RunQueueEntered {
        /// The service the event is about.
        service: String,
    },
    /// [`Reporter::run_ok`](afkd_engine::report::Reporter::run_ok).
    RunOk {
        /// The service the event is about.
        service: String,
        /// The engine-measured run duration, in milliseconds.
        elapsed_ms: u64,
    },
    /// [`Reporter::run_failed`](afkd_engine::report::Reporter::run_failed).
    RunFailed {
        /// The service the event is about.
        service: String,
        /// The fault's message.
        reason: String,
        /// The engine-measured run duration up to the fault, in milliseconds.
        elapsed_ms: u64,
    },
    /// [`Reporter::agent_finished`](afkd_engine::report::Reporter::agent_finished). Each
    /// usage field is present only when the provider confirmed it.
    AgentFinished {
        /// The service the event is about.
        service: String,
        /// The turn count, when confirmed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turns: Option<u32>,
        /// The total tokens consumed, when confirmed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens: Option<u64>,
        /// The run cost in USD, when confirmed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cost: Option<f64>,
    },
    /// [`Reporter::service_error`](afkd_engine::report::Reporter::service_error).
    ServiceError {
        /// The service the event is about.
        service: String,
        /// The diagnostic message.
        reason: String,
    },
    /// [`Reporter::service_crashed`](afkd_engine::report::Reporter::service_crashed), and
    /// [`service_abandoned`](afkd_engine::report::Reporter::service_abandoned) with
    /// `poisoned: true`, so the fold stays single-pathed.
    ServiceCrashed {
        /// The service the event is about.
        service: String,
        /// The crash / poison message.
        reason: String,
        /// Whether this is a poisoned force-abandon, which the client will not re-arm.
        #[serde(default)]
        poisoned: bool,
    },
    /// [`Reporter::service_next_run`](afkd_engine::report::Reporter::service_next_run): the
    /// live re-anchor of the next-run countdown, re-reported each poller beat so the
    /// client's `Next` does not decay to `0s`. Remaining milliseconds, so it is skew-free.
    ServiceNextRun {
        /// The service the event is about.
        service: String,
        /// The remaining milliseconds to the next run/check, or `None` to clear.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_ms: Option<u64>,
    },
    /// An unrecognised event tag, ignored.
    #[serde(other)]
    Unknown,
}

/// An inbound command: the operator subset of
/// [`ServiceControl`](afkd_engine::control::ServiceControl). `Insert` and `Start`'s recipe
/// stay off the wire, since recipes are minted from the daemon's own config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum Command {
    /// Starts (re-arms) a stopped service.
    Start {
        /// The service to start.
        service: String,
    },
    /// Stops a running service (drains its in-flight run, runs `cleanup`, parks it).
    Stop {
        /// The service to stop.
        service: String,
    },
    /// Restarts a service on its `Stopped` edge.
    Restart {
        /// The service to restart.
        service: String,
    },
    /// Runs an idle service once, now (`afk run`).
    Run {
        /// The service to run.
        service: String,
    },
    /// Force-settles a service wedged in `Stopping`/`Restarting` into a terminal poisoned
    /// state, leaking its thread
    /// ([`ServiceControl::Force`](afkd_engine::control::ServiceControl::Force)). Sent by
    /// `afk stop --abandon`.
    Abandon {
        /// The service to abandon.
        service: String,
    },
    /// Re-reads the daemon's own config and reconciles, as a SIGHUP does. Not a
    /// `ServiceControl`: no config crosses the wire.
    Reload,
    /// Asks for the daemon's status document, answered to the asker as [`Meta::Status`]. A
    /// read-only query, kept out of the control audit.
    Status,
    /// Asks which runs are on the daemon's disk, answered as [`Meta::Runs`].
    Runs {
        /// One service to narrow to, as the operator spells it; `None` lists every one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        service: Option<String>,
    },
    /// Asks whether the daemon's host can still run its own config, answered as
    /// [`Meta::Doctor`]. No field, so a client cannot widen the work. Unlike the other
    /// queries it executes probes, so the daemon refuses it on a `password none`
    /// endpoint, runs one at a time, and bounds it with a deadline.
    Doctor,
    /// Asks whether the config on the daemon's disk still loads, answered as
    /// [`Meta::Validate`]. No field, so the port is no file reader; it spawns nothing, so it
    /// needs no gate.
    Validate,
    /// Sets a queue lane's capacity for this daemon's life (the dashboard's `+`/`-`); the
    /// next reload puts the declared one back. Absolute, never a delta, so two dashboards
    /// do not stack: the daemon clamps and broadcasts [`Meta::QueueCapacity`]. The wire
    /// spells the key `queue_parallelism`, fixed so that changing it would break a peer.
    #[serde(rename = "queue_parallelism")]
    QueueCapacity {
        /// The lane's resolved canonical name, as [`ServiceState::queue`] spells it.
        queue: String,
        /// The wanted capacity, before the daemon's clamp.
        #[serde(rename = "parallelism")]
        capacity: u32,
    },
    /// Drains and exits as a SIGTERM does, a script's `afkd.quit()`. Announced with
    /// [`Meta::Quitting`]; during a quit it changes nothing.
    Quit,
    /// Asks for the daemon's lane table, answered to the asker as [`Meta::Lanes`], so
    /// `afk queue` reads the lanes without the attach snapshot. Answered with
    /// [`Meta::Error`] by a daemon that reports no queue capacities.
    Lanes,
    /// An unrecognised command tag, ignored.
    #[serde(other)]
    Unknown,
}

/// Whether a reload's new config is live, which the `message` alone cannot say: the
/// one-shot `afk reload` exits on it. An older daemon spells no outcome, and the default
/// must not read that silence as success.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReloadOutcome {
    /// The config built and is what the daemon now runs, the no-change path included.
    Applied,
    /// The config did not build, or was refused: the previous one is still active.
    Failed,
    /// No outcome reported. Never success.
    #[default]
    #[serde(other)]
    Unknown,
}

/// Handshake-adjacent metadata: the attach snapshot, broadcasts, and the answers addressed
/// to the single client that asked.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "meta", rename_all = "snake_case")]
pub enum Meta {
    /// The current service set replayed on attach, so a late client renders a full
    /// dashboard at once.
    Snapshot {
        /// The attached daemon's services and their seed state.
        services: Vec<ServiceState>,
        /// How long the daemon has been draining at attach, `None` when it is not (presence
        /// is the drain). A late client seeds `Quitting`, back-dated by this age; measured
        /// on the daemon's clock and applied to the client's.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        quitting_ms: Option<u64>,
        /// The daemon's uptime on its own monotonic clock, so a skewed remote still reads
        /// true. `0` from an older daemon.
        #[serde(default)]
        uptime_ms: u64,
        /// The last [`Frame::View`] any client pushed, so a re-attach restores its fold.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        view: Option<ViewState>,
        /// Every lane the daemon declares, sorted by name, read off its registry at attach.
        /// `None` from an older daemon; `Some` and empty when the daemon declares no lane.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lanes: Option<Vec<LaneState>>,
    },
    /// The daemon crossed its drain edge, broadcast once so every drain reads `Quitting`.
    Quitting,
    /// An operator command the daemon resolved
    /// [`NoOp`](afkd_engine::control::LifecycleOutcome::NoOp), sent only to its issuer: a
    /// dashboard's optimistic edge would otherwise sit mid-transition forever, and a scripted
    /// client could not tell a decline from silence. No verb: the revert keys on the card's
    /// pending edge, and a scripted client has one command outstanding.
    ControlNoOp {
        /// The service the no-op'd command named.
        service: String,
    },
    /// An operator command a quitting daemon
    /// [`Refused`](afkd_engine::control::LifecycleOutcome::Refused), since its service's
    /// quit stage has begun. Sent only to its issuer.
    ControlRefused {
        /// The service the refused command named.
        service: String,
        /// Why, as a sentence to show: `The daemon is shutting down`.
        message: String,
    },
    /// A card is gone, the out-of-band twin of a reload's `dropped`: an orphan reached
    /// `Stopped`. A crashed orphan stays as evidence.
    Dropped {
        /// The service whose card is pulled.
        service: String,
    },
    /// A card is new, the out-of-band twin of a reload's `added`: a pool's mint,
    /// with the full seed rather than the husk a first event would append.
    Spawned {
        /// The minted copy. Boxed so every `Frame` does not pay for the rarest variant;
        /// transparent on the wire.
        service: Box<ServiceState>,
        /// Every card's name in post-mint order, so the copy lands beside its base.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        order: Vec<String>,
    },
    /// The daemon's status document, the answer to [`Command::Status`].
    Status {
        /// The document as `status.json` holds it, compact. Opaque: it has one producer and
        /// one consumer, so a typed mirror would be a third spelling.
        json: String,
        /// The daemon's wall clock (epoch ms) at send, which `render_status` takes as `now`,
        /// so every age is computed in the daemon's clock domain.
        now_ms: u64,
    },
    /// The daemon's run listing, the answer to [`Command::Runs`].
    Runs {
        /// The listing, compact and opaque as `Status`'s is.
        json: String,
        /// The daemon's wall clock at send, `render_runs`'s `now`.
        now_ms: u64,
    },
    /// The daemon's host-readiness report, the answer to [`Command::Doctor`]. No `now_ms`:
    /// a readiness report is present-tense.
    Doctor {
        /// The report, compact and opaque as `Status`'s is.
        json: String,
    },
    /// The daemon's findings card, the answer to [`Command::Validate`]. No `now_ms`: it is
    /// about a file, not a moment.
    Validate {
        /// The card, compact and opaque as `Status`'s is. The card crosses rather than
        /// `ConfigError`, so the lang crate stays serde-free and both transports end at one
        /// renderer.
        json: String,
    },
    /// The daemon host's load, sampled once a second and broadcast for the list view's load
    /// strip. Daemon-side by construction: a client reading its own `/proc` would report
    /// the wrong machine over TCP.
    HostLoad {
        /// Whole-host CPU busy share since the previous sample, `0..=100`.
        cpu_pct: u8,
        /// `MemTotal − MemAvailable`, bytes.
        mem_used: u64,
        /// `MemTotal`, bytes.
        mem_total: u64,
        /// Receive rate summed over the physical interfaces, bytes/second.
        rx_bps: u64,
        /// Transmit rate, same basis.
        tx_bps: u64,
    },
    /// An out-of-band error message the server sends to a client.
    Error {
        /// The error text.
        message: String,
    },
    /// The outcome of a config reload, broadcast so `Ctrl+R` flashes in the footer; the
    /// message is the daemon's narration minus the `afkd: ` prefix. An applied reload also
    /// carries its reconcile verdicts and the post-reload config order, which each consumer
    /// normalizes against.
    Reloaded {
        /// The reload-outcome text to flash.
        message: String,
        /// Whether the new config is live, the one field a script reads. Always spelled; an
        /// older daemon's silence decodes to [`ReloadOutcome::Unknown`], never success.
        #[serde(default)]
        outcome: ReloadOutcome,
        /// The reload-added services, each with the full card seed.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        added: Vec<ServiceState>,
        /// The surviving services whose wire metadata drifted. Consumers apply only the
        /// metadata, so a card's live state is preserved.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        changed: Vec<ServiceState>,
        /// The removed-but-running services, each lighting the 🪦 marker.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        orphaned: Vec<String>,
        /// The returning services that re-adopted their running orphan.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        adopted: Vec<String>,
        /// The changed services still waiting for their run in flight, each lighting the 🕸️
        /// marker: the run ends on its old recipe, then the service restarts on the new one.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        stale: Vec<String>,
        /// The removed-and-not-running services, whose cards are pulled.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        dropped: Vec<String>,
        /// Every service in the post-reload config, in config order, so a reload-added
        /// card lands at its position.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        order: Vec<String>,
    },
    /// A lane's effective capacity after a [`Command::QueueCapacity`] or a reload, clamped,
    /// broadcast to every client so a second dashboard's next `+` starts from the truth.
    #[serde(rename = "queue_parallelism")]
    QueueCapacity {
        /// The lane's resolved canonical name.
        queue: String,
        /// How many runs that lane now admits at once.
        #[serde(rename = "parallelism")]
        capacity: u32,
    },
    /// The daemon's whole lane table, the live twin of the snapshot's `lanes`: sampled on the
    /// host-load tick and broadcast only when it differs from the last one sent. It also
    /// answers [`Command::Lanes`], to the asker alone.
    Lanes {
        /// Every declared lane, sorted by name.
        lanes: Vec<LaneState>,
    },
    /// A one-shot client's operator command named no service the daemon has, answered to its
    /// issuer alone and nothing dispatched. A dashboard connection gets a
    /// [`ControlNoOp`](Meta::ControlNoOp) per card instead.
    UnknownService {
        /// The name the command carried.
        service: String,
    },
    /// A one-shot client's operator command resolved to these live copies, answered to its
    /// issuer ahead of every frame the dispatch causes. The daemon dispatches the command
    /// to each copy, including the ones that were `already` in the asked state.
    ControlTaken {
        /// The operand the command carried.
        service: String,
        /// Each copy the command was dispatched to, in family order.
        copies: Vec<ControlCopy>,
    },
    /// An unrecognised meta tag, ignored.
    #[serde(other)]
    Unknown,
}

impl Meta {
    /// A bare [`Reloaded`](Meta::Reloaded) with only its outcome and message, the shape a
    /// no-change or failed reload broadcasts.
    #[must_use]
    pub fn reloaded(outcome: ReloadOutcome, message: String) -> Self {
        Self::Reloaded {
            message,
            outcome,
            added: Vec::new(),
            changed: Vec::new(),
            orphaned: Vec::new(),
            adopted: Vec::new(),
            dropped: Vec::new(),
            stale: Vec::new(),
            order: Vec::new(),
        }
    }
}

/// The client's dashboard view state on the wire, pushed as [`Frame::View`] and replayed
/// on attach so the fold survives a reconnect. The daemon never interprets it; a name the
/// config dropped is inert. Both vectors come off a `BTreeSet`, so equality is a change test.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewState {
    /// The expanded group paths.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expanded: Vec<String>,
    /// The services whose activity peek is open.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peeked: Vec<String>,
    /// Whether the overview renders the grouped tree rather than the flat list.
    #[serde(default, skip_serializing_if = "is_false")]
    pub grouped: bool,
    /// Whether the overview is lensed to the working or crashed services.
    #[serde(default, skip_serializing_if = "is_false")]
    pub busy_only: bool,
}

/// Skips predicate for [`ViewState`]'s bools, so a default frame is byte-identical to one
/// from a peer that never knew the field.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's `skip_serializing_if` hands its predicate a `&T`"
)]
fn is_false(b: &bool) -> bool {
    !*b
}

/// One live copy a [`Meta::ControlTaken`] names: the state it was in when the command was
/// dispatched, which is what the client reads its verdict against.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlCopy {
    /// The copy's name.
    pub name: String,
    /// Its coarse state label, as [`ServiceState::state`] spells it.
    pub state: String,
    /// Whether it is a poisoned (force-abandoned) crash.
    #[serde(default)]
    pub poisoned: bool,
    /// Whether it is an orphan: removed from the config, still running.
    #[serde(default)]
    pub orphan: bool,
    /// Whether it was already in the state the verb asks for.
    #[serde(default)]
    pub already: bool,
}

/// One declared lane as the daemon's registry holds it: its capacity, and how many places are
/// held and how many takers wait, a `with queue(…)` block's alike.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneState {
    /// The lane's resolved canonical name.
    pub name: String,
    /// How many takers the lane admits at once; `0` is a pause.
    pub capacity: u32,
    /// How many places are held; may exceed `capacity` while a narrowing drains.
    pub held: u32,
    /// How many takers are parked at the door.
    pub waiting: u32,
    /// The capacity the config declares, which `afkd.reset_capacity` restores.
    pub declared: u32,
}

/// One service's seed fields in the attach [`Snapshot`](Meta::Snapshot): everything a card
/// needs without the daemon config. Every field past `state` defaults, so an older daemon's
/// entry still decodes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "a wire frame: each `bool` is a JSON field the top client reads, so an enum \
              would change the wire format"
)]
pub struct ServiceState {
    /// The service's name.
    pub name: String,
    /// The service's current state, an opaque render label.
    pub state: String,
    /// The card's described cadence (`"Every 100ms"`), not the config word.
    #[serde(default)]
    pub trigger_label: String,
    /// The expanded trigger string for the info view.
    #[serde(default)]
    pub trigger_detail: String,
    /// The structured trigger config for the info view, one row per key. Empty for a kind
    /// with no expansion, which falls back to [`trigger_detail`](Self::trigger_detail).
    #[serde(default)]
    pub trigger_fields: Vec<(String, String)>,
    /// Whether the service's steps run in a sandbox.
    #[serde(default)]
    pub confined: bool,
    /// The in-flight run's elapsed milliseconds, `0` when not running, so a late attach
    /// back-dates the run's real start.
    #[serde(default)]
    pub busy_ms: u64,
    /// The service's dashboard group, its namespace; empty at the top level.
    #[serde(default)]
    pub group: String,
    /// The service's `description`, the info page's `About` band, or `""`.
    #[serde(default)]
    pub description: String,
    /// The resolved canonical `queue` lane, or `""`.
    #[serde(default)]
    pub queue: String,
    /// The level the service waits at on its lane (`"High"`), or `""` when the daemon sent
    /// none (a husk entry has no config to read it from).
    #[serde(default)]
    pub queue_priority: String,
    /// The lane's live capacity from the daemon's registry, so a late attach reads a runtime
    /// `+`. `Some(0)` is a lane of capacity zero, not silence. `None` must go out as an
    /// absent key: an older peer decodes it as `u32`, and a `null` would fail the whole line.
    /// The wire spells the key `queue_parallelism`, fixed so that changing it would break a
    /// peer.
    #[serde(
        rename = "queue_parallelism",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub queue_capacity: Option<u32>,
    /// The lane a running run's `with queue(…)` block is waiting on, or `None` while no block
    /// waits; the run's own lane is [`queue`](Self::queue).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_on: Option<String>,
    /// Whether this is a removed-but-running orphan (🪦), durable so a late attach lights it.
    #[serde(default)]
    pub orphan: bool,
    /// Whether this is a stale running service (🕸️): a reload changed its definition while a
    /// run was in flight, and it restarts on the new recipe once that run ends. Durable so a
    /// late attach lights it.
    #[serde(default)]
    pub stale: bool,
    /// The remaining milliseconds to the next run or check, fresh at snapshot time, or
    /// `None` when there is no schedule or the service is stopped or in flight, never a
    /// fabricated `0`. A duration, so the client never imports the daemon's clock skew.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_ms: Option<u64>,
    /// How long ago the service last emitted output from a run (boot-seeded from its run
    /// dirs), or `None` with no run on disk. The only source of the activity column on
    /// either transport; a duration, for the `next_ms` reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_activity_ms: Option<u64>,
    /// How long the service has been in its current [`state`](Self::state), so a fresh
    /// attach reads the true dwell; `None` falls back to the attach instant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_ms: Option<u64>,
    /// Whether the trigger is a poller rather than a scheduler. Render-unused since the `~`
    /// sigil went; carried for a possible future view.
    #[serde(default)]
    pub is_poller: bool,
    /// The service's cumulative tokens across the daemon's session, so a late attach seeds
    /// the header and info usage from the real totals.
    #[serde(default)]
    pub tokens: u64,
    /// The cumulative run cost in USD, the `$` twin of [`tokens`](Self::tokens).
    #[serde(default)]
    pub cost: f64,
    /// The cumulative agent turn count, the twin of [`tokens`](Self::tokens).
    #[serde(default)]
    pub turns: u64,
    /// Whether the service is poisoned (force-abandoned), durable so a reconnect keeps
    /// `[s]`/`[r]` refused. Cleared on the reclaim edge once the abandoned thread joins.
    #[serde(default)]
    pub poisoned: bool,
    /// Whether the service has failed a run since it last armed, durable so a late attach
    /// wears the troubled mark. Cleared on the re-arm. A crash is not counted: the badge
    /// already reads as trouble.
    #[serde(default)]
    pub faulted_since_arm: bool,
    /// The completed runs on record, both verdicts: boot-seeded from the run dirs and
    /// extended live, so a fresh attach reads real stats. A counter, never an average.
    #[serde(default)]
    pub runs_total: u64,
    /// How many of [`runs_total`](Self::runs_total) faulted.
    #[serde(default)]
    pub run_failures_total: u64,
    /// The cumulative wall time of every run, failed included: the info view's
    /// `Total run time`, not the in-flight [`busy_ms`](Self::busy_ms).
    #[serde(default)]
    pub run_time_total_ms: u64,
    /// The cumulative wall time of the successful runs only, the `Avg run time` numerator,
    /// so a failed run does not drag "how long a run usually takes".
    #[serde(default)]
    pub ok_run_time_total_ms: u64,
}

/// Which standard stream a [`Log`] line came from: the engine's `LogStream`, mirrored so
/// the codec stays engine-decoupled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogStream {
    /// The child's standard output.
    Stdout,
    /// The child's standard error (also the supervisor's fault diagnostics).
    Stderr,
    /// An unrecognised stream from a newer daemon.
    #[serde(other)]
    Unknown,
}

/// One log line crossing the wire: the owning service, the stream, and the
/// `[name]`-prefixed line. Un-sanitized: stripping is the client's render concern, so a
/// third-party client must sanitize it itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Log {
    /// The service whose output this line is.
    pub service: String,
    /// Which standard stream the line came from.
    pub stream: LogStream,
    /// The captured, `[name]`-prefixed line text, trailing newline trimmed.
    pub line: String,
    /// The run-tree node that emitted the line, or `None` outside any node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<u64>,
}

/// One served `run.log` tail line, the log twin of [`Trace`] in [`Frame::Backfill`]. Unlike
/// live [`Log`], the line is the already-sanitized ring text, byte-identical to a local
/// backfill's, which is what lets the content-keyed seam match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackfillLog {
    /// The service whose run tail this line belongs to.
    pub service: String,
    /// The line's persisted civil stamp (the `run.log` `StampingSink` prefix).
    pub stamp: TraceStamp,
    /// The already-sanitized ring text.
    pub line: String,
    /// Whether the service is mid-run, so the client arms the ring's seam from the tail.
    pub busy: bool,
    /// Whether this is the service's last tail line, on which the client arms the seam.
    pub last: bool,
}

/// One trace event crossing the wire, tagged with its service: the engine's event is
/// serviceless, since a [`TraceHandle`](afkd_engine::trace::TraceHandle) is bound to one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Trace {
    /// The service whose run tree this event belongs to.
    pub service: String,
    /// The node open/close event itself.
    pub event: TraceEvent,
}

/// A proto-local mirror of the engine's [`TraceEvent`](afkd_engine::trace::TraceEvent),
/// tagged on the `op` key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum TraceEvent {
    /// A node was opened — its step began.
    Opened {
        /// The node's identity and pre-run facts.
        node: TraceNode,
        /// The local civil time the node opened.
        at: TraceStamp,
    },
    /// A node was closed — its step ended, with its terminal outcome and usage.
    Closed {
        /// The id of the node that closed (matching a prior [`Opened`](TraceEvent::Opened)).
        id: u64,
        /// The node's terminal status.
        status: NodeStatus,
        /// The engine-measured span the node took, in milliseconds.
        elapsed_ms: u64,
        /// The node's output size, omitted from the wire when unmeasured/meaningless.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        out: Option<OutSize>,
        /// The subtree's agent cost in USD, omitted when none was observed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cost: Option<f64>,
        /// The subtree's confirmed agent turn count, omitted when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turns: Option<u32>,
        /// The subtree's confirmed agent token total, omitted when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens: Option<u64>,
    },
    /// An open node's label changed mid-step (a `times` loop's pass counter). An older
    /// client ignores it and keeps a stale count, not a broken fold.
    Relabeled {
        /// The id of the open node being relabelled.
        id: u64,
        /// The node's new headline label.
        label: String,
    },
    /// An unrecognised `op`, ignored.
    #[serde(other)]
    Unknown,
}

/// One node in a run tree, a proto-local mirror of the engine's
/// [`TraceNode`](afkd_engine::trace::TraceNode).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceNode {
    /// The node's per-service monotonic id.
    pub id: u64,
    /// The id of the enclosing node, or `None` for a run's root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<u64>,
    /// Which kind of step this node represents.
    pub kind: NodeKind,
    /// The node's headline label.
    pub label: String,
    /// A secondary detail shown after the label; empty when there is nothing extra.
    #[serde(default)]
    pub detail: String,
}

/// The vendor-blind kind of a trace node, a mirror of the engine's
/// [`NodeKind`](afkd_engine::trace::NodeKind).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    /// A `run_workflow` step.
    Workflow,
    /// A `run_agent` step.
    Agent,
    /// A `run_cmd` step.
    Cmd,
    /// A provider tool call (reserved for the vendor-side projection).
    Tool,
    /// An `in_sandbox` scope.
    Sandbox,
    /// An `in_worktree` scope.
    Worktree,
    /// A `with queue(…)` block holding its place on a lane.
    Queue,
    /// A `with queue(…)` block's wait for a place on a lane.
    QueueWait,
    /// A `with unqueue(…)` block, which gives back the run's place on a lane.
    Unqueue,
    /// An `if` guard decision.
    Guard,
    /// An `in_parallel` block.
    Parallel,
    /// A `times` (repeat) loop.
    Repeat,
    /// A `sleep` step.
    Sleep,
    /// A filesystem verb.
    Fs,
    /// An afkd control verb.
    Lifecycle,
    /// A request a `net` call sends.
    Http,
    /// A call out of the run's own process: a `git.*` call, or a plugin's action or
    /// withable.
    Call,
    /// An unrecognised kind, ignored.
    #[serde(other)]
    Unknown,
}

/// A node's terminal status, a mirror of the engine's
/// [`NodeStatus`](afkd_engine::trace::NodeStatus).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeStatus {
    /// The step succeeded.
    Ok,
    /// The step faulted.
    Failed,
    /// A guard evaluated false, so its body did not run.
    Skipped,
    /// afkd killed the step's child.
    Killed,
    /// The node is still open (no close observed yet).
    Running,
    /// An unrecognised status, ignored.
    #[serde(other)]
    Unknown,
}

/// The size of a node's output, a mirror of the engine's
/// [`OutSize`](afkd_engine::trace::OutSize). `Lines` is a struct variant here so the
/// internal tag, and with it `#[serde(other)]`, is legal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "out", rename_all = "snake_case")]
pub enum OutSize {
    /// A line count (a `run_cmd`/`Tool` result body; stdout and stderr summed).
    Lines {
        /// The line count.
        n: u64,
    },
    /// A byte count.
    Bytes {
        /// The byte count.
        n: u64,
    },
    /// An edit's `+added −removed` line delta.
    Diff {
        /// Lines added.
        added: u64,
        /// Lines removed.
        removed: u64,
    },
    /// An unrecognised output kind, ignored.
    #[serde(other)]
    Unknown,
}

/// A civil-time stamp, a serializable mirror of the engine's
/// [`StampTime`](afkd_engine::logclock::StampTime).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceStamp {
    /// The civil year.
    pub year: i32,
    /// The civil month (1–12).
    pub month: u8,
    /// The civil day of month (1–31).
    pub day: u8,
    /// The hour (0–23).
    pub hour: u8,
    /// The minute (0–59).
    pub minute: u8,
    /// The second (0–59).
    pub second: u8,
    /// The millisecond (0–999).
    pub millis: u16,
}

/// Encodes a wire message as one compact JSON line, without the trailing `\n`.
pub fn to_line<T: Serialize>(msg: &T) -> String {
    // `to_string` escapes interior newlines and fails only for a non-string map key, unreachable
    // here.
    serde_json::to_string(msg).unwrap_or_else(|e| {
        unreachable!("wire message failed to serialize: {e}");
    })
}

/// Decodes one JSONL line into a wire message.
///
/// # Errors
///
/// Returns [`ProtoError::Decode`] when `line` is not JSON or not a `T`.
pub fn from_line<T: DeserializeOwned>(line: &str) -> Result<T, ProtoError> {
    Ok(serde_json::from_str(line)?)
}

/// The version-skew rule both sides apply: `Ok` iff the peer speaks exactly
/// [`PROTO_VERSION`].
///
/// # Errors
///
/// Returns [`ProtoError::VersionSkew`] when the peer speaks another version.
pub fn check_proto(theirs: u32) -> Result<(), ProtoError> {
    if theirs == PROTO_VERSION {
        Ok(())
    } else {
        Err(ProtoError::VersionSkew {
            ours: PROTO_VERSION,
            theirs,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hello_debug_leaves_out_its_password() {
        let hello = Handshake::Hello {
            proto: PROTO_VERSION,
            password: Some("hunter2-Ünïcode-🔑".into()),
            oneshot: true,
        };
        let printed = format!("{hello:?}");
        assert!(printed.starts_with("Hello { proto: "), "{printed}");
        assert!(printed.contains("oneshot: true"), "{printed}");
        assert!(!printed.contains("hunter2"), "{printed}");
    }

    #[test]
    fn every_variant_spells_its_frozen_tag_and_round_trips() {
        // Every `Event` and `Command` variant, and the `Meta` frames below: each spells its
        // own frozen tag and fields, so the sibling-field shape (`type` + the inner tag +
        // payload) cannot drift under the nested internal tagging. A peer that does not know
        // a tag decodes it to its enum's catch-all and ignores it (the rows of
        // `every_unknown_spelling_decodes_to_its_catch_all`), so adding one does not move
        // `PROTO_VERSION`. The payloads exercise packaged and dotted names, a namespaced pool
        // copy, a wide CJK group, and a status document that is JSON *inside* JSON, so the
        // escaping is not cosmetic.
        let lane = "ops.媒体-gpu";
        let service = "ops.媒体-nightly";
        let busy = "lunchbox.デプロイ";
        let reason = "exit status 1\nstderr: 権限がありません — /srv/デプロイ/run.sh";
        let bare: ServiceState =
            from_line(r#"{"name":"媒体.ingest.1","state":"starting"}"#).unwrap();
        let minted = ServiceState {
            trigger_label: "Kanban".to_owned(),
            trigger_detail: "poll 30s".to_owned(),
            group: "媒体".to_owned(),
            is_poller: true,
            ..bare
        };
        let document = r#"{"pid":8123,"config_path":"/h/.config/afkd/afkd.conf","started_ms":1756900000000,"updated_ms":1756908000000,"exited_ms":null,"exit_reason":null,"services":[{"name":"lunchbox.develop","state":"busy","runs":12,"failures":0,"errors":0,"breadcrumb":"claim card · München","last_error":null,"last_run":null,"tokens":184320,"turns":9,"cost":4.02,"busy_ms":2463000,"run_started_ms":1756907000000},{"name":"noodles.discuss","state":"idle","runs":3,"failures":1,"errors":0,"breadcrumb":null,"last_error":"run_cmd `sh -c \"echo \\\"boom\\\"\"` failed","last_run":{"at_ms":1756907992000,"outcome":"ok","duration_ms":372000},"tokens":0,"turns":0,"cost":0.92,"busy_ms":372000,"run_started_ms":null}]}"#;
        let reloaded = "config reloaded (1 change(s) applied)";
        let spawned = r#"{"type":"meta","meta":"spawned","service":{"name":"媒体.ingest.1","state":"starting","trigger_label":"Kanban","trigger_detail":"poll 30s","trigger_fields":[],"confined":false,"busy_ms":0,"group":"媒体","description":"","queue":"","queue_priority":"","orphan":false,"stale":false,"is_poller":true,"tokens":0,"cost":0.0,"turns":0,"poisoned":false,"faulted_since_arm":false,"runs_total":0,"run_failures_total":0,"run_time_total_ms":0,"ok_run_time_total_ms":0},"order":["媒体.ingest","媒体.ingest.1","zulu"]}"#;
        for (label, frame, pinned) in [
            (
                "the drain announcement",
                Frame::Meta(Meta::Quitting),
                r#"{"type":"meta","meta":"quitting"}"#.to_owned(),
            ),
            (
                "the losing branch of an optimistic edge",
                Frame::Meta(Meta::ControlNoOp {
                    service: "lunchbox.develop".into(),
                }),
                r#"{"type":"meta","meta":"control_no_op","service":"lunchbox.develop"}"#.into(),
            ),
            (
                "a quitting daemon's per-service refusal",
                Frame::Meta(Meta::ControlRefused {
                    service: "afkd.develop.1".into(),
                    message: "The daemon is shutting down".into(),
                }),
                r#"{"type":"meta","meta":"control_refused","service":"afkd.develop.1","message":"The daemon is shutting down"}"#.into(),
            ),
            (
                "the out-of-band card drop",
                Frame::Meta(Meta::Dropped {
                    service: "older.chore".into(),
                }),
                r#"{"type":"meta","meta":"dropped","service":"older.chore"}"#.into(),
            ),
            (
                "the out-of-band card mint, its seed and the spliced order",
                Frame::Meta(Meta::Spawned {
                    service: Box::new(minted),
                    order: vec!["媒体.ingest".into(), "媒体.ingest.1".into(), "zulu".into()],
                }),
                spawned.into(),
            ),
            (
                "the daemon's error",
                Frame::Meta(Meta::Error {
                    message: "no such service".into(),
                }),
                r#"{"type":"meta","meta":"error","message":"no such service"}"#.into(),
            ),
            // A bare reload carries no verdicts, but it spells its `outcome`: the only thing
            // telling an applied one from a failed one on the wire at all.
            (
                "a bare applied reload",
                Frame::Meta(Meta::reloaded(ReloadOutcome::Applied, reloaded.into())),
                format!(r#"{{"type":"meta","meta":"reloaded","message":"{reloaded}","outcome":"applied"}}"#),
            ),
            (
                "its failed twin, apart on exactly one key",
                Frame::Meta(Meta::reloaded(ReloadOutcome::Failed, reloaded.into())),
                format!(r#"{{"type":"meta","meta":"reloaded","message":"{reloaded}","outcome":"failed"}}"#),
            ),
            // The daemon-level verb is global: no `service`, no config payload.
            (
                "the reload verb",
                Frame::Command(Command::Reload),
                r#"{"type":"command","command":"reload"}"#.into(),
            ),
            (
                "the quit verb",
                Frame::Command(Command::Quit),
                r#"{"type":"command","command":"quit"}"#.into(),
            ),
            // It names no service because it asks about the whole daemon.
            (
                "the status query",
                Frame::Command(Command::Status),
                r#"{"type":"command","command":"status"}"#.into(),
            ),
            (
                "the status answer, the document nested byte for byte",
                Frame::Meta(Meta::Status {
                    json: document.into(),
                    now_ms: 1_756_908_000_000,
                }),
                format!(
                    r#"{{"type":"meta","meta":"status","json":{},"now_ms":1756908000000}}"#,
                    serde_json::to_string(document).unwrap()
                ),
            ),
            // The `+`/`-` pair: an absolute target out, the lane's effective capacity back.
            // The variant and its field say capacity; the frozen bytes still say
            // `queue_parallelism` and `parallelism`, both ways.
            (
                "the lane verb",
                Frame::Command(Command::QueueCapacity {
                    queue: lane.into(),
                    capacity: 3,
                }),
                format!(r#"{{"type":"command","command":"queue_parallelism","queue":"{lane}","parallelism":3}}"#),
            ),
            (
                "the lane answer",
                Frame::Meta(Meta::QueueCapacity {
                    queue: lane.into(),
                    capacity: 1,
                }),
                format!(r#"{{"type":"meta","meta":"queue_parallelism","queue":"{lane}","parallelism":1}}"#),
            ),
            // The whole lane table: a lane held past a narrowing with a block waiting, and a
            // paused one, each count on its own key.
            (
                "the lanes table",
                Frame::Meta(Meta::Lanes {
                    lanes: vec![
                        LaneState {
                            name: lane.into(),
                            capacity: 1,
                            held: 2,
                            waiting: 1,
                            declared: 3,
                        },
                        LaneState {
                            name: "paused".into(),
                            capacity: 0,
                            held: 0,
                            waiting: 0,
                            declared: 2,
                        },
                    ],
                }),
                format!(r#"{{"type":"meta","meta":"lanes","lanes":[{{"name":"{lane}","capacity":1,"held":2,"waiting":1,"declared":3}},{{"name":"paused","capacity":0,"held":0,"waiting":0,"declared":2}}]}}"#),
            ),
            (
                "the lanes query",
                Frame::Command(Command::Lanes),
                r#"{"type":"command","command":"lanes"}"#.into(),
            ),
            (
                "a one-shot's unknown name",
                Frame::Meta(Meta::UnknownService {
                    service: service.into(),
                }),
                format!(r#"{{"type":"meta","meta":"unknown_service","service":"{service}"}}"#),
            ),
            // A base name with two copies, one already stopped and one a poisoned orphan:
            // each flag on its own key, the false ones spelled too.
            (
                "a one-shot's taken command",
                Frame::Meta(Meta::ControlTaken {
                    service: service.into(),
                    copies: vec![
                        ControlCopy {
                            name: format!("{service}.0"),
                            state: "stopped".into(),
                            poisoned: false,
                            orphan: false,
                            already: true,
                        },
                        ControlCopy {
                            name: format!("{service}.1"),
                            state: "crashed".into(),
                            poisoned: true,
                            orphan: true,
                            already: false,
                        },
                    ],
                }),
                format!(r#"{{"type":"meta","meta":"control_taken","service":"{service}","copies":[{{"name":"{service}.0","state":"stopped","poisoned":false,"orphan":false,"already":true}},{{"name":"{service}.1","state":"crashed","poisoned":true,"orphan":true,"already":false}}]}}"#),
            ),
            // A reading no test machine could produce — a saturated CPU on a 7 TiB box moving
            // GiB/s — so each field is pinned to its own key by value.
            (
                "the host-load telemetry",
                Frame::Meta(Meta::HostLoad {
                    cpu_pct: 100,
                    mem_used: 7 * 1024 * 1024 * 1024 * 1024,
                    mem_total: 8 * 1024 * 1024 * 1024 * 1024,
                    rx_bps: 3 * 1024 * 1024 * 1024,
                    tx_bps: 0,
                }),
                r#"{"type":"meta","meta":"host_load","cpu_pct":100,"mem_used":7696581394432,"mem_total":8796093022208,"rx_bps":3221225472,"tx_bps":0}"#.into(),
            ),
            // ADR-0083 §3: the `abandon` verb is `stop --abandon`, and `run` starts a service.
            (
                "the abandon verb",
                Frame::Command(Command::Abandon {
                    service: service.into(),
                }),
                format!(r#"{{"type":"command","command":"abandon","service":"{service}"}}"#),
            ),
            (
                "the run verb",
                Frame::Command(Command::Run {
                    service: service.into(),
                }),
                format!(r#"{{"type":"command","command":"run","service":"{service}"}}"#),
            ),
            (
                "a run's start",
                Frame::Event(Event::RunStarted {
                    service: busy.into(),
                }),
                format!(r#"{{"type":"event","event":"run_started","service":"{busy}"}}"#),
            ),
            (
                "a run's failure",
                Frame::Event(Event::RunFailed {
                    service: busy.into(),
                    reason: reason.into(),
                    elapsed_ms: 987,
                }),
                format!(
                    r#"{{"type":"event","event":"run_failed","service":"{busy}","reason":{},"elapsed_ms":987}}"#,
                    serde_json::to_string(reason).unwrap()
                ),
            ),
            (
                "the next run",
                Frame::Event(Event::ServiceNextRun {
                    service: busy.into(),
                    next_ms: Some(59_000),
                }),
                format!(r#"{{"type":"event","event":"service_next_run","service":"{busy}","next_ms":59000}}"#),
            ),
            (
                "a run's block waiting on a lane",
                Frame::Event(Event::RunQueueWaiting {
                    service: busy.into(),
                    queue: lane.into(),
                }),
                format!(r#"{{"type":"event","event":"run_queue_waiting","service":"{busy}","queue":"{lane}"}}"#),
            ),
            (
                "the block's place taken",
                Frame::Event(Event::RunQueueEntered {
                    service: busy.into(),
                }),
                format!(r#"{{"type":"event","event":"run_queue_entered","service":"{busy}"}}"#),
            ),
            (
                "an armed service",
                Frame::Event(Event::ServiceArmed {
                    service: busy.into(),
                }),
                format!(r#"{{"type":"event","event":"service_armed","service":"{busy}"}}"#),
            ),
            (
                "a paused service",
                Frame::Event(Event::ServicePaused {
                    service: busy.into(),
                    paused: true,
                }),
                format!(r#"{{"type":"event","event":"service_paused","service":"{busy}","paused":true}}"#),
            ),
            (
                "a stopping service",
                Frame::Event(Event::ServiceStopping {
                    service: busy.into(),
                }),
                format!(r#"{{"type":"event","event":"service_stopping","service":"{busy}"}}"#),
            ),
            // The wait for a lane, then the check window a claim-bearing beat brackets its
            // vendor call with, whose open is also that wait's close.
            (
                "a wait for a lane",
                Frame::Event(Event::ServiceQueued {
                    service: busy.into(),
                    queue: lane.into(),
                }),
                format!(r#"{{"type":"event","event":"service_queued","service":"{busy}","queue":"{lane}"}}"#),
            ),
            (
                "a check's start",
                Frame::Event(Event::ServiceChecking {
                    service: busy.into(),
                }),
                format!(r#"{{"type":"event","event":"service_checking","service":"{busy}"}}"#),
            ),
            (
                "a check's end",
                Frame::Event(Event::ServiceCheckDone {
                    service: busy.into(),
                }),
                format!(r#"{{"type":"event","event":"service_check_done","service":"{busy}"}}"#),
            ),
            (
                "a step entered",
                Frame::Event(Event::StepEntered {
                    service: busy.into(),
                    breadcrumb: "in_worktree".into(),
                }),
                format!(r#"{{"type":"event","event":"step_entered","service":"{busy}","breadcrumb":"in_worktree"}}"#),
            ),
            (
                "a run's success",
                Frame::Event(Event::RunOk {
                    service: busy.into(),
                    elapsed_ms: 29,
                }),
                format!(r#"{{"type":"event","event":"run_ok","service":"{busy}","elapsed_ms":29}}"#),
            ),
            (
                "an agent's confirmed usage",
                Frame::Event(Event::AgentFinished {
                    service: busy.into(),
                    turns: Some(3),
                    tokens: Some(20_078),
                    cost: Some(0.05),
                }),
                format!(r#"{{"type":"event","event":"agent_finished","service":"{busy}","turns":3,"tokens":20078,"cost":0.05}}"#),
            ),
            (
                "an agent with no confirmed usage, every optional key omitted",
                Frame::Event(Event::AgentFinished {
                    service: busy.into(),
                    turns: None,
                    tokens: None,
                    cost: None,
                }),
                format!(r#"{{"type":"event","event":"agent_finished","service":"{busy}"}}"#),
            ),
            (
                "a service's error",
                Frame::Event(Event::ServiceError {
                    service: busy.into(),
                    reason: "board unreachable".into(),
                }),
                format!(r#"{{"type":"event","event":"service_error","service":"{busy}","reason":"board unreachable"}}"#),
            ),
            (
                "a crash",
                Frame::Event(Event::ServiceCrashed {
                    service: busy.into(),
                    reason: "on_start faulted".into(),
                    poisoned: false,
                }),
                format!(r#"{{"type":"event","event":"service_crashed","service":"{busy}","reason":"on_start faulted","poisoned":false}}"#),
            ),
            // The force-abandon rides the same event.
            (
                "a poisoned force-abandon",
                Frame::Event(Event::ServiceCrashed {
                    service: busy.into(),
                    reason: "force-stopped".into(),
                    poisoned: true,
                }),
                format!(r#"{{"type":"event","event":"service_crashed","service":"{busy}","reason":"force-stopped","poisoned":true}}"#),
            ),
            (
                "the next run cleared",
                Frame::Event(Event::ServiceNextRun {
                    service: busy.into(),
                    next_ms: None,
                }),
                format!(r#"{{"type":"event","event":"service_next_run","service":"{busy}"}}"#),
            ),
            (
                "the start verb",
                Frame::Command(Command::Start {
                    service: service.into(),
                }),
                format!(r#"{{"type":"command","command":"start","service":"{service}"}}"#),
            ),
            (
                "the stop verb",
                Frame::Command(Command::Stop {
                    service: service.into(),
                }),
                format!(r#"{{"type":"command","command":"stop","service":"{service}"}}"#),
            ),
            (
                "the restart verb",
                Frame::Command(Command::Restart {
                    service: service.into(),
                }),
                format!(r#"{{"type":"command","command":"restart","service":"{service}"}}"#),
            ),
            (
                "the runs query for every service",
                Frame::Command(Command::Runs { service: None }),
                r#"{"type":"command","command":"runs"}"#.into(),
            ),
            (
                "the runs query for one service",
                Frame::Command(Command::Runs {
                    service: Some(service.into()),
                }),
                format!(r#"{{"type":"command","command":"runs","service":"{service}"}}"#),
            ),
            (
                "the doctor query",
                Frame::Command(Command::Doctor),
                r#"{"type":"command","command":"doctor"}"#.into(),
            ),
            (
                "the validate query",
                Frame::Command(Command::Validate),
                r#"{"type":"command","command":"validate"}"#.into(),
            ),
        ] {
            let wire = to_line(&frame);
            assert_eq!(wire, pinned, "{label}");
            assert_eq!(from_line::<Frame>(&wire).unwrap(), frame, "{label}");
        }
        // The block's two node kinds spell their own tags, so an older peer degrades them
        // alone, and a run's mid-run wait rides the snapshot only while it waits.
        for (kind, tag) in [
            (NodeKind::Queue, r#""queue""#),
            (NodeKind::QueueWait, r#""queue_wait""#),
            (NodeKind::Unqueue, r#""unqueue""#),
            (NodeKind::Call, r#""call""#),
        ] {
            let wire = serde_json::to_string(&kind).unwrap();
            assert_eq!(wire, tag);
            assert_eq!(serde_json::from_str::<NodeKind>(&wire).unwrap(), kind);
        }
        let idle: ServiceState = from_line(r#"{"name":"媒体.ingest.1","state":"busy"}"#).unwrap();
        let waiting = ServiceState {
            state: "queued".into(),
            waiting_on: Some(lane.into()),
            ..idle.clone()
        };
        let wire = to_line(&waiting);
        assert!(
            wire.contains(&format!(r#""waiting_on":"{lane}""#)),
            "{wire}"
        );
        assert_eq!(from_line::<ServiceState>(&wire).unwrap(), waiting);
        assert!(!to_line(&idle).contains("waiting_on"));
        assert_eq!(
            PROTO_VERSION, 1,
            "an additive frame never bumps the version"
        );
    }

    #[test]
    fn handshake_frames_round_trip_with_pinned_spellings() {
        // Hello without a password omits the field.
        let hello = to_line(&Handshake::Hello {
            proto: PROTO_VERSION,
            password: None,
            oneshot: false,
        });
        assert_eq!(hello, r#"{"afkd":"hello","proto":1}"#);
        // Hello with a password carries it.
        let hello_pw = Handshake::Hello {
            proto: PROTO_VERSION,
            password: Some("hunter2".into()),
            oneshot: false,
        };
        assert_eq!(
            from_line::<Handshake>(&to_line(&hello_pw)).unwrap(),
            hello_pw
        );
        // A one-shot's Hello spells the flag, and a Hello without the key decodes it false.
        let oneshot = Handshake::Hello {
            proto: PROTO_VERSION,
            password: None,
            oneshot: true,
        };
        assert_eq!(
            to_line(&oneshot),
            r#"{"afkd":"hello","proto":1,"oneshot":true}"#
        );
        assert_eq!(from_line::<Handshake>(&to_line(&oneshot)).unwrap(), oneshot);
        assert_eq!(
            from_line::<Handshake>(r#"{"afkd":"hello","proto":1,"password":"x"}"#).unwrap(),
            Handshake::Hello {
                proto: 1,
                password: Some("x".into()),
                oneshot: false,
            },
            "a Hello from a peer that never knew the flag is a dashboard's"
        );
        // Welcome pins the `daemon`/`auth` spellings for each Auth.
        let welcome = to_line(&Handshake::Welcome {
            proto: PROTO_VERSION,
            daemon: "0.1.0".into(),
            auth: Auth::None,
        });
        assert_eq!(
            welcome,
            r#"{"afkd":"welcome","proto":1,"daemon":"0.1.0","auth":"none"}"#
        );
        for auth in [Auth::None, Auth::Password, Auth::Open] {
            let w = Handshake::Welcome {
                proto: PROTO_VERSION,
                daemon: "0.1.0".into(),
                auth,
            };
            assert_eq!(from_line::<Handshake>(&to_line(&w)).unwrap(), w);
        }
        // Reject carries the clear-message refusal frame.
        let reject = Handshake::Reject {
            proto: PROTO_VERSION,
            message: "version skew".into(),
        };
        let line = to_line(&reject);
        assert!(line.contains(r#""afkd":"reject""#));
        assert_eq!(from_line::<Handshake>(&line).unwrap(), reject);
        // The `auth: open` spelling is pinned: it is what tells a client an
        // unauthenticated TCP attach from the local UDS one (ADR-0060 §6).
        assert_eq!(
            to_line(&Handshake::Welcome {
                proto: PROTO_VERSION,
                daemon: "0.1.0".into(),
                auth: Auth::Open,
            }),
            r#"{"afkd":"welcome","proto":1,"daemon":"0.1.0","auth":"open"}"#
        );
        // The auth challenge (§3's reserved shape, ADR-0060 §6) carries only the proto.
        let challenge = Handshake::Challenge {
            proto: PROTO_VERSION,
        };
        assert_eq!(to_line(&challenge), r#"{"afkd":"challenge","proto":1}"#);
        assert_eq!(
            from_line::<Handshake>(&to_line(&challenge)).unwrap(),
            challenge
        );
    }

    #[test]
    fn a_reloads_optional_members_are_omitted_when_empty_and_default_when_absent() {
        // Every verdict list is `#[serde(default, skip_serializing_if)]`: a
        // reload carrying none never spells the key (so a peer that does not know the key
        // sees a shape it understands), a line missing the key decodes to empty
        // (the additive rule, both directions), and present members cross whole.
        let seed = |name: &str, state: &str, group: &str| ServiceState {
            trigger_label: "Every 1h".into(),
            trigger_detail: "interval · every 1h".into(),
            confined: true,
            group: group.into(),
            ..from_line(&format!(r#"{{"name":"{name}","state":"{state}"}}"#)).unwrap()
        };
        let mut rich = Meta::reloaded(
            ReloadOutcome::Applied,
            "config reloaded (3 change(s) applied)".into(),
        );
        if let Meta::Reloaded {
            added,
            changed,
            orphaned,
            adopted,
            dropped,
            ..
        } = &mut rich
        {
            *added = vec![seed("web", "starting", "web.conf")];
            *changed = vec![seed("api", "armed", "new")];
            *orphaned = vec!["worker".into()];
            *adopted = vec!["cron".into()];
            *dropped = vec!["ghost".into()];
        }
        let rich = Frame::Meta(rich);
        let line = to_line(&rich);
        for key in ["added", "changed", "orphaned", "adopted", "dropped"] {
            assert!(line.contains(&format!(r#""{key}":["#)), "{key}: {line}");
        }
        assert_eq!(from_line::<Frame>(&line).unwrap(), rich);

        let quiet = Frame::Meta(Meta::reloaded(
            ReloadOutcome::Applied,
            "Config reloaded (no changes)".into(),
        ));
        let line = to_line(&quiet);
        assert_eq!(
            line,
            r#"{"type":"meta","meta":"reloaded","message":"Config reloaded (no changes)","outcome":"applied"}"#,
            "an empty member is never serialized"
        );
        // The same line is what a daemon that does not know the members sends.
        assert_eq!(from_line::<Frame>(&line).unwrap(), quiet);
    }

    #[test]
    fn a_reload_frame_without_an_outcome_decodes_as_unknown() {
        // The **older-daemon** direction of the outcome field (§3 skew). A daemon that does not
        // know the field spells no `outcome` key at all, so `#[serde(default)]` decides what that
        // silence means — and it must not mean success, or a scripted `afk reload` would exit 0
        // against a daemon that never told it anything. The line below is one such daemon's
        // applied reload, verdict vectors and all.
        let old = r#"{"type":"meta","meta":"reloaded","message":"Config reloaded: 1 added (parked), 1 orphaned","added":[],"orphaned":["older.chore"],"order":["grp.b","München.清理"]}"#;
        let Frame::Meta(Meta::Reloaded {
            outcome,
            message,
            orphaned,
            order,
            ..
        }) = from_line::<Frame>(old).unwrap()
        else {
            panic!("an outcome-less reload line must still decode as a reload frame");
        };
        assert_eq!(
            outcome,
            ReloadOutcome::Unknown,
            "a missing outcome is never read as `Applied`"
        );
        assert_eq!(
            ReloadOutcome::default(),
            ReloadOutcome::Unknown,
            "…pinned at the source, since `#[serde(default)]` is what reaches for it"
        );
        // Every other field survives intact: the skew answer costs the operator nothing an
        // older daemon actually sent, including a non-ASCII service name in the order.
        assert_eq!(message, "Config reloaded: 1 added (parked), 1 orphaned");
        assert_eq!(orphaned, vec!["older.chore".to_owned()]);
        assert_eq!(order, vec!["grp.b".to_owned(), "München.清理".to_owned()]);
        // An unrecognised value from a *newer* daemon lands there too, rather than faulting
        // the whole frame — the `#[serde(other)]` half of the same rule.
        assert!(matches!(
            from_line::<Frame>(
                r#"{"type":"meta","meta":"reloaded","message":"m","outcome":"deferred"}"#
            )
            .unwrap(),
            Frame::Meta(Meta::Reloaded {
                outcome: ReloadOutcome::Unknown,
                ..
            })
        ));
        // Pinned where the reason for it lives: the field is additive in both directions, so
        // the wire version does not move (ADR-0060 §3).
        assert_eq!(PROTO_VERSION, 1);
    }

    #[test]
    fn a_lanes_capacity_is_optional_on_the_wire() {
        // The field's three shapes, pinned in both directions — this is where
        // `snapshot_wire_shape_is_pinned` above stops carrying the key, because a lane-less
        // service omits it entirely.
        //
        // `None` must serialize as an **absent key**, not as `null`: an absent key is
        // byte-for-byte what a daemon that does not know the field sends, so a peer that
        // decodes the key as a `u32` reads `0` and lives, where a `null`
        // would fail that decode and take the whole `ServiceState` line with it. The
        // assertion is therefore *textual* — the substring must not appear at all — since
        // that is the only shape of assertion a `null` cannot pass.
        let state = |queue: &str, capacity: Option<u32>| ServiceState {
            name: "encode".into(),
            state: "queued".into(),
            trigger_label: "Every 30s".into(),
            trigger_detail: "interval · every 30s".into(),
            trigger_fields: Vec::new(),
            confined: false,
            busy_ms: 0,
            group: String::new(),
            description: String::new(),
            queue: queue.into(),
            queue_priority: "High".into(),
            queue_capacity: capacity,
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
        let lane = "ops.媒体-gpu";

        let absent = to_line(&state(lane, None));
        assert!(
            !absent.contains("queue_parallelism"),
            "`None` must go out as an absent key, not a `null`: {absent}"
        );
        // A capacity — including **zero**, which is a capacity and not silence (ADR-0079 §2h) —
        // spells the plain number a `u32` spells, under the key's frozen wire spelling.
        for (capacity, pinned) in [
            (Some(0), r#""queue_parallelism":0"#),
            (Some(3), r#""queue_parallelism":3"#),
            (
                Some(afkd_lang::MAX_QUEUE_CAPACITY as u32),
                r#""queue_parallelism":32"#,
            ),
        ] {
            let wire = to_line(&state(lane, capacity));
            assert!(wire.contains(pinned), "{capacity:?} spelled as {wire}");
            assert_eq!(
                from_line::<ServiceState>(&wire).unwrap(),
                state(lane, capacity)
            );
        }

        // And back the other way, off hand-written lines rather than a round trip, because
        // the decode is what an *older* daemon's snapshot actually meets: a missing key is
        // `None`, an explicit `0` is `Some(0)`, and the two are told apart.
        let decode = |line: &str| {
            from_line::<ServiceState>(line)
                .unwrap_or_else(|e| panic!("{line} did not decode: {e}"))
                .queue_capacity
        };
        let keyless = r#"{"name":"encode","state":"queued","queue":"ops.媒体-gpu"}"#;
        let zero =
            r#"{"name":"encode","state":"queued","queue":"ops.媒体-gpu","queue_parallelism":0}"#;
        assert_eq!(
            decode(keyless),
            None,
            "an omitted key is the daemon's silence"
        );
        assert_eq!(
            decode(zero),
            Some(0),
            "an explicit `0` is a capacity of zero"
        );
        assert_ne!(
            decode(keyless),
            decode(zero),
            "silence and a zero-wide lane must not collapse onto one value"
        );

        // Additive in both directions, so the wire version stands still (ADR-0060 §3) — the
        // rule every `skip_serializing_if` field in this file already rides.
        assert_eq!(PROTO_VERSION, 1);
    }

    #[test]
    fn snapshot_wire_shape_is_pinned() {
        // The on-wire spelling of a full `ServiceState`-bearing snapshot is locked
        // exactly, so the seed field names — which a client seeds its dashboard from —
        // cannot drift. The four run-history counters are spelled apart from the in-flight
        // `busy_ms` beside them, so no reader can confuse a cumulative with the current
        // run's elapsed. A lane-less service still spells `"queue":""` and
        // `"queue_priority":""`, as an undescribed one spells `"description":""` (the
        // `group` posture: no `skip_serializing_if`): spelling the key rather than
        // omitting it is what keeps `#[serde(default)]` purely additive, so `PROTO_VERSION`
        // stands still (ADR-0060 §3). The level sits directly after the lane it qualifies.
        // The lane's **capacity**, the next run, the idle-since, the state age and the drain
        // age take the opposite posture: `None` is an omitted key, which is exactly the
        // "the daemon sent none" shape each reader degrades on. So does the lane table, which
        // spells an empty table `[]`: a daemon that declares no lane, not one that sent none.
        let service = ServiceState {
            name: "web".into(),
            state: "busy".into(),
            trigger_label: "Every 30s".into(),
            trigger_detail: "interval · every 30s".into(),
            trigger_fields: vec![("every".into(), "30s".into())],
            confined: true,
            busy_ms: 4200,
            group: "web.conf".into(),
            description: String::new(),
            queue: String::new(),
            queue_priority: String::new(),
            queue_capacity: None,
            waiting_on: None,
            orphan: true,
            stale: false,
            next_ms: None,
            last_activity_ms: None,
            state_ms: None,
            is_poller: false,
            tokens: 20_078,
            cost: 0.05,
            turns: 3,
            poisoned: false,
            faulted_since_arm: false,
            runs_total: 41,
            run_failures_total: 3,
            run_time_total_ms: 9_512_000,
            ok_run_time_total_ms: 8_930_000,
        };
        let line = to_line(&Frame::Meta(Meta::Snapshot {
            services: vec![service.clone()],
            quitting_ms: None,
            uptime_ms: 3_600_000,
            view: None,
            lanes: None,
        }));
        assert_eq!(
            line,
            r#"{"type":"meta","meta":"snapshot","services":[{"name":"web","state":"busy","trigger_label":"Every 30s","trigger_detail":"interval · every 30s","trigger_fields":[["every","30s"]],"confined":true,"busy_ms":4200,"group":"web.conf","description":"","queue":"","queue_priority":"","orphan":true,"stale":false,"is_poller":false,"tokens":20078,"cost":0.05,"turns":3,"poisoned":false,"faulted_since_arm":false,"runs_total":41,"run_failures_total":3,"run_time_total_ms":9512000,"ok_run_time_total_ms":8930000}],"uptime_ms":3600000}"#
        );
        // The daemon uptime crosses the wire as a **duration** (`uptime_ms`), never a
        // wall-clock start timestamp — so a client can never subtract a daemon wall-time from
        // its own wall-time (the load-bearing no-cross-clock rule).
        assert!(
            !line.contains("started_ms") && !line.contains("started_at"),
            "no wall-clock start timestamp crosses the wire; got {line}"
        );

        // Every optional present, as milliseconds: an armed countdown (ADR-0070 §2), the
        // idle-since, a long drain's state age, 1h53m in `stopping`, and the drain as an
        // **age**, which the client back-dates its `Quitting` stamp by. A poisoned entry
        // round-trips `true` (the reconnect re-seed path), and so does a failed run's
        // troubled mark.
        let present = Frame::Meta(Meta::Snapshot {
            services: vec![ServiceState {
                state: "stopping".into(),
                next_ms: Some(3_600_000),
                last_activity_ms: Some(300_000),
                state_ms: Some(6_780_000),
                poisoned: true,
                faulted_since_arm: true,
                ..service
            }],
            quitting_ms: Some(11_045),
            uptime_ms: 43_620_000,
            view: None,
            lanes: Some(vec![LaneState {
                name: "重い.heavy".into(),
                capacity: 1,
                held: 1,
                waiting: 1,
                declared: 2,
            }]),
        });
        let line = to_line(&present);
        assert!(
            line.contains(r#""stale":false,"next_ms":3600000,"last_activity_ms":300000,"state_ms":6780000,"is_poller":false"#),
            "{line}"
        );
        assert!(
            line.contains(r#""poisoned":true,"faulted_since_arm":true"#),
            "{line}"
        );
        assert!(
            line.ends_with(r#""quitting_ms":11045,"uptime_ms":43620000,"lanes":[{"name":"重い.heavy","capacity":1,"held":1,"waiting":1,"declared":2}]}"#),
            "{line}"
        );
        assert_eq!(from_line::<Frame>(&line).unwrap(), present);
        let declares_none = Frame::Meta(Meta::Snapshot {
            services: Vec::new(),
            quitting_ms: None,
            uptime_ms: 0,
            view: None,
            lanes: Some(Vec::new()),
        });
        let line = to_line(&declares_none);
        assert!(line.ends_with(r#""uptime_ms":0,"lanes":[]}"#), "{line}");
        assert_eq!(from_line::<Frame>(&line).unwrap(), declares_none);
    }

    #[test]
    fn a_view_frame_and_a_snapshots_view_round_trip_both_skew_ways() {
        // The fold state's wire shape (ADR-0066), over the names a real board
        // carries: a multi-word group name, a unicode/emoji one, a long one, and service
        // names with the same shapes — none of which the codec may mangle.
        let view = ViewState {
            expanded: vec![
                "infra".into(),
                "infra_db_replicas".into(),
                "研究 · агенты 🧪".into(),
                "a-very-long-group-path-that-an-operator-actually-typed_with_three_levels".into(),
            ],
            peeked: vec![
                "noodles_dev".into(),
                "研究 · агенты 🧪.wörker".into(),
                "top-level-service".into(),
            ],
            grouped: true,
            busy_only: true,
        };
        // (a) The inbound push survives the codec whole.
        let frame = Frame::View(view.clone());
        let line = to_line(&frame);
        assert!(
            line.contains(r#""type":"view""#),
            "the push is tagged `view`; got {line}"
        );
        assert_eq!(from_line::<Frame>(&line).unwrap(), frame);

        // (b) …and so does the snapshot's replay of it.
        let snapshot = Frame::Meta(Meta::Snapshot {
            services: Vec::new(),
            quitting_ms: None,
            uptime_ms: 0,
            view: Some(view.clone()),
            lanes: None,
        });
        let line = to_line(&snapshot);
        assert_eq!(from_line::<Frame>(&line).unwrap(), snapshot);

        // (c) The older-daemon decode direction: a snapshot with no `view` key decodes to
        // `None`, which leaves the client at its boot default — the flat board (ADR-0066).
        let older = r#"{"type":"meta","meta":"snapshot","services":[{"name":"web","state":"armed"}],"uptime_ms":0}"#;
        let Frame::Meta(Meta::Snapshot { view, .. }) = from_line::<Frame>(older).unwrap() else {
            panic!("expected a snapshot frame");
        };
        assert_eq!(view, None, "no `view` key ⇒ no daemon-held fold state");
        // The *default* board costs no bytes. An empty blob is not spelled on the wire at
        // all (both vecs skip when empty, and a flat board skips `grouped`, an unlensed one
        // `busy_only`), so a daemon holding a default flat board sends the same short line an
        // older one does.
        let empty = to_line(&Frame::View(ViewState::default()));
        assert_eq!(
            empty, r#"{"type":"view"}"#,
            "the default board is spelled with no view keys at all"
        );
        assert!(
            !empty.contains("expanded"),
            "an empty fold state carries no keys"
        );
        assert!(
            !empty.contains("grouped"),
            "and a flat board is silent about the view"
        );
        assert!(
            !empty.contains("busy_only"),
            "and an unlensed board is silent about the lens"
        );
        let folded = to_line(&Frame::View(ViewState {
            expanded: vec!["infra".into()],
            ..ViewState::default()
        }));
        assert!(
            !folded.contains("grouped"),
            "a flat board with folds is still silent about the view"
        );
        assert!(
            !folded.contains("busy_only"),
            "an unlensed board with folds is still silent about the lens: a lens-off client's \
             frame is byte-identical to a peer's that never knew the field"
        );
        // …and the lens *on* does reach the wire, so a reconnect can restore it.
        assert!(
            to_line(&Frame::View(ViewState {
                busy_only: true,
                ..ViewState::default()
            }))
            .contains(r#""busy_only":true"#),
            "a lensed board spells the lens"
        );

        // (c2) The other half — the "peer that never knew the field" case, pointing the
        // other way: a blob with no view key decodes to `grouped: false`, i.e. the flat board.
        assert_eq!(
            from_line::<Frame>(r#"{"type":"view","expanded":["infra"]}"#).unwrap(),
            Frame::View(ViewState {
                expanded: vec!["infra".into()],
                peeked: Vec::new(),
                grouped: false,
                busy_only: false,
            }),
            "no view key ⇒ the restored board is flat and unlensed"
        );
        // …and a blob spelling a `flat` key, which `ViewState` does not have, decodes to that
        // same flat board: `ViewState` carries no `deny_unknown_fields`, so the unknown key is
        // ignored rather than faulting the frame. No compat shim (ADR-0069) — the spelling
        // simply has no meaning.
        assert_eq!(
            from_line::<Frame>(r#"{"type":"view","expanded":["infra"],"flat":true}"#).unwrap(),
            Frame::View(ViewState {
                expanded: vec!["infra".into()],
                peeked: Vec::new(),
                grouped: false,
                busy_only: false,
            }),
            "the retired `flat` key is an unknown field, not a view choice"
        );

        // (d) The older-*daemon* skew for the push itself: a `type` a peer does not know
        // decodes to `Unknown` and is ignored, never faulting the frame — which is exactly
        // what a peer that does not know the `view` type does with the `view` line above (no
        // version bump).
        assert_eq!(
            from_line::<Frame>(r#"{"type":"fold","expanded":["infra"]}"#).unwrap(),
            Frame::Unknown
        );
    }

    #[test]
    fn snapshot_from_an_older_daemon_defaults_the_new_fields() {
        // A bare `{name,state}` service entry from an older daemon still decodes; the
        // seed fields default (empty strings, an empty `trigger_fields` vec so the info view
        // degrades to the flat trigger line, `false`, `busy_ms` `0`, `group` `""`,
        // `orphan` `false`, the troubled mark `faulted_since_arm` `false` so the card reads
        // clean, the cumulative usage `tokens`/`cost`/`turns` and the run-history
        // counters `runs_total`/`run_failures_total`/`run_time_total_ms`/`ok_run_time_total_ms`
        // all `0` — a client then falls back to its own session fold and the info view's
        // `Avg run time`/`Stats` read `n/a`, degraded but not broken) — the additive
        // `#[serde(default)]` forward-compat rule, missing-field direction. A snapshot line
        // with no top-level `uptime_ms` likewise
        // decodes `0`, so the header falls back to the attach instant (no crash), and one with
        // no `lanes` decodes `None`, which the queue reads report as no table — the same
        // additive discipline, no `PROTO_VERSION` bump.
        let line =
            r#"{"type":"meta","meta":"snapshot","services":[{"name":"web","state":"armed"}]}"#;
        assert_eq!(
            from_line::<Frame>(line).unwrap(),
            Frame::Meta(Meta::Snapshot {
                services: vec![ServiceState {
                    name: "web".into(),
                    state: "armed".into(),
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
                }],
                quitting_ms: None,
                uptime_ms: 0,
                view: None,
                lanes: None,
            })
        );

        // The skew shape for a missing level: a daemon that knows **lanes**
        // but not **levels** sends `queue` and no `queue_priority`. It decodes to `""`, which
        // is the info view's "render the bare lane" key — the degraded row, not a fault and
        // not an invented `normal`.
        let line = r#"{"type":"meta","meta":"snapshot","services":[{"name":"web","state":"queued","queue":"ops.heavy"}]}"#;
        let Frame::Meta(Meta::Snapshot { services, .. }) = from_line::<Frame>(line).unwrap() else {
            panic!("not a snapshot: {line}");
        };
        assert_eq!(services[0].queue, "ops.heavy");
        assert_eq!(
            services[0].queue_priority, "",
            "a lane without a level decodes to the empty level"
        );
        assert_eq!(
            services[0].queue_capacity, None,
            "a lane without a capacity decodes to `None` — the info view's \"render the \
             bare lane\" key, never an invented 1 and never a `Some(0)`"
        );

        // The live carrier of the poison bit is `#[serde(default)]` like the snapshot's
        // (asserted `false` above): a `ServiceCrashed` with no `poisoned` key decodes to a
        // plain, re-armable `false`.
        assert_eq!(
            from_line::<Frame>(
                r#"{"type":"event","event":"service_crashed","service":"web","reason":"boom"}"#
            )
            .unwrap(),
            Frame::Event(Event::ServiceCrashed {
                service: "web".into(),
                reason: "boom".into(),
                poisoned: false,
            })
        );

        // …and the field is *additive*, which is the whole licence for decoding an older
        // line at all: the protocol version does not move for it (ADR-0060 §3).
        assert_eq!(
            PROTO_VERSION, 1,
            "an additive `#[serde(default)]` field never bumps the protocol version"
        );
    }

    #[test]
    fn check_proto_accepts_the_match_and_rejects_skew() {
        assert!(check_proto(PROTO_VERSION).is_ok());
        let err = check_proto(PROTO_VERSION + 1).unwrap_err();
        let shown = err.to_string();
        // The message names both versions (§3 "refuse with a clear message").
        assert!(shown.contains(&format!("v{PROTO_VERSION}")));
        assert!(shown.contains(&format!("v{}", PROTO_VERSION + 1)));
    }

    #[test]
    fn every_unknown_spelling_decodes_to_its_catch_all() {
        // The §3 skew rule: whatever a newer peer adds — a field, a `type`, a tag, an enum
        // spelling — decodes to the catch-all its enum owns and is ignored, rather than
        // faulting the line (and with it the connection). A spelling no variant has is just
        // one more tag nobody knows (ADR-0083 §3, no alias per ADR-0069).
        let stamp =
            r#"{"year":2026,"month":7,"day":14,"hour":9,"minute":30,"second":15,"millis":250}"#;
        let trace = |event: TraceEvent| {
            Frame::Trace(Trace {
                service: "svc".into(),
                event,
            })
        };
        let closed = |status, out| {
            trace(TraceEvent::Closed {
                id: 1,
                status,
                elapsed_ms: 1,
                out,
                cost: None,
                turns: None,
                tokens: None,
            })
        };
        let mut rows: Vec<(&str, String, Frame)> = vec![
            (
                "an unknown field on a known event",
                r#"{"type":"event","event":"run_ok","service":"x","elapsed_ms":29,"future":true}"#.into(),
                Frame::Event(Event::RunOk {
                    service: "x".into(),
                    elapsed_ms: 29,
                }),
            ),
            (
                "an unknown type",
                r#"{"type":"quux","whatever":1}"#.into(),
                Frame::Unknown,
            ),
            (
                "an unknown event",
                r#"{"type":"event","event":"future_thing","service":"x"}"#.into(),
                Frame::Event(Event::Unknown),
            ),
            (
                "an unknown meta, its payload nested",
                r#"{"type":"meta","meta":"future_meta","service":{"name":"媒体.ingest.1","state":"starting"},"order":["zulu"]}"#.into(),
                Frame::Meta(Meta::Unknown),
            ),
            (
                "an unknown command",
                r#"{"type":"command","command":"nuke","service":"x"}"#.into(),
                Frame::Command(Command::Unknown),
            ),
            (
                "an unknown field on a control copy, and a copy with only a name and state",
                r#"{"type":"meta","meta":"control_taken","service":"x","copies":[{"name":"x.0","state":"busy","future":1},{"name":"x.1","state":"armed","already":true}]}"#.into(),
                Frame::Meta(Meta::ControlTaken {
                    service: "x".into(),
                    copies: vec![
                        ControlCopy {
                            name: "x.0".into(),
                            state: "busy".into(),
                            ..ControlCopy::default()
                        },
                        ControlCopy {
                            name: "x.1".into(),
                            state: "armed".into(),
                            already: true,
                            ..ControlCopy::default()
                        },
                    ],
                }),
            ),
            (
                "an unknown field on an unknown-service answer",
                r#"{"type":"meta","meta":"unknown_service","service":"x","future":true}"#.into(),
                Frame::Meta(Meta::UnknownService {
                    service: "x".into(),
                }),
            ),
            (
                "an unknown log stream",
                r#"{"type":"log","service":"a","stream":"trace","line":"x"}"#.into(),
                Frame::Log(Log {
                    service: "a".into(),
                    stream: LogStream::Unknown,
                    line: "x".into(),
                    node: None,
                }),
            ),
            (
                "an unknown trace op",
                r#"{"type":"trace","service":"svc","event":{"op":"future"}}"#.into(),
                trace(TraceEvent::Unknown),
            ),
            (
                "an unknown node kind",
                format!(
                    r#"{{"type":"trace","service":"svc","event":{{"op":"opened","node":{{"id":1,"kind":"future","label":"x"}},"at":{stamp}}}}}"#
                ),
                trace(TraceEvent::Opened {
                    node: TraceNode {
                        id: 1,
                        parent: None,
                        kind: NodeKind::Unknown,
                        label: "x".into(),
                        detail: String::new(),
                    },
                    at: trace_stamp(),
                }),
            ),
            (
                "an unknown status and out tag",
                r#"{"type":"trace","service":"svc","event":{"op":"closed","id":1,"status":"future","elapsed_ms":1,"out":{"out":"future","n":9}}}"#.into(),
                closed(NodeStatus::Unknown, Some(OutSize::Unknown)),
            ),
            (
                "an unknown field on a trace event",
                r#"{"type":"trace","service":"svc","event":{"op":"closed","id":1,"status":"ok","elapsed_ms":1,"future":true}}"#.into(),
                closed(NodeStatus::Ok, None),
            ),
        ];
        for retired in ["fire", "force"] {
            rows.push((
                retired,
                format!(r#"{{"type":"command","command":"{retired}","service":"web"}}"#),
                Frame::Command(Command::Unknown),
            ));
        }
        for retired in [
            "fire_started",
            "fire_ok",
            "fire_failed",
            "service_next_fire",
        ] {
            rows.push((
                retired,
                format!(
                    r#"{{"type":"event","event":"{retired}","service":"lunchbox.デプロイ","elapsed_ms":1234,"reason":"boom","next_ms":59000}}"#
                ),
                Frame::Event(Event::Unknown),
            ));
        }
        for (label, line, want) in rows {
            assert_eq!(from_line::<Frame>(&line).unwrap(), want, "{label}");
        }

        // The handshake family too: an unknown `afkd` tag is what lets a client that does not
        // know it stop with "unexpected handshake reply" instead of spinning in the reconnect
        // loop, and an unknown `auth` still decodes the whole `Welcome`.
        for (label, line, want) in [
            (
                "an unknown handshake",
                r#"{"afkd":"biometric_challenge","proto":1,"nonce":"abc"}"#,
                Handshake::Unknown,
            ),
            (
                "an unknown auth",
                r#"{"afkd":"welcome","proto":1,"daemon":"0.1.0","auth":"biometric"}"#,
                Handshake::Welcome {
                    proto: 1,
                    daemon: "0.1.0".into(),
                    auth: Auth::Unknown,
                },
            ),
        ] {
            assert_eq!(from_line::<Handshake>(line).unwrap(), want, "{label}");
        }
        // A missing tag is still a read fault — the catch-all covers unknown tags, not
        // malformed frames.
        assert!(from_line::<Handshake>(r#"{"proto":1}"#).is_err());
    }

    #[test]
    fn every_frame_with_a_newline_in_a_string_stays_one_line() {
        // A payload string carrying a literal newline is serde-escaped, so the JSONL
        // one-line-per-message invariant holds, and it round-trips back to the newline.
        for (frame, escaped) in [
            (
                Frame::Event(Event::RunFailed {
                    service: "x".into(),
                    reason: "line one\nline two".into(),
                    elapsed_ms: 5,
                }),
                r"line one\nline two",
            ),
            (
                Frame::Log(Log {
                    service: "a".into(),
                    stream: LogStream::Stderr,
                    line: "line one\nline two".into(),
                    node: None,
                }),
                r"line one\nline two",
            ),
            (
                Frame::Trace(Trace {
                    service: "svc".into(),
                    event: TraceEvent::Opened {
                        node: TraceNode {
                            id: 1,
                            parent: None,
                            kind: NodeKind::Cmd,
                            label: "echo one\ntwo".into(),
                            detail: "a\nb".into(),
                        },
                        at: trace_stamp(),
                    },
                }),
                r"echo one\ntwo",
            ),
        ] {
            let line = to_line(&frame);
            assert!(!line.contains('\n'), "line has interior newline: {line}");
            assert!(line.contains(escaped), "{line}");
            assert_eq!(from_line::<Frame>(&line).unwrap(), frame);
        }
    }

    #[test]
    fn log_wire_shape_is_pinned() {
        // The on-wire spelling of a log frame is locked to the ADR §1 example exactly: the
        // `type` tag, the flattened struct fields in `service`/`stream`/`line` order, the
        // `stream` lowercase (the engine's structured stream label). The ADR-0068 `node`
        // tag rides only when set: a `None` node spells no key, so the pinned line is also
        // what an older peer that never knew the field sends, and it decodes to `None`.
        let text = "> workflow coder - step 2/4 implement";
        for (stream, node, pinned) in [
            (
                LogStream::Stdout,
                None,
                r#"{"type":"log","service":"deploy_stage","stream":"stdout","line":"> workflow coder - step 2/4 implement"}"#,
            ),
            (
                LogStream::Stderr,
                Some(7),
                r#"{"type":"log","service":"deploy_stage","stream":"stderr","line":"> workflow coder - step 2/4 implement","node":7}"#,
            ),
        ] {
            let frame = Frame::Log(Log {
                service: "deploy_stage".into(),
                stream,
                line: text.into(),
                node,
            });
            assert_eq!(to_line(&frame), pinned);
            assert_eq!(from_line::<Frame>(pinned).unwrap(), frame);
        }
    }

    // --- Trace family (the fifth `type`, ADR-0068) --------------------------------

    /// A fixed civil stamp for the trace tests.
    fn trace_stamp() -> TraceStamp {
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

    #[test]
    fn trace_wire_shape_is_pinned() {
        // Lock the exact on-wire spelling of each trace event, so the `type`/`op`/`out` tag
        // keys and every field name cannot drift under the nested internal tagging, and each
        // line round-trips. A root node drops its `parent` key, and a bare `Closed` drops
        // every optional — the skip-if-none forward-compat rule. A relabel carrying a quote,
        // a tab and wide chars must stay one line, so the escaping is not cosmetic.
        let trace = |event: TraceEvent| {
            Frame::Trace(Trace {
                service: "svc".into(),
                event,
            })
        };
        let opened = |id, parent, kind| {
            trace(TraceEvent::Opened {
                node: TraceNode {
                    id,
                    parent,
                    kind,
                    label: "true".into(),
                    detail: "note".into(),
                },
                at: trace_stamp(),
            })
        };
        let closed = |status, out, usage: bool| {
            trace(TraceEvent::Closed {
                id: 2,
                status,
                elapsed_ms: 128,
                out,
                cost: usage.then_some(0.05),
                turns: usage.then_some(3),
                tokens: usage.then_some(2048),
            })
        };
        let at = r#""at":{"year":2026,"month":7,"day":14,"hour":9,"minute":30,"second":15,"millis":250}"#;
        for (frame, pinned) in [
            (
                opened(2, Some(1), NodeKind::Cmd),
                format!(
                    r#"{{"type":"trace","service":"svc","event":{{"op":"opened","node":{{"id":2,"parent":1,"kind":"cmd","label":"true","detail":"note"}},{at}}}}}"#
                ),
            ),
            (
                opened(1, None, NodeKind::Workflow),
                format!(
                    r#"{{"type":"trace","service":"svc","event":{{"op":"opened","node":{{"id":1,"kind":"workflow","label":"true","detail":"note"}},{at}}}}}"#
                ),
            ),
            (
                closed(NodeStatus::Ok, Some(OutSize::Lines { n: 5 }), true),
                r#"{"type":"trace","service":"svc","event":{"op":"closed","id":2,"status":"ok","elapsed_ms":128,"out":{"out":"lines","n":5},"cost":0.05,"turns":3,"tokens":2048}}"#.into(),
            ),
            (
                closed(NodeStatus::Failed, Some(OutSize::Bytes { n: 4096 }), false),
                r#"{"type":"trace","service":"svc","event":{"op":"closed","id":2,"status":"failed","elapsed_ms":128,"out":{"out":"bytes","n":4096}}}"#.into(),
            ),
            (
                closed(
                    NodeStatus::Ok,
                    Some(OutSize::Diff {
                        added: 7,
                        removed: 2,
                    }),
                    false,
                ),
                r#"{"type":"trace","service":"svc","event":{"op":"closed","id":2,"status":"ok","elapsed_ms":128,"out":{"out":"diff","added":7,"removed":2}}}"#.into(),
            ),
            (
                closed(NodeStatus::Ok, None, false),
                r#"{"type":"trace","service":"svc","event":{"op":"closed","id":2,"status":"ok","elapsed_ms":128}}"#.into(),
            ),
            (
                trace(TraceEvent::Relabeled {
                    id: 2,
                    label: "times 2/3 \"\u{90e8}\u{7f72}\"\tstep".into(),
                }),
                r#"{"type":"trace","service":"svc","event":{"op":"relabeled","id":2,"label":"times 2/3 \"部署\"\tstep"}}"#.into(),
            ),
        ] {
            assert_eq!(to_line(&frame), pinned);
            assert_eq!(from_line::<Frame>(&pinned).unwrap(), frame);
        }
    }
}
