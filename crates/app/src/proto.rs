//! The `afkd top` wire protocol: a versioned, newline-delimited JSON codec for
//! the client/server split (ADR-0060 §3).
//!
//! This is the **pure codec** half of the split — serde types plus `to_line` /
//! `from_line` and the version-skew rule, with **no I/O and no engine coupling**.
//! The socket listener, the broadcasting reporter and the live conversions to/from
//! [`Reporter`](afkd_engine::report::Reporter) /
//! [`ServiceControl`](afkd_engine::control::ServiceControl) live in [`crate::host`];
//! the client that consumes these frames lives in [`crate::top`]; the `bind`/`top`
//! config blocks live in `afkd-lang`. Keeping every one of them out of *this*
//! module is what lets the engine stay serializer-free (ADR-0059) and keeps the wire
//! contract round-trip-tested in one place.
//!
//! The protocol has **two phases**, so this module has two frame families:
//!
//! - **Handshake** ([`Handshake`]) — phase 1, tagged on the `afkd` key
//!   (`{"afkd":"hello",…}` / `{"afkd":"welcome",…}` / `{"afkd":"reject",…}`),
//!   carrying the single-integer [`PROTO_VERSION`] both sides compare (§3).
//! - **Streaming** ([`Frame`]) — phase 2, tagged on the `type` key, taxonomised
//!   into `event` (a [`Reporter`](afkd_engine::report::Reporter) call, **1:1** —
//!   not a TUI-shaped vocabulary), `command` (the operator subset of
//!   [`ServiceControl`](afkd_engine::control::ServiceControl)), `meta` (the attach
//!   snapshot and errors), and `log` (a [`LogSink`](afkd_engine::log::LogSink)
//!   line, **1:1** with that third engine seam — ADR-0063).
//!
//! **Forward compatibility** (§3 skew rule) is built in: unknown message *types*
//! and unknown *event*/*command* tags decode to `Unknown` catch-alls
//! (`#[serde(other)]`), and unknown *fields* on a known message are ignored (we
//! never set `deny_unknown_fields`). A newer daemon can add fields an older
//! `top` doesn't know without breaking it, and vice-versa. Version *skew* proper
//! — a disagreement on the integer itself — is a hard [`ProtoError::VersionSkew`]
//! (§3 "refuse with a clear message"), never silent partial behaviour.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// The single authoritative protocol version integer exchanged in the handshake
/// (ADR-0060 §3). Compatibility is **equality**: a client and daemon that
/// disagree refuse via [`check_proto`]. Bump this only for a breaking change;
/// additive growth (new fields, new message types) is forward-compatible and
/// needs no bump.
pub(crate) const PROTO_VERSION: u32 = 1;

/// The most bytes either end buffers for a single inbound JSONL frame before it stops
/// growing the read buffer. A peer that sends a huge line with no newline would otherwise
/// make `BufReader::read_line` buffer unboundedly — a memory-exhaustion DoS. Both ends cap
/// their reads at this via `reader.by_ref().take(MAX_LINE)`: an over-cap line is read in
/// `MAX_LINE`-bounded chunks that each fail to decode and are skipped, never buffered
/// whole. Mirrors the webhook seam's `MAX_BODY` cap (64 KiB): no legitimate handshake,
/// command, or event frame comes anywhere near it.
pub(crate) const MAX_LINE: usize = 64 * 1024;

/// A codec fault. `to_line` cannot produce one (every wire type is plainly
/// serializable), so it returns `String` directly; these arise only on the
/// decode / version-check side.
#[derive(Debug, thiserror::Error)]
pub enum ProtoError {
    /// A line was not valid JSON, or did not match the expected wire type.
    #[error("malformed wire message: {0}")]
    Decode(#[from] serde_json::Error),

    /// The peer's protocol version differs from [`PROTO_VERSION`]; the handshake
    /// integer is authoritative and compatibility is equality (§3), so this is a
    /// hard refusal with both versions named.
    #[error("protocol version skew: this afkd speaks v{ours}, peer speaks v{theirs}")]
    VersionSkew {
        /// The version this process speaks ([`PROTO_VERSION`]).
        ours: u32,
        /// The version the peer announced in its handshake.
        theirs: u32,
    },
}

// --- Handshake family (phase 1, `afkd`-tagged) --------------------------------

/// The phase-1 handshake, internally tagged on the `afkd` key (§3). The client
/// opens with [`Hello`](Handshake::Hello); the server answers
/// [`Welcome`](Handshake::Welcome), [`Reject`](Handshake::Reject), or — for a
/// password-less `Hello` on a gated endpoint — [`Challenge`](Handshake::Challenge).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "afkd", rename_all = "snake_case")]
pub(crate) enum Handshake {
    /// Client → server: "I speak `proto`, here is my password (if any)". The
    /// password is present only when the client supplies one (§6); the codec
    /// merely carries it — the constant-time comparison against the configured
    /// secret is the server's (`host::ct_eq`, driven by `AuthPolicy::Password`).
    Hello {
        /// The protocol version the client speaks.
        proto: u32,
        /// The optional password, omitted from the wire when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password: Option<String>,
    },

    /// Server → client: the handshake was accepted. Carries the daemon's version
    /// string and which auth mechanism gated the connection (§3 welcome frame).
    Welcome {
        /// The protocol version the daemon speaks.
        proto: u32,
        /// The daemon's human-readable version (e.g. the crate version).
        daemon: String,
        /// Which authentication mechanism this connection used.
        auth: Auth,
    },

    /// Server → client: the handshake was refused (version skew or a failed auth
    /// check), with a clear human-readable reason so a mismatch never degrades to
    /// silent partial behaviour (§3).
    Reject {
        /// The protocol version the daemon speaks.
        proto: u32,
        /// Why the connection was refused.
        message: String,
    },

    /// Server → client: this endpoint is password-gated and your `Hello` carried
    /// **no** password — the auth challenge §3 reserved. Sent *only* for a
    /// password-less `Hello`; a present-but-wrong password still gets the single
    /// generic [`Reject`](Handshake::Reject), so the challenge is no
    /// missing-vs-wrong oracle for the secret (the client learns only what it
    /// already knew: that it sent nothing). It lets a client that dialled first
    /// prompt and redial, instead of prompting up front and discarding the answer
    /// on an open or UDS endpoint.
    Challenge {
        /// The protocol version the daemon speaks.
        proto: u32,
    },

    /// An unrecognised `afkd` tag — a newer peer's additive handshake variant decodes
    /// here rather than faulting the read (§3 skew rule), so an old client stops with
    /// a clear "unexpected handshake reply" instead of misreading the reply as a
    /// transport fault and spinning in the reconnect loop. The same posture
    /// [`Auth::Unknown`] takes; serde permits `other` on an internally-tagged enum for
    /// a fieldless variant.
    #[serde(other)]
    Unknown,
}

/// The auth mechanism a connection used, as reported in the
/// [`Welcome`](Handshake::Welcome) frame (§3). UDS connections are `None` (local
/// trust); a password-gated TCP connection is `Password`, and one whose `bind` opted
/// out with `password none` is `Open` (§6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Auth {
    /// No password required (the local UDS trust boundary).
    None,
    /// A shared password gated the connection (TCP).
    Password,
    /// **No** password gated the connection and the trust boundary is the *network*,
    /// not the local socket: the `bind` block opted out with `password none` (§6
    /// amendment). Deliberately distinct from [`None`](Auth::None) — a client can tell
    /// an unauthenticated TCP attach from the local UDS one.
    Open,
    /// An unrecognised auth mechanism — a newer daemon's additive value decodes
    /// here rather than faulting the enclosing `Welcome` frame (§3 skew rule).
    #[serde(other)]
    Unknown,
}

// --- Streaming family (phase 2, `type`-tagged) --------------------------------

/// A phase-2 streaming frame, internally tagged on the `type` key into the four
/// message families of §3 (as widened by ADR-0063). An unknown `type` decodes to
/// [`Unknown`](Frame::Unknown) rather than failing, so a newer peer's message
/// types don't break an older one (§3 skew rule).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Frame {
    /// A [`Reporter`](afkd_engine::report::Reporter) call carried outbound.
    Event(Event),
    /// A [`ServiceControl`](afkd_engine::control::ServiceControl) intent carried
    /// inbound (the operator subset).
    Command(Command),
    /// The client's dashboard **fold state** carried inbound (ADR-0066 amendment): the
    /// expanded groups and open peeks, pushed whenever they change so the daemon can hand
    /// them back on the next attach ([`Meta::Snapshot`]'s `view`) and a reconnect no longer
    /// boots fully collapsed. Not a control — the daemon stores it opaquely, acts on
    /// nothing, and never records it to the daemon log. Additive variant, so an older
    /// daemon decodes it to [`Unknown`](Frame::Unknown) and ignores it (§3 skew) — **no
    /// [`PROTO_VERSION`] bump** (it stays `1`), the same rule [`Command::Abandon`] rode.
    View(ViewState),
    /// Handshake-adjacent metadata: the attach snapshot and errors.
    Meta(Meta),
    /// A [`LogSink`](afkd_engine::log::LogSink) line carried outbound (ADR-0063):
    /// one already-`[name]`-prefixed child output line, tagged with its owning
    /// service and stream. **1:1** with that third engine seam, not an overload of
    /// `event`.
    Log(Log),
    /// A [`TraceSink`](afkd_engine::trace::TraceSink) event carried outbound
    /// (ADR-0068): one run-tree node opening or closing, tagged with its owning
    /// service. **1:1** with that fifth engine seam, not an overload of `event`. It
    /// shares the [`Log`](Frame::Log) **lossy** prune class — a full client drops the
    /// frame, not the connection — because a busy agent opens node bursts and the
    /// client's fold reconciles the loss (ADR-0068 decision 4).
    Trace(Trace),
    /// A **replayed** run-tree event: the same [`Trace`] payload, tagged as *history* rather
    /// than *now* (ADR-0068 decision 5, remote-backfill amendment). The daemon reads its own
    /// persisted `trace.jsonl` files on a **TCP** attach and bursts them ahead of the live
    /// stream, so a remote client rebuilds the pre-attach tree a local one reads off shared
    /// disk. Two properties the plain [`Trace`](Frame::Trace) tag cannot carry:
    ///
    /// - the client folds it **without** stamping the card's last-activity to now (a replay
    ///   is not output — the snapshot's `last_activity_ms` stays authoritative), and
    /// - it is **lossless**: the daemon blocking-sends the seed on its own queue, drained to
    ///   completion before the first live frame, rather than joining `Trace`'s lossy prune
    ///   class — a dropped ancestor would permanently orphan every live child under it.
    ///
    /// Additive variant, so an older client decodes it to [`Unknown`](Frame::Unknown) and
    /// ignores it (§3 skew) — **no [`PROTO_VERSION`] bump**, the same rule
    /// [`View`](Frame::View) rode.
    Backfill(Trace),
    /// A **served** `run.log` tail line (ADR-0068 decision 5's remote *log* amendment): the log
    /// analogue of [`Backfill`](Frame::Backfill)'s tree burst. On a **TCP** attach the daemon
    /// reads the latest run's persisted `run.log` off its own disk and bursts one of these per
    /// tail line ahead of the live stream, so a remote client's log pane seeds the same
    /// scrollback a local one folds off shared disk (`host::served_backfill_lines`, the
    /// served-tail counterpart of the local `backfill::backfill_latest_runs` read). It is the
    /// served-tail counterpart of the live [`Log`](Frame::Log) the same way `Backfill` is of
    /// [`Trace`](Frame::Trace): a **separate** variant, not a flag on `Log`, so the seed burst
    /// and the live stream stay distinct. Drained on the **lossless** seed queue, to completion
    /// before the first live frame, so the served tail always precedes any live replay.
    ///
    /// Additive variant, so an older client decodes it to [`Unknown`](Frame::Unknown) and
    /// ignores it (§3 skew) — **no [`PROTO_VERSION`] bump**, the same rule
    /// [`Backfill`](Frame::Backfill) rode.
    BackfillLog(BackfillLog),
    /// An unrecognised message type — ignored by the receiver (§3).
    #[serde(other)]
    Unknown,
}

/// An outbound event, internally tagged on the `event` key. Its variants are the
/// [`Reporter`](afkd_engine::report::Reporter) method surface **1:1** (ADR-0060
/// §2 — not a new, TUI-shaped vocabulary); the optimistic app-synthesized `ServiceEvent`
/// extras (`Starting`, `Stopping`) are deliberately *not* on the wire. The reconcile
/// verdicts (`Added`/`Orphaned`/`Adopted`) are also not `Event`s — they ride the reload
/// summary on [`Meta::Reloaded`] instead, beside the outcome text. An unknown `event`
/// decodes to [`Unknown`](Event::Unknown) (§3 skew rule).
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
    /// [`Reporter::queue_waiting`](afkd_engine::report::Reporter::queue_waiting): the
    /// service's run is parked at a `queue` lane's door and has not run a step. Its
    /// matching close is the [`RunStarted`](Event::RunStarted) that follows on acquire
    /// — or, for a claim-bearing beat that takes the lane before it polls,
    /// [`ServiceChecking`](Event::ServiceChecking). Additive under the
    /// [`Unknown`](Event::Unknown) catch-all, so an older client decodes it to nothing
    /// and `PROTO_VERSION` is untouched (ADR-0060 §3).
    ServiceQueued {
        /// The service the event is about.
        service: String,
        /// The resolved lane it is waiting on.
        queue: String,
    },
    /// [`Reporter::check_started`](afkd_engine::report::Reporter::check_started): a poller's
    /// beat holds its lane (or needed none) and is about to ask its vendor for work, which
    /// may claim nothing at all. Also the close of any
    /// [`ServiceQueued`](Event::ServiceQueued) that preceded it — carrying no lane, since
    /// the wait already named it. Additive under the
    /// [`Unknown`](Event::Unknown) catch-all, so an older client decodes it to nothing
    /// and `PROTO_VERSION` is untouched (ADR-0060 §3).
    ServiceChecking {
        /// The service the event is about.
        service: String,
    },
    /// [`Reporter::check_finished`](afkd_engine::report::Reporter::check_finished): the
    /// [`ServiceChecking`](Event::ServiceChecking) window is closed. It may land after the
    /// run that check started has already finished, so its fold is a compare-and-set on
    /// the service still reading `checking`. Additive under the
    /// [`Unknown`](Event::Unknown) catch-all, so an older client decodes it to nothing
    /// and `PROTO_VERSION` is untouched (ADR-0060 §3).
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
    /// [`Reporter::run_ok`](afkd_engine::report::Reporter::run_ok). The
    /// engine-measured duration crosses as milliseconds; the `Duration↔ms`
    /// conversion is the wiring card's job.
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
    /// [`Reporter::agent_finished`](afkd_engine::report::Reporter::agent_finished).
    /// Each usage field is present only when the provider's envelope confirmed
    /// it, so all three are optional and omitted from the wire when absent.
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
    /// [`Reporter::service_crashed`](afkd_engine::report::Reporter::service_crashed) —
    /// **and** the manual-abandon terminal
    /// ([`Reporter::service_abandoned`](afkd_engine::report::Reporter::service_abandoned)):
    /// a force-abandoned service rides this same event with `poisoned: true` (Decision 1),
    /// so the tui fold stays single-pathed (a plain crash carries `poisoned: false`).
    ServiceCrashed {
        /// The service the event is about.
        service: String,
        /// The crash / poison message.
        reason: String,
        /// Whether this is a **poisoned** force-abandon rather than an init-fault crash: a
        /// poisoned card is non-re-armable (the client suppresses `[s]`). `#[serde(default)]`
        /// so an older daemon's frame omits it and it decodes `false` (a plain re-armable
        /// crash) — additive, no [`PROTO_VERSION`] bump (ADR-0060 §3).
        #[serde(default)]
        poisoned: bool,
    },
    /// [`Reporter::service_next_run`](afkd_engine::report::Reporter::service_next_run) —
    /// the **live** re-anchor of a service's next-run countdown between snapshots
    /// (ADR-0070 §2). A poller re-samples a fresh short interval every beat, so the daemon
    /// re-reports each beat and this frame keeps the client's `Next` cell counting down;
    /// without it the client's one-time snapshot stamp decays to `0s` and sticks. Carries
    /// the **remaining milliseconds** (skew-free, same posture as the snapshot
    /// [`ServiceState::next_ms`]); `None` clears the deadline. `#[serde(default,
    /// skip_serializing_if)]` so a clear frame omits the key and an older daemon's frame (no
    /// field) still decodes; additive, so no [`PROTO_VERSION`] bump (ADR-0060 §3).
    ServiceNextRun {
        /// The service the event is about.
        service: String,
        /// The remaining milliseconds to the next run/check, or `None` to clear.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_ms: Option<u64>,
    },
    /// An unrecognised event tag — ignored by the receiver (§3).
    #[serde(other)]
    Unknown,
}

/// An inbound command, internally tagged on the `command` key. Its variants are
/// the **operator-intent** subset of
/// [`ServiceControl`](afkd_engine::control::ServiceControl) (ADR-0060 §2):
/// `Insert` and `Start`'s `recipe` payload are deliberately off the wire (they
/// carry a non-serializable engine recipe minted from the daemon's own config).
/// An unknown `command` decodes to [`Unknown`](Command::Unknown) (§3 skew rule).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum Command {
    /// Start (re-arm) a stopped service — name only, no recipe (§2).
    Start {
        /// The service to start.
        service: String,
    },
    /// Stop a running service (drain its in-flight run, run `cleanup`, park it).
    Stop {
        /// The service to stop.
        service: String,
    },
    /// Restart a service on its `Stopped` edge.
    Restart {
        /// The service to restart.
        service: String,
    },
    /// Run an idle service once, now (`afkd run`).
    Run {
        /// The service to run.
        service: String,
    },
    /// **Abandon** a service wedged in `Stopping`/`Restarting` (ADR-0026, the
    /// manual-abandon the STOP_JOIN_GRACE rip-out queued): the daemon force-settles it into
    /// a terminal poisoned state now, leaking its (possibly wedged) thread rather than
    /// waiting on the join. Maps to
    /// [`ServiceControl::Force`](afkd_engine::control::ServiceControl::Force). Additive
    /// variant, so an older daemon decodes it to [`Unknown`](Command::Unknown) and ignores
    /// it (§3 skew) — **no [`PROTO_VERSION`] bump** (it stays `1`), the same rule a dropped
    /// tag rode. Sent by `afkd stop --abandon`.
    Abandon {
        /// The service to abandon.
        service: String,
    },
    /// Ask the daemon to re-read **its own** config and reconcile — the wire
    /// counterpart of a SIGHUP / the dashboard's `Ctrl+R` (§2). Global — no service
    /// field. **Not** a `ServiceControl`: it is not recipe-bearing and carries no
    /// config on the wire; the host routes it into the daemon's config-reload path,
    /// which mints every recipe from the config it re-reads itself.
    Reload,
    /// Ask the daemon for its **own status document** — the read a scripted `afkd @host
    /// status` performs (ADR-0079 §2b). A read-only query, **not** a `ServiceControl` and
    /// not an operator verb: it mutates nothing, is answered on the asking client's own
    /// queue as [`Meta::Status`], and is deliberately kept out of the daemon's control
    /// audit (the attach that carries it is already recorded, ADR-0065). Additive unit
    /// variant, so an older daemon decodes it to [`Unknown`](Command::Unknown) and ignores
    /// it (§3 skew) — **no [`PROTO_VERSION`] bump**, and the asking client times out
    /// honestly.
    Status,
    /// Ask the daemon which **runs** are on its disk — the read a scripted `afkd @host runs`
    /// performs (ADR-0079 §2d). A read-only query with the same posture as
    /// [`Status`](Command::Status): not a `ServiceControl`, answered on the asking client's own
    /// queue as [`Meta::Runs`], placed ahead of the drain guard, and kept out of the control
    /// audit. Additive, so an older daemon decodes it to [`Unknown`](Command::Unknown) and
    /// ignores it (§3 skew) — **no [`PROTO_VERSION`] bump**.
    Runs {
        /// One service to narrow to, spelled as the operator knows it (the daemon encodes it
        /// through `name_segment` against its own corpus); `None` lists every service that has
        /// runs. Omitted from the frame when absent, so the bare query is the shape it always
        /// was.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        service: Option<String>,
    },
    /// Ask the daemon whether **its own host** can still run **its own config** — the pass a
    /// scripted `afkd @host doctor` performs (ADR-0079 §2f). Carries nothing: the config is
    /// the one that daemon loaded, never one the client names, so there is no field for a
    /// client to widen the work with. Answered on the asking client's own queue as
    /// [`Meta::Doctor`], placed ahead of the drain guard and kept out of the control audit,
    /// exactly like [`Status`](Command::Status) and [`Runs`](Command::Runs).
    ///
    /// Unlike every other served query this one **executes**: the readiness pass spawns
    /// `--version`-class probes. So the daemon bounds it three ways — refused outright on an
    /// endpoint whose `bind` opted out of authentication (`password none`), at most one pass
    /// in flight at a time, and the whole pass under a deadline — and answers `Meta::Error`
    /// on each refusal. Additive unit variant, so an older daemon decodes it to
    /// [`Unknown`](Command::Unknown) and ignores it (§3 skew) — **no [`PROTO_VERSION`]
    /// bump**, and the asking client times out honestly.
    Doctor,
    /// Ask the daemon whether the config **on its own disk** still loads — the dry run a
    /// scripted `afkd @host validate` performs (ADR-0079 §2g). Carries nothing, for
    /// [`Doctor`](Command::Doctor)'s reason: the config is the one that daemon loaded, never
    /// one the client names, so there is no field with which to turn a served command into a
    /// file reader for anyone who can open the port.
    ///
    /// Unlike `doctor` it does not execute: it re-reads one small file and composes a card —
    /// no spawn, no network — so it needs neither the endpoint gate nor a single-flight guard,
    /// and sits with [`Status`](Command::Status) and [`Runs`](Command::Runs) as a plain
    /// read-only query: answered on the asking client's own queue as [`Meta::Validate`],
    /// placed ahead of the drain guard, and kept out of the control audit. Additive unit
    /// variant, so an older daemon decodes it to [`Unknown`](Command::Unknown) and ignores it
    /// (§3 skew) — **no [`PROTO_VERSION`] bump**, and the asking client times out honestly.
    Validate,
    /// Set how many runs a **queue lane** admits at once, for as long as this daemon lives
    /// (the dashboard's `+`/`-`). Names a lane, not a service, and carries no recipe — so,
    /// like [`Reload`](Command::Reload), it is **not** a `ServiceControl`: the host routes it
    /// straight onto the live [`QueueRegistry`](afkd_engine::queue::QueueRegistry) it was
    /// handed. In memory only: nothing is written to the config, and the next reload (or
    /// restart) puts the **declared** capacity back.
    ///
    /// The target is **absolute, never a delta**: two dashboards pressing `+` in the same
    /// second must not stack, so each sends the value it wants and the daemon answers with
    /// the value the lane ends up holding ([`Meta::QueueCapacity`], broadcast to every
    /// client). The client therefore owns no bound — it computes `current ± 1` from the
    /// capacity it is showing and lets the daemon clamp into `0..=MAX_QUEUE_CAPACITY`,
    /// answering with what the lane ends up holding.
    /// Additive variant, so an older daemon decodes it to [`Unknown`](Command::Unknown) and
    /// ignores it (§3 skew) — **no [`PROTO_VERSION`] bump**, the same rule
    /// [`Abandon`](Command::Abandon) rode.
    ///
    /// The wire keeps the pre-rename spelling, `queue_parallelism` and `parallelism`: the
    /// protocol's compatibility rule is version equality, so renaming a key would be a break.
    #[serde(rename = "queue_parallelism")]
    QueueCapacity {
        /// The lane, spelled with the resolved canonical name [`ServiceState::queue`] carries.
        queue: String,
        /// The wanted capacity, clamped daemon-side into `0..=MAX_QUEUE_CAPACITY`; the
        /// broadcast answer names the capacity the lane ends up holding, not this request.
        #[serde(rename = "parallelism")]
        capacity: u32,
    },
    /// An unrecognised command tag — ignored by the receiver (§3).
    #[serde(other)]
    Unknown,
}

/// Whether a reload's new config is **live** — the machine-readable half of
/// [`Meta::Reloaded`], whose `message` alone cannot say it (a build fault and a clean apply
/// are both prose). Read by the one-shot `afkd reload`, which exits `0` on
/// [`Applied`](ReloadOutcome::Applied) and `1` otherwise; the dashboard flashes the message
/// and ignores this.
///
/// Two cases, not three: a config that did not build and one a confiner refused differ only
/// in *why* it is not live, which the `message` already says. The catch-all
/// [`Unknown`](ReloadOutcome::Unknown) is the §3 skew answer — an **older** daemon spells no
/// outcome at all, and `#[serde(default)]` must not read that silence as success.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReloadOutcome {
    /// The config built and is what the daemon now runs — including the no-change fast
    /// path, whose config is behaviourally identical to the one of record.
    Applied,
    /// The config did not build, or was refused: the **previous** config is still active.
    Failed,
    /// The daemon reported no outcome — an older daemon, or a newer one's additive value.
    /// Never success: a client that asked "is it live now?" got no answer.
    #[default]
    #[serde(other)]
    Unknown,
}

/// Handshake-adjacent metadata, internally tagged on the `meta` key (§3): the
/// seed [`Snapshot`](Meta::Snapshot) the server replays on attach so a late
/// client renders a full dashboard immediately, the [`Quitting`](Meta::Quitting)
/// drain announcement, an out-of-band [`Error`](Meta::Error), and the
/// [`Reloaded`](Meta::Reloaded) outcome the daemon broadcasts after a `reload` so
/// `Ctrl+R` lands in the client footer — plus the frames addressed to a **single**
/// client: [`ControlNoOp`](Meta::ControlNoOp) and [`ControlRefused`](Meta::ControlRefused),
/// the outcome of a command it issued, and [`Status`](Meta::Status), the status document
/// it asked for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "meta", rename_all = "snake_case")]
pub enum Meta {
    /// The current service set replayed on attach, each entry carrying the
    /// per-service fields the afkd-tui model seeds from — name, coarse state,
    /// trigger label/detail, and the sandbox flag (§3: a late client renders a
    /// full dashboard immediately, from the same app-side seed that fills the host's
    /// per-service registry).
    Snapshot {
        /// The attached daemon's services and their seed state.
        services: Vec<ServiceState>,
        /// How long the daemon has been **draining** (a shutdown in flight) at attach time,
        /// or `None` when it is not draining — presence *is* the drain, so the wire cannot
        /// carry a "not quitting, but here is a drain age" pair. A client attaching *after*
        /// the drain edge seeds `Quitting` rather than `Running` (the
        /// [`Quitting`](Meta::Quitting) broadcast is transient and never replayed), **and**
        /// back-dates the drain's start by this age so its header reads the drain's true age
        /// rather than the age of its own connection. Like [`uptime_ms`](Meta::Snapshot::uptime_ms)
        /// it is measured entirely on the daemon's own monotonic clock and applied by the
        /// client to its own, so two machines' wall clocks are never subtracted.
        /// `#[serde(default)]`: a daemon that omits it decodes `None` — additive, no
        /// [`PROTO_VERSION`] bump.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        quitting_ms: Option<u64>,
        /// The attached daemon's uptime, measured **entirely on the daemon's own monotonic
        /// clock** (`daemon_now − daemon_start`, both the daemon's `Instant`) — never a
        /// wall-clock timestamp. The client applies this duration to its *own* monotonic
        /// `Instant` to anchor the header `up`, so the two machines' wall clocks are never
        /// subtracted from each other: a clock-skewed remote daemon still reads the true
        /// uptime. `#[serde(default)]` for forward-compat: an older daemon omits it and it
        /// decodes `0`, so the client falls back to the attach instant — additive, no
        /// [`PROTO_VERSION`] bump.
        #[serde(default)]
        uptime_ms: u64,
        /// The dashboard fold state the daemon is holding for its clients (ADR-0066
        /// amendment) — the last [`Frame::View`] any client pushed, replayed here so a
        /// re-attach restores the expanded groups and open peeks with no user action.
        /// `None` when the daemon holds none (a fresh daemon, or an older one that omits
        /// the field), which leaves the client at its fully-collapsed default —
        /// additive, no [`PROTO_VERSION`] bump.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        view: Option<ViewState>,
    },
    /// The daemon crossed its drain edge (an interrupt arrived; it is stopping after
    /// in-flight work), broadcast **once** to every attached client so `afkd top` reads
    /// `Quitting` for every drain — SIGINT, SIGTERM, `systemctl stop`, and `afkd_quit`
    /// alike, not only the last. Additive unit variant, so an older client decodes it to
    /// [`Unknown`](Meta::Unknown) and ignores it (§3 skew) — no [`PROTO_VERSION`] bump.
    Quitting,
    /// An operator command the daemon resolved
    /// [`NoOp`](afkd_engine::control::LifecycleOutcome::NoOp) — it did nothing at all
    /// (an unknown service, a gated state, a poisoned entry). Every operator verb produces
    /// it: `start`/`stop`/`restart` because a `NoOp` is the losing branch of the optimistic
    /// transitional badge `[s]`/`[x]`/`[r]` mint (ADR-0026), without which the card sits
    /// mid-transition forever; and `run`/`abandon` because a **scripted** client (`afkd stop
    /// <svc>` and its siblings, ADR-0079) reads its whole verdict off this connection, so a
    /// declined verb that sent nothing would be indistinguishable from a daemon that never
    /// answered. Sent **only to the client that issued the command** — nobody else has a bet
    /// to settle. Not an [`Event`](Frame::Event) — the `Event` variants are the
    /// [`Reporter`](afkd_engine::report::Reporter) surface 1:1
    /// and a command outcome is not a reporter call ([`Reloaded`](Meta::Reloaded), the
    /// outcome of a `reload`, is the precedent).
    ///
    /// The verb is deliberately absent, and stays so: a dashboard's revert is keyed on the
    /// card's pending optimistic edge, and a verb would not disambiguate two invocations of
    /// the *same* verb anyway — only a per-command id would, which this frame does not carry.
    /// A scripted client needs no verb either: it has exactly one command outstanding.
    /// Additive variant, so an older client decodes it to [`Unknown`](Meta::Unknown) and
    /// ignores it (§3 skew) — no [`PROTO_VERSION`] bump.
    ControlNoOp {
        /// The service the no-op'd command named.
        service: String,
    },
    /// An operator command a **quitting** daemon refused
    /// ([`Refused`](afkd_engine::control::LifecycleOutcome::Refused)): it would start work
    /// in a service the quit has stopped or is stopping (ADR-0026's 2026-10-07
    /// amendment). The quit serves a command per service — one whose quit stage has not
    /// been reached works as usual — so the refusal is the daemon's answer, not the
    /// client's guess. Sent **only to the client that issued the command**, like
    /// [`ControlNoOp`](Meta::ControlNoOp): a dashboard reverts the card's optimistic edge
    /// and flashes `message`, a scripted client prints it as the verb's failure.
    /// Additive variant, so an older client decodes it to [`Unknown`](Meta::Unknown) and
    /// ignores it (§3 skew) — no [`PROTO_VERSION`] bump.
    ControlRefused {
        /// The service the refused command named.
        service: String,
        /// Why, as a sentence to show: `The daemon is shutting down`.
        message: String,
    },
    /// A single service's card is **gone** — the out-of-band twin of
    /// [`Reloaded`](Meta::Reloaded)'s `dropped` list: the same verdict, a different
    /// trigger. Broadcast when an **orphaned** service (removed from the config, still
    /// running) reaches `Stopped`: it is now neither configured nor running, so nothing
    /// is left to show and its card is pulled without waiting for a reload that may never
    /// come (ADR-0028 amendment). A *crashed* orphan is deliberately not dropped — its
    /// card stays as evidence. Additive variant, so an older client decodes it to
    /// [`Unknown`](Meta::Unknown) and ignores it (§3 skew) — no [`PROTO_VERSION`] bump.
    Dropped {
        /// The service whose card is pulled.
        service: String,
    },
    /// A single service's card is **new** — the out-of-band twin of
    /// [`Reloaded`](Meta::Reloaded)'s `added` list, and the missing twin of
    /// [`Dropped`](Meta::Dropped). Broadcast when an `instances auto` pool mints a copy
    /// (ADR-0047): the copy is a real service the config never named, so it needs the
    /// same **full** seed a reload-added service gets — trigger label/detail, icon,
    /// sandbox flag — rather than the blank husk `BroadcastReporter::emit` would append
    /// on its first event.
    ///
    /// `order` carries the pool-spliced config order (each live ephemeral directly after
    /// its base), so the new card lands **beside its base** instead of appended past
    /// every configured service — the same normalization `Reloaded`'s `order` drives.
    /// Additive variant, so an older client decodes it to [`Unknown`](Meta::Unknown) and
    /// ignores it (§3 skew) — no [`PROTO_VERSION`] bump.
    Spawned {
        /// The minted copy, with the full seed metadata a card needs — the same wire
        /// struct the attach snapshot and a reload's `added` carry. **Boxed**: this is the
        /// only variant carrying a whole [`ServiceState`] by value, and a `Frame` sized to
        /// it would make every frame — including the per-event `Trace`/`Log` ones — pay for
        /// the rarest. The indirection is transparent on the wire (a `Box<T>` serializes as
        /// its `T`), so the frame's spelling is unchanged.
        service: Box<ServiceState>,
        /// Every card's name in post-mint order (config order with the pool's live
        /// copies spliced in after their base), which the consumers normalize against.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        order: Vec<String>,
    },
    /// The daemon's own **status document**, the answer to a [`Command::Status`] query
    /// (ADR-0079 §2b). Sent only to the client that asked — nobody else has a question
    /// outstanding — and never broadcast. Additive variant, so an older client decodes it to
    /// [`Unknown`](Meta::Unknown) and ignores it (§3 skew) — no [`PROTO_VERSION`] bump.
    Status {
        /// The status document, the same shape `status.json` holds, served **compact**
        /// (the pretty spelling is the on-disk one, for an operator's `cat`). Carried as an
        /// opaque string rather than a typed mirror: it has one producer
        /// (`StatusModel::to_value`) and one consumer (`render_status`, which already reads
        /// it untyped off disk), so a wire struct would be a third spelling to keep in step.
        json: String,
        /// The **daemon's** wall clock (epoch ms) at send time. The document is entirely
        /// absolute epoch stamps and the client must never subtract its own clock from
        /// another host's, so this rides along and is passed straight through as
        /// `render_status`'s `now` — every relative age ("up 2h14m", "last ok 8s ago") is
        /// then computed inside the daemon's own clock domain. The same skew-free posture
        /// [`Snapshot`](Meta::Snapshot)'s `uptime_ms` and [`ServiceState::next_ms`] take.
        now_ms: u64,
    },
    /// The daemon's own **run listing**, the answer to a [`Command::Runs`] query (ADR-0079
    /// §2d). [`Status`](Meta::Status)'s shape exactly — an opaque document plus the daemon's
    /// clock — so the frame's size class does not move. Sent only to the client that asked,
    /// never broadcast. Additive variant, so an older client decodes it to
    /// [`Unknown`](Meta::Unknown) and ignores it (§3 skew) — no [`PROTO_VERSION`] bump.
    Runs {
        /// The listing, served **compact**: `{"rows":[{"service":…,"run":…,"at_ms":…,
        /// "took_ms":…,"ok":…}, …]}`, bounded by the daemon's own `RUNS_LIMIT` per service. An
        /// opaque string for the same reason `Status`'s is: one producer and one consumer
        /// (`runs::to_document` / `runs::from_document`), so a wire struct here would be a
        /// third spelling of the row to keep in step.
        json: String,
        /// The **daemon's** wall clock (epoch ms) at send time. Every `at_ms` in the document
        /// is an absolute stamp on the answering host, and a client must never subtract its own
        /// clock from another host's, so this rides along and becomes `render_runs`'s `now` —
        /// the same skew-free posture [`Status`](Meta::Status) takes.
        now_ms: u64,
    },
    /// The daemon's own **host-readiness report**, the answer to a [`Command::Doctor`] query
    /// (ADR-0079 §2f). Sent only to the client that asked, never broadcast. Additive variant,
    /// so an older client decodes it to [`Unknown`](Meta::Unknown) and ignores it (§3 skew) —
    /// no [`PROTO_VERSION`] bump.
    ///
    /// Carries **no** `now_ms`, unlike its two siblings above: a readiness report is entirely
    /// present-tense — one row per probe, each a verdict about the host as it is right now —
    /// so there is no absolute stamp for a client to render an age from and nothing for the
    /// daemon's clock to anchor. A field nothing reads is a field that drifts.
    Doctor {
        /// The report, served **compact**: `{"findings":[{"label":…,"target":…,"outcome":…,
        /// "reason":…}, …]}`, one entry per probed requirement in declaration order. An opaque
        /// string for the same reason `Status`'s is: one producer and one consumer
        /// (`doctorclient::to_document` / `from_document`), so a wire struct here would be a
        /// third spelling of the row to keep in step.
        json: String,
    },
    /// The daemon's own **findings card**, the answer to a [`Command::Validate`] query
    /// (ADR-0079 §2g). Sent only to the client that asked, never broadcast. Additive variant,
    /// so an older client decodes it to [`Unknown`](Meta::Unknown) and ignores it (§3 skew) —
    /// no [`PROTO_VERSION`] bump.
    ///
    /// Carries **no** `now_ms`, for [`Doctor`](Meta::Doctor)'s reason: a findings card is a
    /// statement about a file's contents, not about a moment, so there is no absolute stamp for
    /// a client to render an age from. A field nothing reads is a field that drifts.
    Validate {
        /// The card, served **compact**: `{"config_path":…,"rows":[{"glyph":…,"loc":…,
        /// "body":…,"fix":…,"trail":…}, …],"n_errors":…,"n_warnings":…,"stopped_early":…,
        /// "subject":…,"k_files":…,"files":[…]}`. An opaque string for the same reason
        /// `Status`'s is: one producer and one consumer (`card::to_document` /
        /// `card::from_document`), so a wire struct here would be a third spelling to keep in
        /// step.
        ///
        /// The card crosses, rather than the config core's `ConfigError`: a row is already
        /// plain strings worded by that core's own accessors, so shipping it needs no
        /// `Serialize` derived across a crate that deliberately carries none — and, because
        /// both transports then end at one renderer, the remote card is byte-identical to the
        /// local one by construction.
        json: String,
    },
    /// The daemon host's load, sampled once a second and broadcast to every attached
    /// client (ADR-0080) — the numbers the `afkd top` list view's load strip renders.
    /// Never recorded to the daemon log: it is telemetry, not an event.
    ///
    /// Sampled **daemon-side** by construction: `afkd top` is always a client (ADR-0060
    /// [D3]), so a client reading its own `/proc` would report the wrong machine the moment
    /// anyone attached over TCP. The client folds these five numbers and renders them, and
    /// samples nothing itself. Additive variant, so an older client decodes it to
    /// [`Unknown`](Meta::Unknown) and ignores it (§3 skew) — no [`PROTO_VERSION`] bump, and
    /// the two **scripted** clients (`afkd stop`, `afkd status`) skip it through their
    /// existing catch-alls rather than growing an arm.
    HostLoad {
        /// Whole-host CPU busy share since the previous sample, `0..=100`.
        cpu_pct: u8,
        /// `MemTotal − MemAvailable`, bytes.
        mem_used: u64,
        /// `MemTotal`, bytes.
        mem_total: u64,
        /// Receive rate summed over every interface but `lo`, bytes/second.
        rx_bps: u64,
        /// Transmit rate, same basis.
        tx_bps: u64,
    },
    /// An out-of-band error message the server sends to a client.
    Error {
        /// The error text.
        message: String,
    },
    /// The outcome of a config reload (a build fault, a sandbox refusal, a
    /// no-change, or an applied change count), broadcast to attached clients so
    /// `Ctrl+R` flashes in the footer. The message is the finished text the
    /// daemon also narrates to stderr, minus the `afkd: ` log prefix.
    ///
    /// An **applied** reload also carries its per-service reconcile verdicts so
    /// the client renders the reconcile outcome (ADR-0028 across the ADR-0060
    /// split): each `added` service crosses with the *same* seed fields the
    /// attach [`Snapshot`](Meta::Snapshot) carries (real trigger label/detail +
    /// sandbox flag, never a blank husk), each `changed` service carries the fresh
    /// metadata of a surviving service whose wire fields drifted (so a regroup or
    /// cadence change updates its card, never freezing the boot-time seed), each
    /// `orphaned` name lights the 🪦 orphan marker, and each `adopted` name clears
    /// it. Those four — and the `stale`/`dropped`/`order` verdicts and the `warnings`
    /// below alike — are
    /// `#[serde(default, skip_serializing_if)]`, so a no-change/failed reload (and an
    /// older daemon) omits them and an older client ignores them — additive, no
    /// [`PROTO_VERSION`] bump.
    ///
    /// An applied reload also carries the post-reload **config order** (`order`), so a
    /// reload-added service lands at its config position rather than appended (ADR-0066:
    /// a group appears where its first member appears in config order). The daemon is the
    /// single source of truth for that order; each consumer normalizes against it.
    Reloaded {
        /// The reload-outcome text to flash.
        message: String,
        /// Whether the new config is **live** — the one field on this variant a script can
        /// read, since the `message` says it only in prose. Always spelled (no
        /// `skip_serializing_if`): this is the whole point of the frame, and spelling the
        /// key rather than omitting it is what keeps `#[serde(default)]` purely additive,
        /// so [`PROTO_VERSION`] stands still. An older daemon omits it and it decodes to
        /// [`ReloadOutcome::Unknown`], which the client reports honestly rather than
        /// reading as success.
        #[serde(default)]
        outcome: ReloadOutcome,
        /// The reload-added services, each with the full seed metadata a card
        /// needs (trigger label/detail, sandbox flag) — the same wire struct the
        /// attach snapshot uses. Empty for a no-change/failed reload.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        added: Vec<ServiceState>,
        /// The surviving services whose **wire metadata** (trigger label/detail,
        /// sandbox flag, group) drifted across the reload, each carrying its fresh
        /// [`ServiceState`] — the same struct `added` uses. The consumers apply
        /// only the metadata fields (never `state`/`busy_ms`), so a changed
        /// service's live per-card state is preserved. Empty otherwise.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        changed: Vec<ServiceState>,
        /// The removed-but-still-running services (the reconcile "orphaned"
        /// delta): each lights the client's 🪦 orphan marker. Empty otherwise.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        orphaned: Vec<String>,
        /// The returning services that re-adopted their running orphan (the
        /// reconcile "adopted" delta): each clears the orphan marker. Empty otherwise.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        adopted: Vec<String>,
        /// The changed-but-still-running services (the reconcile "stale" delta): each
        /// lights the client's 🕸️ stale marker — the running instance keeps its old recipe
        /// until the operator restarts it (ADR-0028). Empty otherwise.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        stale: Vec<String>,
        /// The removed-and-not-running services (the reconcile "dropped" delta):
        /// each has its card pruned from the dashboard entirely (ADR-0028) — no
        /// live badge, no controls aimed at a name the config no longer defines.
        /// Empty otherwise.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        dropped: Vec<String>,
        /// Every service in the **post-reload config**, in config order — the order the
        /// consumers normalize their card/snapshot list against so a reload-added service
        /// lands at its config position instead of at the end (ADR-0066). Empty for a
        /// no-change/failed reload (and from an older daemon), which leaves the existing
        /// order alone.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        order: Vec<String>,
        /// The loaded config's non-fatal warnings, each its finished `ConfigWarning` Display
        /// line (`<file>:<line>  <body>  → <fix>`). Empty for a failed or refused reload,
        /// and from an older daemon.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        warnings: Vec<String>,
    },
    /// A **queue lane's** capacity after a [`Command::QueueCapacity`] request (or after a
    /// reload put the declared capacity back) — the lane's *effective* value, read off the live
    /// slot once the write landed, so a request past either bound comes back as the value the
    /// lane actually holds rather than as the one that was asked for.
    ///
    /// Broadcast to **every** attached client, not only to the asker: a second dashboard's
    /// cards — and therefore its next `+` — must start from the truth, and the operator at that
    /// second dashboard is told someone moved the lane. It names a lane, so every card on that
    /// lane folds it; the capacity is the lane's, not the card's. Additive variant, so an
    /// older client decodes it to [`Unknown`](Meta::Unknown) and ignores it (§3 skew) — no
    /// [`PROTO_VERSION`] bump. The wire keeps [`Command::QueueCapacity`]'s pre-rename
    /// spelling, for the same reason.
    #[serde(rename = "queue_parallelism")]
    QueueCapacity {
        /// The lane, spelled with the resolved canonical name [`ServiceState::queue`] carries.
        queue: String,
        /// How many runs that lane now admits at once.
        #[serde(rename = "parallelism")]
        capacity: u32,
    },
    /// An unrecognised meta tag — decoded to this catch-all rather than failing
    /// the frame, so a new daemon's `Meta` variant does not break an older
    /// client (§3 skew, mirroring `Frame`/`Event`/`Command`).
    #[serde(other)]
    Unknown,
}

impl Meta {
    /// A bare [`Reloaded`](Meta::Reloaded) carrying only its outcome and the text to
    /// flash, with no
    /// reconcile verdicts — the shape a no-change / failed reload broadcasts (and
    /// the one every `message`-only call site wants), so those sites need not spell
    /// out every empty verdict vec.
    pub fn reloaded(outcome: ReloadOutcome, message: String) -> Self {
        Meta::Reloaded {
            message,
            outcome,
            added: Vec::new(),
            changed: Vec::new(),
            orphaned: Vec::new(),
            adopted: Vec::new(),
            dropped: Vec::new(),
            stale: Vec::new(),
            order: Vec::new(),
            warnings: Vec::new(),
        }
    }
}

/// The client's dashboard view state on the wire (ADR-0066 amendment): which groups are
/// expanded, which services' activity peeks are open, whether the overview renders the
/// grouped tree, and whether it is lensed to the busy services. Pushed inbound as a
/// [`Frame::View`] whenever it changes and replayed on the
/// attach [`Snapshot`](Meta::Snapshot), so the fold survives a reconnect. The daemon holds one
/// such blob in memory and never interprets it — neither the names nor the view flags — the
/// names being the client's identities (group **names** like `ops`, service **names**),
/// and a name the config has since dropped is simply inert on the restoring client. Both
/// vectors are sorted by construction on the sending side (they come off a `BTreeSet`), so
/// equality is a well-defined change test.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewState {
    /// The expanded group paths (absent ⇒ collapsed).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expanded: Vec<String>,
    /// The service names whose activity peek is open (absent ⇒ closed).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peeked: Vec<String>,
    /// Whether the overview renders the grouped tree — one header per namespace segment over
    /// its members — instead of the flat, fully-qualified list with no group headers at all
    /// (absent ⇒ flat, today's default).
    #[serde(default, skip_serializing_if = "is_false")]
    pub grouped: bool,
    /// Whether the overview is lensed to the services that are working or crashed, rather
    /// than showing the whole board (absent ⇒ the whole board, today's default).
    #[serde(default, skip_serializing_if = "is_false")]
    pub busy_only: bool,
}

/// Skip predicate for [`ViewState`]'s two bools, the twin of the `"Vec::is_empty"` beside
/// them: flat and unlensed are the defaults, so they stay silent on the wire and such a
/// client's frame is byte-identical to one from a peer that never knew the field.
fn is_false(b: &bool) -> bool {
    !*b
}

/// One service's identity and seed fields in the attach
/// [`Snapshot`](Meta::Snapshot): everything the afkd-tui model needs to render a
/// service's card without reading the daemon config. The `state` is an opaque
/// render label (the daemon's Badge/state string); the codec does not interpret
/// it. The `trigger_label`/`trigger_detail`/`confined` fields carry the app-side card
/// seed verbatim and are `#[serde(default)]` so an older daemon's bare `{name,state}`
/// snapshot still decodes (§3 forward-compat).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ServiceState {
    /// The service's name.
    pub name: String,
    /// The service's current state as an opaque label.
    pub state: String,
    /// The trigger label shown on the card — the app's described cadence, not the config
    /// word (e.g. `"Every 100ms"`, `"Daily at 02:00"`).
    #[serde(default)]
    pub trigger_label: String,
    /// The expanded trigger string for the info view (e.g. `"interval · every 100ms"`).
    #[serde(default)]
    pub trigger_detail: String,
    /// The **structured** trigger config for the info view: the same per-kind settings the
    /// flat [`trigger_detail`](Self::trigger_detail) folds, but kept as ordered
    /// `(key, value)` sub-fields so the detail page can lay each key on its own row instead
    /// of a ` · `-joined line. Empty for a kind outside the expansion set (a plugin kind
    /// with no `info_keys`, `manual`, unknown), in which case the client falls back to the
    /// flat `trigger_detail` line.
    /// `#[serde(default)]` so an older daemon's snapshot (no field) still decodes to an empty
    /// vec — the client then renders the flat line, no fault (§3 forward-compat); additive, so
    /// no `PROTO_VERSION` bump (ADR-0060 §3).
    #[serde(default)]
    pub trigger_fields: Vec<(String, String)>,
    /// Whether the service's steps run in a sandbox (the card's confinement flag).
    #[serde(default)]
    pub confined: bool,
    /// The in-flight run's elapsed milliseconds at snapshot time, `0` when the service
    /// is not running. Lets a late-attaching client seed the run's *real* start (rather
    /// than the attach instant), so an already-running run's `Liveness` `busy …` elapsed
    /// counts up from the moment the run began, not the moment `top` connects. `#[serde(default)]`
    /// so an older daemon's snapshot (no field) still decodes to `0` (§3 forward-compat).
    #[serde(default)]
    pub busy_ms: u64,
    /// The service's dashboard group — its namespace (ADR-0072); empty for a bare,
    /// non-namespaced service, which renders at the top level. `#[serde(default)]` so an
    /// older daemon's snapshot (no field) still decodes to `""` (§3 forward-compat).
    #[serde(default)]
    pub group: String,
    /// The service's `afkd top` icon, rendered as `<icon> <name>`. `#[serde(default)]`
    /// so an older daemon's snapshot (no field) still decodes to `""` (§3 forward-compat);
    /// the tui falls back to 🔹 at the render point for an empty value. Additive, so no
    /// `PROTO_VERSION` bump (ADR-0060 §3).
    #[serde(default)]
    pub icon: String,
    /// The service's own sentence (`description STRING`) — the `About` band at the top of
    /// its info page — or `""` when the service names none, in which case the info view
    /// draws no band and spends no row on it. `#[serde(default)]` so an older daemon's
    /// snapshot (no field) still decodes to `""` (§3 forward-compat); additive, so no
    /// `PROTO_VERSION` bump (ADR-0060 §3).
    #[serde(default)]
    pub description: String,
    /// The service's `queue NAME` lane — the resolved, canonical name `validate` computed
    /// (so a bare in-namespace reference and its qualified spelling cross as the same
    /// string), or `""` when the service names none, in which case the info view renders no
    /// `Queue` row. `#[serde(default)]` so an older daemon's snapshot (no field) still
    /// decodes to `""` (§3 forward-compat); additive, so no `PROTO_VERSION` bump
    /// (ADR-0060 §3).
    #[serde(default)]
    pub queue: String,
    /// The level this service waits at on its [`queue`](Self::queue) lane, spelled with the
    /// config word — `"low"` / `"normal"` / `"high"` — which the info view's `Queue` row
    /// suffixes the lane with (`ops.heavy (high)`). `""` when the daemon sent none, in
    /// which case the client renders the bare lane: either wire skew, or a husk entry that
    /// learned its lane from a live `Queued` event and has no config metadata to read a
    /// level from. `#[serde(default)]` so an older daemon's snapshot (no field) still
    /// decodes to `""` (§3 forward-compat); additive, so no `PROTO_VERSION` bump
    /// (ADR-0060 §3).
    #[serde(default)]
    pub queue_priority: String,
    /// How many runs this service's [`queue`](Self::queue) lane admits at once — the lane's
    /// **live** capacity, read off the daemon's registry at send time and never from the config,
    /// so a client attaching after a runtime `+`/`-` reads the runtime number. The info view's
    /// `Queue` row suffixes the lane with it (`ops.heavy (high) · capacity 2`).
    ///
    /// `None` means the daemon sent none — wire skew, a service on no lane at all, or a husk
    /// entry that learned its lane from a live `Queued` event and has no live slot to read —
    /// in which case the client renders the bare lane, exactly as it already does for a missing
    /// level. `Some(n)` means the lane holds `n`, and every `n` is a capacity like any other:
    /// `Some(0)` is a lane of capacity zero, printed and painted as `0` rather than as silence
    /// (ADR-0079 §2h).
    ///
    /// `skip_serializing_if` is load-bearing, not tidiness: `None` has to go out as an
    /// **absent key**, which is byte-for-byte the shape an older daemon's snapshot already
    /// has, so a peer still decoding into the old `#[serde(default)] u32` reads `0`. A
    /// serialized `null` would fail that peer's decode and take the whole `ServiceState` line
    /// with it. `#[serde(default)]` is the mirror: an older daemon's snapshot (no field)
    /// decodes to `None`. Additive, so no `PROTO_VERSION` bump (ADR-0060 §3).
    ///
    /// The key keeps its pre-rename spelling, `queue_parallelism`, as
    /// [`Command::QueueCapacity`] does: renaming it would break the version-equality rule.
    #[serde(
        rename = "queue_parallelism",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub queue_capacity: Option<u32>,
    /// Whether this service is a removed-but-still-running **orphan** (the 🪦 marker).
    /// A reconcile verdict made durable on the snapshot entry so a late attach or a
    /// reconnect lights the sigil the live `Meta::Reloaded { orphaned }` broadcast lit,
    /// rather than drawing a running orphan as a healthy configured row. `#[serde(default)]`
    /// so an older daemon's snapshot (no field) still decodes to `false`; additive, so no
    /// `PROTO_VERSION` bump (ADR-0060 §3).
    #[serde(default)]
    pub orphan: bool,
    /// Whether this service is a **stale** running service — its effective definition
    /// drifted across a reload, but a cold reload never bounces a running instance (ADR-0028),
    /// so it keeps running on its old recipe with the new one staged for the operator's next
    /// `r`/restart (the 🕸️ marker). A reconcile verdict made durable on the snapshot entry (like
    /// [`orphan`](Self::orphan)) so a late attach or reconnect lights the sigil the live
    /// `Meta::Reloaded { stale }` broadcast lit; cleared on the re-arm. `#[serde(default)]` so an
    /// older daemon's snapshot (no field) still decodes to `false`; additive, so no
    /// `PROTO_VERSION` bump (ADR-0060 §3).
    #[serde(default)]
    pub stale: bool,
    /// The **remaining milliseconds** to this service's next run (a scheduler) or next
    /// check (a poller), recomputed fresh at snapshot time so a late attach reads a live
    /// countdown, not a boot-time freeze (ADR-0070 §1/§2). `None` — omitted from the wire
    /// — for a service with no schedule (`watch`/`webhook`/`manual`) or one that is stopped,
    /// crashed, or in-flight; **never** a fabricated `0`. Carried as a remaining duration,
    /// not an absolute instant, so `afkd @<ip:port> top` never imports the daemon's clock
    /// skew; the client counts down locally and re-anchors on each snapshot. `#[serde(default,
    /// skip_serializing_if)]` so it is absent when `None` and an older daemon's snapshot
    /// (no field) still decodes; additive, so no `PROTO_VERSION` bump (ADR-0060 §3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_ms: Option<u64>,
    /// The **idle-since milliseconds** — how long ago this service last emitted a log line
    /// or trace event **from a run** (the daemon's own last-output stamp, boot-seeded from
    /// its run dirs so it survives a restart), recomputed fresh at snapshot time so a late
    /// attach reads the true age, not a boot-time freeze. Lets `seed_from_snapshot` anchor
    /// the card's last-activity for **every** service — so a group with a busy member reads
    /// the correct rollup age immediately on attach rather than jumping once the first live
    /// frame lands. The **only** source of that column on either transport: the local client
    /// keeps no disk-derived second opinion. `None` — omitted from the wire — for a service
    /// with no run on disk that has not run since boot (or an older daemon with no field),
    /// leaving the card's activity blank.
    /// Carried as a remaining-style duration, not an absolute instant (the `next_ms`
    /// posture), so `afkd @<ip:port> top` never imports the daemon's clock skew — the client
    /// re-anchors it on its own monotonic clock. `#[serde(default, skip_serializing_if)]` so
    /// it is absent when `None` and an older daemon's snapshot still decodes; additive, so
    /// no `PROTO_VERSION` bump (ADR-0060 §3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_activity_ms: Option<u64>,
    /// The **state-age milliseconds** — how long this service has been in its current
    /// coarse [`state`](Self::state), recomputed fresh at snapshot time. Lets
    /// `seed_from_snapshot` back-date the card's state anchor so a `Stopping`/`Starting`
    /// badge's elapsed reads the *true* dwell on a fresh attach (and the info view's
    /// `<Word> for <elapsed>` row with it), rather than counting up from the attach
    /// instant — the `busy_ms` treatment, generalised to the states that have no run
    /// clock. `None` — omitted from the wire — for a service the daemon has no entry
    /// for (or an older daemon with no field), in which case the client falls back to
    /// the attach instant, i.e. today's behaviour. Carried as a remaining-style duration,
    /// not an absolute instant (the `next_ms`/`last_activity_ms` posture), so
    /// `afkd @<ip:port> top` never imports the daemon's clock skew — the client re-anchors
    /// it on its own monotonic clock. `#[serde(default, skip_serializing_if)]` so it is
    /// absent when `None` and an older daemon's snapshot still decodes; additive, so no
    /// `PROTO_VERSION` bump (ADR-0060 §3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_ms: Option<u64>,
    /// Whether this service's trigger is a **poller** (a loop that *checks* an upstream on
    /// a cadence — a tracker plugin's poll) rather than a **scheduler** that runs at a
    /// promised time (interval/daily/…). **Render-unused** by the tui: the `~` sigil it once
    /// drove on the `Next` cell was dropped (ADR-0070 §4b, visual noise) — a poller now
    /// renders the bare countdown, identical to a scheduler. Still decided app-side from the
    /// trigger kind and carried for a possible future view. `#[serde(default)]` so an older
    /// daemon's snapshot (no field) still decodes to `false`; additive, so no `PROTO_VERSION`
    /// bump (ADR-0060 §3).
    #[serde(default)]
    pub is_poller: bool,
    /// The service's **cumulative** tokens consumed across the daemon's whole session
    /// (every finished agent run, not just those since a client attached). Lets a late
    /// attach or a reconnect seed the header `tok`/`$` and the info-view per-service usage
    /// from the daemon's real totals, rather than a client-side zero that resets on each
    /// re-attach. `#[serde(default)]` so an older daemon's snapshot (no
    /// field) still decodes to `0`; additive, so no `PROTO_VERSION` bump (ADR-0060 §3).
    #[serde(default)]
    pub tokens: u64,
    /// The service's cumulative run cost in USD across the session, the `$` twin of
    /// [`tokens`](Self::tokens). `#[serde(default)]` so an older daemon's snapshot decodes
    /// to `0.0`; additive, so no `PROTO_VERSION` bump (ADR-0060 §3).
    #[serde(default)]
    pub cost: f64,
    /// The service's cumulative agent turn count across the session, the twin of
    /// [`tokens`](Self::tokens). `#[serde(default)]` so an older daemon's snapshot decodes
    /// to `0`; additive, so no `PROTO_VERSION` bump (ADR-0060 §3).
    #[serde(default)]
    pub turns: u64,
    /// Whether this service is **poisoned** — force-abandoned into a terminal state its
    /// leaked thread may still hold the trigger's claim behind (Decision 1/2). Made durable
    /// on the snapshot entry (not only the live [`Event::ServiceCrashed`] edge) so a
    /// disconnect/reconnect brings the card back poisoned — `[s]`/`[r]` stay suppressed and
    /// the re-arm gate still refuses — rather than as a plain re-armable crash. Cleared on
    /// the reclaim edge ([`Event::ServicePaused`] with `paused: true`), which the daemon
    /// sends once the abandoned thread joins, so a reconnect after that reads a plain
    /// `stopped` entry. `#[serde(default)]`
    /// so an older daemon's snapshot decodes to `false`; additive, so no `PROTO_VERSION` bump
    /// (ADR-0060 §3).
    #[serde(default)]
    pub poisoned: bool,
    /// The service's **completed runs on record**, both verdicts — the daemon's own run
    /// history, boot-seeded from its run dirs ([`backfill::run_history_seed`](crate::backfill))
    /// and extended live by each finished run, so it spans every daemon generation the run
    /// pruning still keeps rather than this client's session. Lets a fresh attach read a real
    /// `Runs`/`Stats`/`Avg run time` on its first frame instead of the zeros a client-session
    /// fold starts at. Carried as a **counter**, never a pre-divided average (the
    /// [`last_activity_ms`](Self::last_activity_ms) posture: the client keeps every figure
    /// live as post-attach runs land). `#[serde(default)]` so an older daemon's snapshot (no
    /// field) still decodes to `0` — the client then degrades to its own session numbers;
    /// additive, so no `PROTO_VERSION` bump (ADR-0060 §3).
    #[serde(default)]
    pub runs_total: u64,
    /// How many of [`runs_total`](Self::runs_total) faulted — the `Failures`/success-rate half
    /// of the same history, counted the *card's* way (a failed run is a run), so
    /// `run_failures_total <= runs_total` holds and the rate cannot underflow.
    /// `#[serde(default)]` so an older daemon's snapshot decodes to `0`; additive, so no
    /// `PROTO_VERSION` bump (ADR-0060 §3).
    #[serde(default)]
    pub run_failures_total: u64,
    /// The cumulative wall time of every run in [`runs_total`](Self::runs_total), failed ones
    /// included — the info view's `Total run time`. Named for the run history, never to be
    /// confused with [`busy_ms`](Self::busy_ms), which is the **in-flight** run's elapsed.
    /// `#[serde(default)]` so an older daemon's snapshot decodes to `0`; additive, so no
    /// `PROTO_VERSION` bump (ADR-0060 §3).
    #[serde(default)]
    pub run_time_total_ms: u64,
    /// The cumulative wall time of the **successful** runs only — the numerator of the info
    /// view's `Avg run time`, whose denominator is `runs_total - run_failures_total`. A failed
    /// run's wall time still counts toward [`run_time_total_ms`](Self::run_time_total_ms) (the
    /// service really did spend it running) but must not drag "how long a run usually takes",
    /// so the two totals are carried apart. `#[serde(default)]` so an older daemon's snapshot
    /// decodes to `0`; additive, so no `PROTO_VERSION` bump (ADR-0060 §3).
    #[serde(default)]
    pub ok_run_time_total_ms: u64,
}

/// Which standard stream a [`Log`] line came from (ADR-0063 §1). A proto-local
/// mirror of the engine's `LogStream`, kept here so the codec stays
/// engine-decoupled like the rest of this module; spelled lowercase
/// `stdout`/`stderr` to match the ADR §1 example and the `JsonSink` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogStream {
    /// The child's standard output.
    Stdout,
    /// The child's standard error (also the supervisor's fault diagnostics).
    Stderr,
    /// An unrecognised stream — a newer daemon's additive value decodes here
    /// rather than faulting the enclosing `Log` frame (§3 skew rule).
    #[serde(other)]
    Unknown,
}

/// One log line crossing the wire (ADR-0063 §1): the thin transcription the
/// [`LogSink`](afkd_engine::log::LogSink) seam produces today — the owning
/// `service`, the source `stream`, and the already-`[name]`-prefixed `line` text,
/// its single trailing `\r?\n` trimmed to one logical line. The client folds each
/// into its per-service `LogRing` through a `ChannelLogSink` of its own
/// ([`crate::top`] mints one via `afkd_tui::log_channel`), so the daemon emits **no**
/// new render vocabulary.
///
/// The `line` is **un-sanitized**: ANSI/control stripping is a render concern the
/// client applies on fold (§1 keeps the daemon render-free), so a third-party
/// client must sanitize the raw text itself. It is JSON-escaped like any payload
/// string, so an embedded newline never breaks the JSONL one-line invariant.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Log {
    /// The service whose output this line is.
    pub service: String,
    /// Which standard stream the line came from.
    pub stream: LogStream,
    /// The captured, `[name]`-prefixed line text (un-sanitized, trailing-newline
    /// trimmed).
    pub line: String,
    /// The run-tree node that emitted the line (ADR-0068), or `None` for a line outside
    /// any node (daemon narration, or output before the first node opens). Additive and
    /// **forward-compatible**: `skip_serializing_if` omits the key when `None`, so an older
    /// daemon's frame (no `node`) still decodes to `None` and no [`PROTO_VERSION`] bump is
    /// needed. The client folds it onto its ring so a node's own output can be shown under
    /// the run-tree leaf.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<u64>,
}

/// One line of a **served** `run.log` tail (ADR-0068 decision 5's remote *log* amendment): the
/// log analogue of [`Trace`] for [`Frame::Backfill`], carried by [`Frame::BackfillLog`]. On a
/// TCP attach the daemon reads the latest run's persisted `run.log` and emits one of these per
/// tail line ahead of the live stream; the client folds each into the same ring the live
/// [`Frame::Log`] feeds (`DashboardModel::apply_served_log`) and, for a **busy** service, arms
/// the ring's content-keyed seam from the served texts so the daemon's live replay of the
/// in-progress run's trailing lines folds once, not twice.
///
/// Unlike live [`Log`], whose `line` is **un-sanitized** (its client sink sanitizes on fold),
/// this `line` is the **already-sanitized** ring text: the served tail carries the exact bytes
/// the local backfill's `sanitize_log_line` produces, so one source line yields byte-identical
/// ring text on both transports — which is what lets the content-keyed seam match at all.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackfillLog {
    /// The service whose run tail this line belongs to.
    pub service: String,
    /// The line's persisted civil stamp (the `run.log` `StampingSink` prefix).
    pub stamp: TraceStamp,
    /// The **already-sanitized** ring text — unlike live [`Log::line`], which is un-sanitized
    /// and stripped by the client's sink on fold.
    pub line: String,
    /// Whether the serving service is **busy** (mid-run): its in-progress run can still
    /// re-stream, so the client arms the ring's seam from the served tail. A not-busy service's
    /// `run.log` is final and arms nothing.
    pub busy: bool,
    /// Whether this is the **last** tail line for the service — the client drains its seam-arm
    /// accumulator on it, arming the guard (for a `busy` service) from the whole served tail.
    pub last: bool,
}

/// One trace event crossing the wire (ADR-0068 §6): a run-tree node opening or closing,
/// tagged with the owning `service`. The engine's [`TraceEvent`](afkd_engine::trace::TraceEvent)
/// is serviceless (a [`TraceHandle`](afkd_engine::trace::TraceHandle) is *bound* to one
/// service, so the value carries no name), and the client folds a **per-service** tree —
/// so the wire wrapper carries the service the same way [`Log`] does. The host maps the
/// engine event into [`event`](Trace::event); the client folds it back
/// (`top::trace_to_engine`), keeping this module engine-decoupled like the [`LogStream`]
/// mirror.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Trace {
    /// The service whose run tree this event belongs to.
    pub service: String,
    /// The node open/close event itself.
    pub event: TraceEvent,
}

/// A proto-local mirror of the engine's
/// [`TraceEvent`](afkd_engine::trace::TraceEvent), internally tagged on the `op` key: a
/// node [`Opened`](TraceEvent::Opened) (its identity + open stamp),
/// [`Closed`](TraceEvent::Closed) (its outcome + usage), or
/// [`Relabeled`](TraceEvent::Relabeled) (an open node's label changing mid-step). An
/// unknown `op` decodes to
/// [`Unknown`](TraceEvent::Unknown) so a newer daemon's event never faults an older
/// client (§3 skew rule).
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
    /// An **open** node's headline label changed mid-step (a `times` loop's pass counter).
    /// Additive, so it needs no [`PROTO_VERSION`] bump: an older client decodes the
    /// unknown `op` to [`Unknown`](TraceEvent::Unknown) and ignores it (§3 skew rule),
    /// leaving the node's as-opened label — a stale count, not a broken fold.
    Relabeled {
        /// The id of the open node being relabelled (matching a prior [`Opened`](TraceEvent::Opened)).
        id: u64,
        /// The node's new headline label.
        label: String,
    },
    /// An unrecognised `op` — ignored by the receiver (§3 skew rule).
    #[serde(other)]
    Unknown,
}

/// One node in a run tree (ADR-0068): its identity, place in the tree, and the pre-run
/// facts an [`Opened`](TraceEvent::Opened) carries. A proto-local mirror of the engine's
/// [`TraceNode`](afkd_engine::trace::TraceNode). `parent` is omitted from the wire for a
/// run's root; `detail` is `#[serde(default)]` so an older/absent value decodes empty.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TraceNode {
    /// The node's per-service monotonic id.
    pub id: u64,
    /// The id of the enclosing node, or `None`/absent for a run's root node.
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

/// The vendor-blind kind of a trace node (ADR-0068), a mirror of the engine's
/// [`NodeKind`](afkd_engine::trace::NodeKind). A fieldless enum, so it serializes as a
/// snake_case string; an unknown string decodes to [`Unknown`](NodeKind::Unknown) (§3).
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
    /// An unrecognised kind — ignored by the receiver (§3 skew rule).
    #[serde(other)]
    Unknown,
}

/// A node's terminal status (ADR-0068), a mirror of the engine's
/// [`NodeStatus`](afkd_engine::trace::NodeStatus). Fieldless, so it serializes as a
/// snake_case string; an unknown string decodes to [`Unknown`](NodeStatus::Unknown) (§3).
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
    /// An unrecognised status — ignored by the receiver (§3 skew rule).
    #[serde(other)]
    Unknown,
}

/// The size of a node's output (ADR-0068), a mirror of the engine's
/// [`OutSize`](afkd_engine::trace::OutSize). Internally tagged on the `out` key so its
/// data-carrying variants admit an [`Unknown`](OutSize::Unknown) catch-all — the engine's
/// `Lines(u64)` newtype is re-spelled as a struct variant here precisely so the internal
/// tag (and thus `#[serde(other)]`) is legal.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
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
    /// An unrecognised output kind — ignored by the receiver (§3 skew rule).
    #[serde(other)]
    Unknown,
}

/// A civil-time stamp for a trace node's open (ADR-0068), a serializable mirror of the
/// engine's [`StampTime`](afkd_engine::logclock::StampTime) (which is not `Serialize`), so
/// the client can reconstruct the engine event faithfully on fold.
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

// --- Codec + skew functions ---------------------------------------------------

/// Encode a wire message as a single JSONL line — compact JSON with no interior
/// newline, so it is a valid line on the `\n`-delimited stream. The trailing
/// `\n` framing is the I/O layer's concern and is **not** appended here. Cannot
/// fail for the wire types (every field is plainly serializable), so it returns
/// `String` directly.
pub(crate) fn to_line<T: Serialize>(msg: &T) -> String {
    // `serde_json::to_string` produces compact JSON and escapes any interior
    // newline, so the result is guaranteed to be exactly one line. It errors only
    // on a serializer that fails or a non-string map key — neither reachable for
    // the wire types here — so a fault is a programming error, surfaced loudly.
    serde_json::to_string(msg).unwrap_or_else(|e| {
        unreachable!("wire message failed to serialize: {e}");
    })
}

/// Decode one JSONL line into a wire message, mapping any parse or shape
/// mismatch into [`ProtoError::Decode`]. The caller splits the stream on `\n`;
/// this takes a single line.
pub fn from_line<T: DeserializeOwned>(line: &str) -> Result<T, ProtoError> {
    Ok(serde_json::from_str(line)?)
}

/// The §3 version-skew rule: `Ok` iff the peer speaks exactly [`PROTO_VERSION`],
/// else [`ProtoError::VersionSkew`] naming both versions. Both sides call it —
/// the daemon on the incoming [`Hello`](Handshake::Hello)'s `proto` (to choose
/// [`Welcome`](Handshake::Welcome) vs [`Reject`](Handshake::Reject)), the client
/// on the returned [`Welcome`](Handshake::Welcome)'s `proto`.
pub(crate) fn check_proto(theirs: u32) -> Result<(), ProtoError> {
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

    /// Round-trip an event frame through the wire and back, asserting equality.
    fn round_trip_event(ev: Event) {
        let frame = Frame::Event(ev);
        let line = to_line(&frame);
        // A JSONL line must never contain an interior newline.
        assert!(!line.contains('\n'), "line has interior newline: {line}");
        let back: Frame = from_line(&line).unwrap();
        assert_eq!(frame, back);
    }

    #[test]
    fn every_event_variant_round_trips() {
        // The 1:1 map with the per-service `Reporter` methods — all carrying variants
        // round-trip losslessly through `Frame::Event`, proving the vocabulary is
        // complete and self-consistent on the wire.
        let events = vec![
            Event::ServiceArmed {
                service: "a".into(),
            },
            Event::ServicePaused {
                service: "a".into(),
                paused: true,
            },
            Event::ServiceStopping {
                service: "a".into(),
            },
            // A queue wait, on the namespaced lane the resolver stamps, then the check
            // window a claim-bearing beat brackets its vendor call with — whose open is
            // also that wait's close.
            Event::ServiceQueued {
                service: "a".into(),
                queue: "ops.heavy".into(),
            },
            Event::ServiceChecking {
                service: "a".into(),
            },
            Event::ServiceCheckDone {
                service: "a".into(),
            },
            Event::RunStarted {
                service: "a".into(),
            },
            Event::StepEntered {
                service: "a".into(),
                breadcrumb: "in_worktree".into(),
            },
            Event::RunOk {
                service: "a".into(),
                elapsed_ms: 29,
            },
            Event::RunFailed {
                service: "a".into(),
                reason: "boom".into(),
                elapsed_ms: 7,
            },
            Event::AgentFinished {
                service: "a".into(),
                turns: Some(3),
                tokens: Some(20_078),
                cost: Some(0.05),
            },
            Event::ServiceError {
                service: "a".into(),
                reason: "board unreachable".into(),
            },
            Event::ServiceCrashed {
                service: "a".into(),
                reason: "on_start faulted".into(),
                poisoned: false,
            },
            // The poisoned force-abandon rides the same event with `poisoned: true`.
            Event::ServiceCrashed {
                service: "a".into(),
                reason: "force-stopped".into(),
                poisoned: true,
            },
            // The live next-run re-anchor carries the remaining ms (ADR-0070 §2)…
            Event::ServiceNextRun {
                service: "a".into(),
                next_ms: Some(22_000),
            },
            // …and a `None` clear omits the key from the wire.
            Event::ServiceNextRun {
                service: "a".into(),
                next_ms: None,
            },
        ];
        // Every per-service `Reporter` method has a carrying wire variant here (the abandon
        // reuses `ServiceCrashed`, and `service_next_run` now carries a live re-anchor);
        // the daemon-wide drain edge rides `Meta::Quitting`.
        assert_eq!(events.len(), 16);
        for ev in events {
            round_trip_event(ev);
        }
    }

    #[test]
    fn meta_quitting_wire_tag_and_round_trips() {
        // The drain announcement is a bare `Meta` unit variant tagged `quitting` — an
        // additive frame an older client decodes to `Meta::Unknown` (so no PROTO_VERSION
        // bump). Lock its exact spelling and its lossless round-trip.
        let quitting = Frame::Meta(Meta::Quitting);
        let line = to_line(&quitting);
        assert_eq!(line, r#"{"type":"meta","meta":"quitting"}"#);
        assert_eq!(from_line::<Frame>(&line).unwrap(), quitting);
    }

    #[test]
    fn meta_control_no_op_wire_tag_and_round_trips() {
        // The losing branch of the client's optimistic edge: one `service` field, tagged
        // `control_no_op`, additive (an older client decodes `Meta::Unknown` and keeps
        // today's wedge — no PROTO_VERSION bump). A packaged name, the shape the report
        // was filed against, so the tag survives a dotted `pkg.name` in the payload.
        let no_op = Frame::Meta(Meta::ControlNoOp {
            service: "lunchbox.develop".to_string(),
        });
        let line = to_line(&no_op);
        assert_eq!(
            line,
            r#"{"type":"meta","meta":"control_no_op","service":"lunchbox.develop"}"#
        );
        assert_eq!(from_line::<Frame>(&line).unwrap(), no_op);
    }

    #[test]
    fn meta_control_refused_wire_tag_and_round_trips() {
        // A quitting daemon's per-service refusal, addressed to the issuing client: the
        // service and the sentence to show, tagged `control_refused`, additive (an older
        // client decodes `Meta::Unknown` — no PROTO_VERSION bump). A namespaced pool copy,
        // the shape a quit refuses most (`afkd.develop.1` mid-quit).
        let refused = Frame::Meta(Meta::ControlRefused {
            service: "afkd.develop.1".to_string(),
            message: "The daemon is shutting down".to_string(),
        });
        let line = to_line(&refused);
        assert_eq!(
            line,
            r#"{"type":"meta","meta":"control_refused","service":"afkd.develop.1","message":"The daemon is shutting down"}"#
        );
        assert_eq!(from_line::<Frame>(&line).unwrap(), refused);
    }

    #[test]
    fn meta_dropped_wire_tag_and_round_trips() {
        // The out-of-band card drop: one `service` field, tagged `dropped`, additive (an
        // older client decodes it to `Meta::Unknown` — the mechanism
        // `unknown_meta_tag_decodes_to_the_catch_all` pins — so no PROTO_VERSION bump).
        // A packaged name, the shape a real orphan carries (`older.chore` sat under a
        // `gamla` group header on the dashboard that reported this), so the tag survives a
        // dotted `pkg.name` in the payload.
        let dropped = Frame::Meta(Meta::Dropped {
            service: "older.chore".to_string(),
        });
        let line = to_line(&dropped);
        assert_eq!(
            line,
            r#"{"type":"meta","meta":"dropped","service":"older.chore"}"#
        );
        assert_eq!(from_line::<Frame>(&line).unwrap(), dropped);
    }

    #[test]
    fn meta_spawned_wire_tag_and_round_trips_and_is_ignored_by_an_older_client() {
        // The out-of-band card **mint**: a whole `ServiceState` plus the pool-spliced order,
        // tagged `spawned`. Additive, so `PROTO_VERSION` does not move and a client that
        // never heard of the tag decodes it to `Meta::Unknown` and ignores it (§3 skew).
        // The payload is a real minted copy — a packaged base, so the package's `.` and the
        // `.1` suffix both survive the tag, and a wide CJK icon so no field is silently ASCII.
        let bare: ServiceState =
            from_line(r#"{"name":"媒体.ingest.1","state":"starting"}"#).unwrap();
        let service = ServiceState {
            trigger_label: "Kanban".to_string(),
            trigger_detail: "poll 30s".to_string(),
            icon: "🈶".to_string(),
            group: "媒体".to_string(),
            is_poller: true,
            ..bare
        };
        let spawned = Frame::Meta(Meta::Spawned {
            service: Box::new(service.clone()),
            order: vec![
                "媒体.ingest".to_string(),
                "媒体.ingest.1".to_string(),
                "zulu".to_string(),
            ],
        });
        let line = to_line(&spawned);
        assert!(
            line.starts_with(
                r#"{"type":"meta","meta":"spawned","service":{"name":"媒体.ingest.1""#
            ),
            "the tag and the carried seed lead the frame: {line}"
        );
        assert!(
            line.contains(r#""order":["媒体.ingest","媒体.ingest.1","zulu"]"#),
            "the spliced order rides the frame: {line}"
        );
        assert_eq!(from_line::<Frame>(&line).unwrap(), spawned);

        // The skew half, over the *same* line: strip the tag an older client never learned
        // and the frame still decodes — to the catch-all, ignored.
        let older = line.replace(r#""meta":"spawned""#, r#""meta":"future_meta""#);
        assert_eq!(
            from_line::<Frame>(&older).unwrap(),
            Frame::Meta(Meta::Unknown),
        );
        assert_eq!(
            PROTO_VERSION, 1,
            "an additive frame never bumps the version"
        );
    }

    #[test]
    fn snapshot_carries_the_drain_age_and_defaults_it_absent() {
        // The drain crosses as an **age**, not a flag: `Some(ms)` is the drain (the client
        // back-dates its `Quitting` stamp by it), and the key is omitted entirely when the
        // daemon is not draining — so no `quitting=false` + nonzero-age pair can exist on
        // the wire. A bare snapshot from a daemon that omits it decodes `None` (the
        // `#[serde(default)]` missing-field direction).
        let draining = Frame::Meta(Meta::Snapshot {
            services: Vec::new(),
            quitting_ms: Some(11_045),
            uptime_ms: 43_620_000,
            view: None,
        });
        let line = to_line(&draining);
        assert_eq!(
            line,
            r#"{"type":"meta","meta":"snapshot","services":[],"quitting_ms":11045,"uptime_ms":43620000}"#
        );
        assert_eq!(from_line::<Frame>(&line).unwrap(), draining);

        let bare = r#"{"type":"meta","meta":"snapshot","services":[]}"#;
        assert_eq!(
            from_line::<Frame>(bare).unwrap(),
            Frame::Meta(Meta::Snapshot {
                services: Vec::new(),
                quitting_ms: None,
                uptime_ms: 0,
                view: None,
            })
        );
    }

    #[test]
    fn event_wire_shape_is_pinned() {
        // The on-wire spelling of a representative event is locked exactly, so the
        // sibling-field shape (`type` + `event` + payload, the ADR §3 taxonomy)
        // cannot drift under the nested internal tagging.
        let line = to_line(&Frame::Event(Event::RunOk {
            service: "x".into(),
            elapsed_ms: 29,
        }));
        assert_eq!(
            line,
            r#"{"type":"event","event":"run_ok","service":"x","elapsed_ms":29}"#
        );
    }

    #[test]
    fn agent_finished_omits_absent_usage_fields() {
        // All-`None` usage omits every optional field from the wire (skip-if-none).
        let none = to_line(&Frame::Event(Event::AgentFinished {
            service: "x".into(),
            turns: None,
            tokens: None,
            cost: None,
        }));
        assert_eq!(
            none,
            r#"{"type":"event","event":"agent_finished","service":"x"}"#
        );
        // Present usage (including the f64 cost) round-trips.
        round_trip_event(Event::AgentFinished {
            service: "x".into(),
            turns: Some(1),
            tokens: Some(100),
            cost: Some(0.01),
        });
    }

    #[test]
    fn every_command_verb_round_trips() {
        for cmd in [
            Command::Start {
                service: "a".into(),
            },
            Command::Stop {
                service: "a".into(),
            },
            Command::Restart {
                service: "a".into(),
            },
            Command::Run {
                service: "a".into(),
            },
            Command::Abandon {
                service: "a".into(),
            },
            Command::Reload,
            Command::Status,
            Command::QueueCapacity {
                queue: "ops.媒体-gpu".into(),
                capacity: 3,
            },
        ] {
            let frame = Frame::Command(cmd.clone());
            let back: Frame = from_line(&to_line(&frame)).unwrap();
            assert_eq!(frame, back);
        }
    }

    #[test]
    fn the_lane_verb_and_its_answer_are_additive_and_no_version_bump() {
        // The `+`/`-` pair on the wire: an **absolute** target out, the lane's **effective**
        // capacity back. Both are additive variants, so an older peer decodes each to its
        // catch-all and ignores it, and `PROTO_VERSION` does **not** move — the rule
        // `Command::Abandon` and `Meta::Spawned` rode.
        //
        // Driven over a resolved, wide-glyph, packaged lane name, which is what a real
        // one looks like: the field is a canonical name the daemon computed, not an
        // operator's short spelling.
        //
        // The literals are the wire's frozen spelling: the variant and its field say capacity,
        // and the bytes still say `queue_parallelism` and `parallelism`, both ways.
        let lane = "ops.媒体-gpu";
        let command = Frame::Command(Command::QueueCapacity {
            queue: lane.into(),
            capacity: 3,
        });
        let line = to_line(&command);
        assert_eq!(
            line,
            r#"{"type":"command","command":"queue_parallelism","queue":"ops.媒体-gpu","parallelism":3}"#
        );
        assert_eq!(from_line::<Frame>(&line).unwrap(), command);

        let answer = Frame::Meta(Meta::QueueCapacity {
            queue: lane.into(),
            capacity: 1,
        });
        let line = to_line(&answer);
        assert_eq!(
            line,
            r#"{"type":"meta","meta":"queue_parallelism","queue":"ops.媒体-gpu","parallelism":1}"#
        );
        assert_eq!(from_line::<Frame>(&line).unwrap(), answer);

        // The skew direction that matters: an **older** peer knows neither tag, so each
        // decodes to the catch-all its enum owns and is ignored rather than faulting the
        // connection (§3). Spelled as the tag an older build would meet — the same line
        // above, read by a decoder whose vocabulary predates it — which is exactly what
        // `Unknown` models.
        assert_eq!(
            from_line::<Frame>(
                r#"{"type":"command","command":"queue_parallelism_v2","queue":"heavy","parallelism":3}"#
            )
            .unwrap(),
            Frame::Command(Command::Unknown)
        );
        assert_eq!(
            from_line::<Frame>(
                r#"{"type":"meta","meta":"queue_parallelism_v2","queue":"heavy","parallelism":3}"#
            )
            .unwrap(),
            Frame::Meta(Meta::Unknown)
        );
        assert_eq!(
            PROTO_VERSION, 1,
            "both lane variants are additive — no version bump"
        );
    }

    #[test]
    fn a_host_load_frame_round_trips_and_is_additive() {
        // The periodic telemetry frame (ADR-0080), over a reading no test machine could
        // produce — a saturated CPU on a 7 TiB box moving GiB/s — so the five fields are
        // pinned to their own key by value rather than by a plausible-looking coincidence.
        let load = Frame::Meta(Meta::HostLoad {
            cpu_pct: 100,
            mem_used: 7 * 1024 * 1024 * 1024 * 1024,
            mem_total: 8 * 1024 * 1024 * 1024 * 1024,
            rx_bps: 3 * 1024 * 1024 * 1024,
            tx_bps: 0,
        });
        let line = to_line(&load);
        assert_eq!(
            line,
            r#"{"type":"meta","meta":"host_load","cpu_pct":100,"mem_used":7696581394432,"mem_total":8796093022208,"rx_bps":3221225472,"tx_bps":0}"#
        );
        assert_eq!(from_line::<Frame>(&line).unwrap(), load);

        // The skew direction that matters: an **older** peer does not know the tag, so it
        // decodes to `Meta::Unknown` and ignores the frame rather than faulting the
        // connection (§3, the mechanism `unknown_meta_tag_decodes_to_the_catch_all` pins).
        // Spelled as the tag such a build would meet.
        assert_eq!(
            from_line::<Frame>(
                r#"{"type":"meta","meta":"host_load_v2","cpu_pct":38,"mem_used":1,"mem_total":2,"rx_bps":3,"tx_bps":4}"#
            )
            .unwrap(),
            Frame::Meta(Meta::Unknown)
        );
        assert_eq!(
            PROTO_VERSION, 1,
            "the host-load frame is additive — no version bump"
        );
    }

    #[test]
    fn command_status_wire_tag_and_round_trips() {
        // The status query is a bare unit variant tagged `status` and carries nothing —
        // it names no service, because it asks about the whole daemon. Additive, so an
        // older daemon decodes it to `Command::Unknown` (the mechanism
        // `unknown_command_tag_decodes_to_the_catch_all` pins) and the asking client times
        // out honestly; `PROTO_VERSION` does **not** move.
        let query = Frame::Command(Command::Status);
        let line = to_line(&query);
        assert_eq!(line, r#"{"type":"command","command":"status"}"#);
        assert_eq!(from_line::<Frame>(&line).unwrap(), query);
        assert_eq!(
            PROTO_VERSION, 1,
            "the status query is additive — no version bump"
        );
    }

    #[test]
    fn meta_status_wire_tag_and_round_trips() {
        // The answer: the daemon's own status document plus the daemon's clock. Additive,
        // so an older client decodes it to `Meta::Unknown` and ignores it (the mechanism
        // `unknown_meta_tag_decodes_to_the_catch_all` pins) — no PROTO_VERSION bump. Driven
        // over a **realistic** document — packaged names, a unicode breadcrumb, an
        // embedded quote and a backslash in a last-error — because the payload is JSON
        // *inside* JSON and a `foo`/`bar` fixture would miss the escaping entirely.
        let document = r#"{"pid":8123,"config_path":"/h/.config/afkd/afkd.conf","started_ms":1756900000000,"updated_ms":1756908000000,"exited_ms":null,"exit_reason":null,"services":[{"name":"lunchbox.develop","state":"busy","runs":12,"failures":0,"errors":0,"breadcrumb":"claim card · München","last_error":null,"last_run":null,"tokens":184320,"turns":9,"cost":4.02,"busy_ms":2463000,"run_started_ms":1756907000000},{"name":"noodles.discuss","state":"idle","runs":3,"failures":1,"errors":0,"breadcrumb":null,"last_error":"run_cmd `sh -c \"echo \\\"boom\\\"\"` failed","last_run":{"at_ms":1756907992000,"outcome":"ok","duration_ms":372000},"tokens":0,"turns":0,"cost":0.92,"busy_ms":372000,"run_started_ms":null}]}"#;
        let answer = Frame::Meta(Meta::Status {
            json: document.to_string(),
            now_ms: 1_756_908_000_000,
        });
        let line = to_line(&answer);
        assert!(
            line.starts_with(r#"{"type":"meta","meta":"status","json":"#),
            "the tag and field order: {line}"
        );
        assert!(
            line.ends_with(r#","now_ms":1756908000000}"#),
            "the daemon's clock rides along: {line}"
        );
        // The whole document survives the nesting byte for byte — quotes, backslashes and
        // the non-ASCII breadcrumb alike.
        let back = from_line::<Frame>(&line).unwrap();
        assert_eq!(back, answer);
        let Frame::Meta(Meta::Status { json, .. }) = back else {
            panic!("the frame decodes as the status answer");
        };
        assert_eq!(json, document);
        assert!(
            serde_json::from_str::<serde_json::Value>(&json).is_ok(),
            "the payload is still parseable JSON after the round trip"
        );
    }

    #[test]
    fn abandon_and_run_are_tagged_and_the_retired_tags_are_unknown() {
        // ADR-0083 §1.4 renamed `fire` to `run` and folded `force` into `stop --abandon`
        // with no alias (ADR-0069): each serializes under its new tag with just a `service`,
        // an old peer's `fire`/`force` decodes to the `Unknown` catch-all like any other
        // tag it does not know, and `PROTO_VERSION` does **not** move.
        let service = "ops.媒体-nightly";
        assert_eq!(
            to_line(&Frame::Command(Command::Abandon {
                service: service.into(),
            })),
            format!(r#"{{"type":"command","command":"abandon","service":"{service}"}}"#)
        );
        assert_eq!(
            to_line(&Frame::Command(Command::Run {
                service: service.into(),
            })),
            format!(r#"{{"type":"command","command":"run","service":"{service}"}}"#)
        );
        for retired in ["fire", "force"] {
            let line = format!(r#"{{"type":"command","command":"{retired}","service":"web"}}"#);
            assert_eq!(
                from_line::<Frame>(&line).unwrap(),
                Frame::Command(Command::Unknown),
                "`{retired}` is no longer a command tag"
            );
        }
        assert_eq!(PROTO_VERSION, 1, "a pre-1.0 rename moves no version");
    }

    #[test]
    fn the_run_events_are_tagged_and_the_retired_fire_tags_are_unknown() {
        // ADR-0083 §1.4 moved the run-boundary events off the retired verb with no alias
        // (ADR-0069): each new tag round-trips byte-exact, and an older peer's `fire_*` /
        // `service_next_fire` decodes to the `Unknown` catch-all like any tag it does not know.
        let service = "lunchbox.デプロイ";
        let reason = "exit status 1\nstderr: 権限がありません — /srv/デプロイ/run.sh";
        for (event, tag) in [
            (
                Event::RunStarted {
                    service: service.into(),
                },
                "run_started",
            ),
            (
                Event::RunOk {
                    service: service.into(),
                    elapsed_ms: 1_234,
                },
                "run_ok",
            ),
            (
                Event::RunFailed {
                    service: service.into(),
                    reason: reason.into(),
                    elapsed_ms: 987,
                },
                "run_failed",
            ),
            (
                Event::ServiceNextRun {
                    service: service.into(),
                    next_ms: Some(59_000),
                },
                "service_next_run",
            ),
        ] {
            let line = to_line(&Frame::Event(event.clone()));
            assert!(
                line.starts_with(&format!(r#"{{"type":"event","event":"{tag}","#)),
                "`{tag}` is the wire tag: {line}"
            );
            assert_eq!(from_line::<Frame>(&line).unwrap(), Frame::Event(event));
        }
        for retired in [
            "fire_started",
            "fire_ok",
            "fire_failed",
            "service_next_fire",
        ] {
            let line = format!(
                r#"{{"type":"event","event":"{retired}","service":"{service}","elapsed_ms":1234,"reason":"boom","next_ms":59000}}"#
            );
            assert_eq!(
                from_line::<Frame>(&line).unwrap(),
                Frame::Event(Event::Unknown),
                "`{retired}` is no longer an event tag"
            );
        }
    }

    #[test]
    fn poisoned_defaults_false_on_an_older_frame() {
        // Both carriers of the poison bit — the live `ServiceCrashed` event and the durable
        // `ServiceState` snapshot field — are `#[serde(default)]`, so an older daemon's frame
        // (no `poisoned` key) decodes to a plain, re-armable `false` (Decision 4, blocking #2).
        let frame: Frame = from_line(
            r#"{"type":"event","event":"service_crashed","service":"web","reason":"boom"}"#,
        )
        .unwrap();
        assert!(
            matches!(
                frame,
                Frame::Event(Event::ServiceCrashed {
                    poisoned: false,
                    ..
                })
            ),
            "an older ServiceCrashed decodes poisoned=false"
        );
        // A bare snapshot entry (no `poisoned` key) decodes to `false` too.
        let state: ServiceState = from_line(r#"{"name":"web","state":"crashed"}"#).unwrap();
        assert!(
            !state.poisoned,
            "an older snapshot entry decodes poisoned=false"
        );
        // And a `poisoned: true` snapshot entry round-trips (the reconnect-re-seed path).
        let poisoned = ServiceState {
            poisoned: true,
            ..state
        };
        let back: ServiceState = from_line(&to_line(&poisoned)).unwrap();
        assert!(back.poisoned, "a poisoned snapshot entry round-trips true");
    }

    #[test]
    fn reload_carries_no_service() {
        // The daemon-level reload verb is global — it serializes with no `service` key
        // and no config payload (§2: recipe-free, nothing on the wire but the verb).
        let line = to_line(&Frame::Command(Command::Reload));
        assert_eq!(line, r#"{"type":"command","command":"reload"}"#);
        assert!(!line.contains("service"));
    }

    #[test]
    fn handshake_frames_round_trip_with_pinned_spellings() {
        // Hello without a password omits the field.
        let hello = to_line(&Handshake::Hello {
            proto: PROTO_VERSION,
            password: None,
        });
        assert_eq!(hello, r#"{"afkd":"hello","proto":1}"#);
        // Hello with a password carries it.
        let hello_pw = Handshake::Hello {
            proto: PROTO_VERSION,
            password: Some("hunter2".into()),
        };
        assert_eq!(
            from_line::<Handshake>(&to_line(&hello_pw)).unwrap(),
            hello_pw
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
        // unauthenticated TCP attach from the local UDS one (§6 amendment).
        assert_eq!(
            to_line(&Handshake::Welcome {
                proto: PROTO_VERSION,
                daemon: "0.1.0".into(),
                auth: Auth::Open,
            }),
            r#"{"afkd":"welcome","proto":1,"daemon":"0.1.0","auth":"open"}"#
        );
        // The auth challenge (§3's reserved shape, §6 amendment) carries only the proto.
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
    fn an_unknown_handshake_tag_decodes_to_the_catch_all() {
        // §3 skew rule, now true of the handshake family too: a newer daemon's additive
        // `afkd` tag decodes to `Handshake::Unknown` rather than faulting the READ — which
        // is what lets an old client stop with "unexpected handshake reply" instead of
        // misclassifying the reply as a transport fault and spinning in the reconnect loop.
        // Extra fields on the unknown tag are ignored, as everywhere else.
        assert_eq!(
            from_line::<Handshake>(r#"{"afkd":"biometric_challenge","proto":1,"nonce":"abc"}"#)
                .unwrap(),
            Handshake::Unknown
        );
        // A missing tag is still a read fault — the catch-all covers unknown tags, not
        // malformed frames.
        assert!(from_line::<Handshake>(r#"{"proto":1}"#).is_err());
    }

    #[test]
    fn meta_snapshot_and_error_round_trip() {
        let snapshot = Frame::Meta(Meta::Snapshot {
            services: vec![
                ServiceState {
                    name: "web".into(),
                    state: "armed".into(),
                    trigger_label: "Every 30s".into(),
                    trigger_detail: "interval · every 30s".into(),
                    // A non-empty structured trigger survives the round-trip intact.
                    trigger_fields: vec![("every".into(), "30s".into())],
                    confined: true,
                    busy_ms: 0,
                    group: "web.conf".into(),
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
                },
                ServiceState {
                    name: "worker".into(),
                    state: "busy".into(),
                    trigger_label: "Filesystem".into(),
                    trigger_detail: "fswatch · paths src".into(),
                    trigger_fields: Vec::new(),
                    confined: false,
                    busy_ms: 4200,
                    group: "workers.conf".into(),
                    icon: String::new(),
                    description: String::new(),
                    queue: String::new(),
                    queue_priority: String::new(),
                    queue_capacity: None,
                    orphan: true,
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
                },
            ],
            quitting_ms: None,
            uptime_ms: 3_600_000,
            view: None,
        });
        assert_eq!(from_line::<Frame>(&to_line(&snapshot)).unwrap(), snapshot);
        let err = Frame::Meta(Meta::Error {
            message: "no such service".into(),
        });
        assert_eq!(from_line::<Frame>(&to_line(&err)).unwrap(), err);
        // A bare (no-change / failed) reload carries no verdicts — the three vecs
        // are skipped from the wire — but it **does** spell its `outcome`, which is the
        // only thing distinguishing the two on the wire at all (their verdict lists are
        // both empty). The pinned line is the pre-outcome one with that single key
        // inserted, and nothing else moved: that is what "purely additive" means at the
        // byte level, and why `PROTO_VERSION` stands still.
        let bare = Frame::Meta(Meta::reloaded(
            ReloadOutcome::Applied,
            "config reloaded (1 change(s) applied)".into(),
        ));
        let bare_line = to_line(&bare);
        assert_eq!(
            bare_line,
            r#"{"type":"meta","meta":"reloaded","message":"config reloaded (1 change(s) applied)","outcome":"applied"}"#
        );
        assert_eq!(from_line::<Frame>(&bare_line).unwrap(), bare);
        // The failed twin: the same shape but for the one key, so a client that read only
        // the prose could never have told them apart.
        let failed = Frame::Meta(Meta::reloaded(
            ReloadOutcome::Failed,
            "config reloaded (1 change(s) applied)".into(),
        ));
        assert_eq!(
            to_line(&failed),
            bare_line.replace(r#""outcome":"applied""#, r#""outcome":"failed""#),
            "the two outcomes part on exactly one key"
        );
        assert_eq!(from_line::<Frame>(&to_line(&failed)).unwrap(), failed);
        // An applied reload carries its per-service verdicts: an added service with
        // its full seed metadata, a changed service with its fresh metadata, plus
        // orphaned/adopted/dropped names.
        let rich = Frame::Meta(Meta::Reloaded {
            message: "config reloaded (3 change(s) applied)".into(),
            outcome: ReloadOutcome::Applied,
            added: vec![ServiceState {
                name: "web".into(),
                state: "starting".into(),
                trigger_label: "Every 1h".into(),
                trigger_detail: "interval · every 1h".into(),
                trigger_fields: Vec::new(),
                confined: true,
                busy_ms: 0,
                group: "web.conf".into(),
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
            }],
            changed: vec![ServiceState {
                name: "api".into(),
                state: "armed".into(),
                trigger_label: "Every 2h".into(),
                trigger_detail: "interval · every 2h".into(),
                trigger_fields: Vec::new(),
                confined: false,
                busy_ms: 0,
                group: "new".into(),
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
            }],
            orphaned: vec!["worker".into()],
            adopted: vec!["cron".into()],
            dropped: vec!["ghost".into()],
            stale: Vec::new(),
            order: Vec::new(),
            warnings: Vec::new(),
        });
        assert_eq!(from_line::<Frame>(&to_line(&rich)).unwrap(), rich);
    }

    #[test]
    fn a_reload_without_changed_omits_the_key_and_decodes_on_an_older_client() {
        // `changed` is `#[serde(default, skip_serializing_if)]`: a reload that carries
        // no changed services never spells the key (so an older client that predates it
        // sees a shape it already understood), and a wire line missing the key still
        // decodes to an empty `changed` (the additive forward-compat rule, both directions).
        let no_changed = Frame::Meta(Meta::Reloaded {
            message: "config reloaded (1 change(s) applied)".into(),
            outcome: ReloadOutcome::Applied,
            added: Vec::new(),
            changed: Vec::new(),
            orphaned: vec!["worker".into()],
            adopted: Vec::new(),
            dropped: Vec::new(),
            stale: Vec::new(),
            order: Vec::new(),
            warnings: Vec::new(),
        });
        let line = to_line(&no_changed);
        assert!(
            !line.contains("changed"),
            "an empty `changed` must not be serialized; got {line}"
        );
        assert!(
            !line.contains("dropped"),
            "an empty `dropped` must not be serialized; got {line}"
        );
        assert_eq!(from_line::<Frame>(&line).unwrap(), no_changed);
    }

    #[test]
    fn a_reloads_warnings_ride_the_wire_only_when_present() {
        // `warnings` is additive like the verdicts beside it: spelled when the loaded config
        // raised any — each the finished `ConfigWarning` line, wide-unicode path, `→` fix and
        // all, crossing byte-for-byte — never spelled when it raised none, and decoded to none
        // from an older daemon that predates the key.
        let mut warned = Meta::reloaded(
            ReloadOutcome::Applied,
            "Config reloaded (no changes)".into(),
        );
        if let Meta::Reloaded { warnings, .. } = &mut warned {
            *warnings = crate::parity::reload_warnings();
        }
        let warned = Frame::Meta(warned);
        let line = to_line(&warned);
        assert!(
            line.contains(r#""warnings":["#),
            "the key is spelled: {line}"
        );
        assert!(line.contains("サービス") && line.contains("→"), "{line}");
        assert_eq!(from_line::<Frame>(&line).unwrap(), warned);

        let quiet = Frame::Meta(Meta::reloaded(
            ReloadOutcome::Applied,
            "Config reloaded (no changes)".into(),
        ));
        let line = to_line(&quiet);
        assert!(
            !line.contains("warnings"),
            "an empty `warnings` must not be serialized; got {line}"
        );
        assert_eq!(from_line::<Frame>(&line).unwrap(), quiet);

        let old = r#"{"type":"meta","meta":"reloaded","message":"Config reloaded (no changes)","outcome":"applied"}"#;
        assert!(matches!(
            from_line::<Frame>(old).unwrap(),
            Frame::Meta(Meta::Reloaded { warnings, .. }) if warnings.is_empty()
        ));
    }

    #[test]
    fn a_reload_frame_without_an_outcome_decodes_as_unknown() {
        // The **older-daemon** direction of the outcome field (§3 skew). A pre-change daemon
        // spells no `outcome` key at all, so `#[serde(default)]` decides what that silence
        // means — and it must not mean success, or a scripted `afkd reload` would exit 0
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
        assert_eq!(orphaned, vec!["older.chore".to_string()]);
        assert_eq!(order, vec!["grp.b".to_string(), "München.清理".to_string()]);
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
        // service now omits it entirely.
        //
        // `None` must serialize as an **absent key**, not as `null`: an absent key is
        // byte-for-byte what a daemon predating the field already sends, so a peer still
        // decoding into the old `#[serde(default)] u32` reads `0` and lives, where a `null`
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
            icon: String::new(),
            description: String::new(),
            queue: queue.into(),
            queue_priority: "high".into(),
            queue_capacity: capacity,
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
        let lane = "ops.媒体-gpu";

        let absent = to_line(&state(lane, None));
        assert!(
            !absent.contains("queue_parallelism"),
            "`None` must go out as an absent key, not a `null`: {absent}"
        );
        // A capacity — including **zero**, which is a capacity and not silence (ADR-0079 §2h) —
        // spells the plain number the old `u32` spelled, under the key's frozen wire spelling.
        for (capacity, pinned) in [
            (Some(0), r#""queue_parallelism":0"#),
            (Some(3), r#""queue_parallelism":3"#),
            (
                Some(afkd_lang::MAX_QUEUE_CAPACITY as u32),
                r#""queue_parallelism":32"#,
            ),
        ] {
            let line = to_line(&state(lane, capacity));
            assert!(line.contains(pinned), "{capacity:?} spelled as {line}");
            assert_eq!(
                from_line::<ServiceState>(&line).unwrap(),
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
        // exactly, so the seed field names (`trigger_label`/`trigger_detail`/`trigger_fields`/
        // `confined`/`busy_ms`/`group`/`icon`/`description`/`queue`/`queue_priority`/
        // `queue_parallelism`/`orphan`/`stale`/`is_poller`/`tokens`/
        // `cost`/`turns`/`poisoned`/`runs_total`/`run_failures_total`/`run_time_total_ms`/
        // `ok_run_time_total_ms`) — which a client seeds its dashboard from — cannot drift. The
        // four run-history counters are spelled apart from the in-flight `busy_ms` beside them,
        // so no reader can confuse a cumulative with the current run's elapsed.
        // A lane-less service still spells `"queue":""` — and, beside it, `"queue_priority":""`,
        // as an undescribed one still spells `"description":""` (the `group`/`icon` posture: no
        // `skip_serializing_if`), which is what the empty values below pin: spelling the key
        // rather than omitting it is what keeps `#[serde(default)]` purely additive, so
        // `PROTO_VERSION` stands still (ADR-0060 §3). The level sits directly after the lane
        // it qualifies, so the two read together on the wire. The lane's **capacity** takes
        // the opposite posture — it is `skip_serializing_if`-omitted, so this lane-less service
        // spells no `queue_parallelism` key at all, which is exactly the "the daemon sent none"
        // shape the info view renders as the bare lane. The key's own three shapes are pinned
        // by `a_lanes_capacity_is_optional_on_the_wire` below.
        let line = to_line(&Frame::Meta(Meta::Snapshot {
            services: vec![ServiceState {
                name: "web".into(),
                state: "busy".into(),
                trigger_label: "Every 30s".into(),
                trigger_detail: "interval · every 30s".into(),
                trigger_fields: vec![("every".into(), "30s".into())],
                confined: true,
                busy_ms: 4200,
                group: "web.conf".into(),
                icon: "🔹".into(),
                description: String::new(),
                queue: String::new(),
                queue_priority: String::new(),
                queue_capacity: None,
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
                runs_total: 41,
                run_failures_total: 3,
                run_time_total_ms: 9_512_000,
                ok_run_time_total_ms: 8_930_000,
            }],
            quitting_ms: None,
            uptime_ms: 3_600_000,
            view: None,
        }));
        assert_eq!(
            line,
            r#"{"type":"meta","meta":"snapshot","services":[{"name":"web","state":"busy","trigger_label":"Every 30s","trigger_detail":"interval · every 30s","trigger_fields":[["every","30s"]],"confined":true,"busy_ms":4200,"group":"web.conf","icon":"🔹","description":"","queue":"","queue_priority":"","orphan":true,"stale":false,"is_poller":false,"tokens":20078,"cost":0.05,"turns":3,"poisoned":false,"runs_total":41,"run_failures_total":3,"run_time_total_ms":9512000,"ok_run_time_total_ms":8930000}],"uptime_ms":3600000}"#
        );
        // The daemon uptime crosses the wire as a **duration** (`uptime_ms`), never a
        // wall-clock start timestamp — so a client can never subtract a daemon wall-time from
        // its own wall-time (the load-bearing no-cross-clock rule).
        assert!(
            line.contains("uptime_ms"),
            "the uptime duration is on the wire"
        );
        assert!(
            !line.contains("started_ms") && !line.contains("started_at"),
            "no wall-clock start timestamp crosses the wire; got {line}"
        );
        // A `None` next-run is omitted (`skip_serializing_if`), so a no-schedule /
        // stopped / in-flight service adds no key — the pinned shape above is unchanged.
        assert!(
            !line.contains("next_ms"),
            "an absent next-run adds no key; got {line}"
        );
        // A `None` idle-since is likewise omitted (`skip_serializing_if`), so a never-active
        // service adds no key — the pinned shape above is unchanged (its `last_activity_ms` is
        // `None`).
        assert!(
            !line.contains("last_activity_ms"),
            "an absent idle-since adds no key; got {line}"
        );
        // A `None` state age is likewise omitted (`skip_serializing_if`), so a service the
        // daemon holds no transition stamp for adds no key — the pinned shape above is
        // unchanged (its `state_ms` is `None`).
        assert!(
            !line.contains("state_ms"),
            "an absent state age adds no key; got {line}"
        );
    }

    #[test]
    fn a_present_next_ms_serializes_and_round_trips() {
        // An armed service's next-run countdown crosses as `"next_ms":<n>` (remaining
        // milliseconds, ADR-0070 §2) and decodes back to the same `Some`. The `None` case
        // (omitted key) is pinned by `snapshot_wire_shape_is_pinned` above.
        let snapshot = Frame::Meta(Meta::Snapshot {
            services: vec![ServiceState {
                name: "web".into(),
                state: "armed".into(),
                trigger_label: "Every 1h".into(),
                trigger_detail: "interval · every 1h".into(),
                trigger_fields: Vec::new(),
                confined: false,
                busy_ms: 0,
                group: "web.conf".into(),
                icon: String::new(),
                description: String::new(),
                queue: String::new(),
                queue_priority: String::new(),
                queue_capacity: None,
                orphan: false,
                stale: false,
                next_ms: Some(3_600_000),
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
            }],
            quitting_ms: None,
            uptime_ms: 0,
            view: None,
        });
        let line = to_line(&snapshot);
        assert!(
            line.contains(r#""next_ms":3600000"#),
            "a present next-run crosses as milliseconds; got {line}"
        );
        assert_eq!(from_line::<Frame>(&line).unwrap(), snapshot);
    }

    #[test]
    fn a_present_last_activity_ms_serializes_and_round_trips() {
        // A service that has emitted crosses its idle-since as `"last_activity_ms":<n>`
        // (remaining-style milliseconds, the `next_ms` posture) and decodes back to the same
        // `Some`. The `None` case (omitted key) is pinned by `snapshot_wire_shape_is_pinned`.
        let snapshot = Frame::Meta(Meta::Snapshot {
            services: vec![ServiceState {
                name: "web".into(),
                state: "armed".into(),
                trigger_label: "Every 1h".into(),
                trigger_detail: "interval · every 1h".into(),
                trigger_fields: Vec::new(),
                confined: false,
                busy_ms: 0,
                group: "web.conf".into(),
                icon: String::new(),
                description: String::new(),
                queue: String::new(),
                queue_priority: String::new(),
                queue_capacity: None,
                orphan: false,
                stale: false,
                next_ms: None,
                last_activity_ms: Some(300_000),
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
            }],
            quitting_ms: None,
            uptime_ms: 0,
            view: None,
        });
        let line = to_line(&snapshot);
        assert!(
            line.contains(r#""last_activity_ms":300000"#),
            "a present idle-since crosses as milliseconds; got {line}"
        );
        assert_eq!(from_line::<Frame>(&line).unwrap(), snapshot);
        // The older-daemon decode direction: a snapshot line with no `last_activity_ms` key
        // decodes to `None`, so the client falls back to the local mtime backfill.
        let older = r#"{"type":"meta","meta":"snapshot","services":[{"name":"web","state":"armed"}],"uptime_ms":0}"#;
        let Frame::Meta(Meta::Snapshot { services, .. }) = from_line::<Frame>(older).unwrap()
        else {
            panic!("expected a snapshot frame");
        };
        assert_eq!(services[0].last_activity_ms, None);
    }

    #[test]
    fn a_present_state_ms_serializes_and_round_trips() {
        // The `None` case (omitted key) is pinned by `snapshot_wire_shape_is_pinned`.
        let snapshot = Frame::Meta(Meta::Snapshot {
            services: vec![ServiceState {
                name: "noodles_dev".into(),
                state: "stopping".into(),
                trigger_label: "Every 1h".into(),
                trigger_detail: "interval · every 1h".into(),
                trigger_fields: Vec::new(),
                confined: false,
                busy_ms: 0,
                group: "web.conf".into(),
                icon: String::new(),
                description: String::new(),
                queue: String::new(),
                queue_priority: String::new(),
                queue_capacity: None,
                orphan: false,
                stale: false,
                next_ms: None,
                last_activity_ms: None,
                state_ms: Some(6_780_000),
                is_poller: false,
                tokens: 0,
                cost: 0.0,
                turns: 0,
                poisoned: false,
                runs_total: 0,
                run_failures_total: 0,
                run_time_total_ms: 0,
                ok_run_time_total_ms: 0,
            }],
            quitting_ms: None,
            uptime_ms: 0,
            view: None,
        });
        let line = to_line(&snapshot);
        assert!(
            line.contains(r#""state_ms":6780000"#),
            "a present state age crosses as milliseconds; got {line}"
        );
        assert_eq!(from_line::<Frame>(&line).unwrap(), snapshot);
        // The older-daemon decode direction: a snapshot line with no `state_ms` key decodes to
        // `None`, so the client falls back to the attach instant — today's behaviour.
        let older = r#"{"type":"meta","meta":"snapshot","services":[{"name":"web","state":"stopping"}],"uptime_ms":0}"#;
        let Frame::Meta(Meta::Snapshot { services, .. }) = from_line::<Frame>(older).unwrap()
        else {
            panic!("expected a snapshot frame");
        };
        assert_eq!(services[0].state_ms, None);
        // …and the older-*client* direction: a newer daemon's line carrying `state_ms` decodes
        // cleanly on a client whose struct lacks it — the crate does not `deny_unknown_fields`,
        // so an unknown key is ignored rather than faulting the frame (§3, both skew ways).
        let newer = r#"{"type":"meta","meta":"snapshot","services":[{"name":"web","state":"stopping","state_ms":6780000,"unknown_future_field":7}],"uptime_ms":0}"#;
        let Frame::Meta(Meta::Snapshot { services, .. }) = from_line::<Frame>(newer).unwrap()
        else {
            panic!("expected a snapshot frame");
        };
        assert_eq!(services[0].state_ms, Some(6_780_000));
    }

    #[test]
    fn a_view_frame_and_a_snapshots_view_round_trip_both_skew_ways() {
        // The fold state's wire shape (ADR-0066 amendment), over the names a real board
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
        });
        let line = to_line(&snapshot);
        assert_eq!(from_line::<Frame>(&line).unwrap(), snapshot);

        // (c) The older-daemon decode direction: a snapshot with no `view` key decodes to
        // `None`, which leaves the client at its boot default — the flat board (ADR-0066
        // amendment).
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
        // …and a *stale* blob still spelling the retired `flat` key decodes to that same flat
        // board: `ViewState` carries no `deny_unknown_fields`, so the dead key is ignored rather
        // than faulting the frame. No compat shim (ADR-0069) — the old spelling simply has no
        // meaning any more.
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
        // what a pre-amendment daemon does with the `view` line above (no version bump).
        assert_eq!(
            from_line::<Frame>(r#"{"type":"fold","expanded":["infra"]}"#).unwrap(),
            Frame::Unknown
        );
    }

    #[test]
    fn snapshot_from_an_older_daemon_defaults_the_new_fields() {
        // A bare `{name,state}` service entry from a pre-D1 daemon still decodes; the
        // seed fields default (empty strings, an empty `trigger_fields` vec so the info view
        // degrades to the flat trigger line, `false`, `busy_ms` `0`, `group` `""`,
        // `orphan` `false`, the cumulative usage `tokens`/`cost`/`turns` and the run-history
        // counters `runs_total`/`run_failures_total`/`run_time_total_ms`/`ok_run_time_total_ms`
        // all `0` — a client then falls back to its own session fold and the info view's
        // `Avg run time`/`Stats` read `n/a`, today's degraded-but-not-broken behaviour) — the additive
        // `#[serde(default)]` forward-compat rule, missing-field direction. A snapshot line
        // with no top-level `uptime_ms` likewise
        // decodes `0`, so the header falls back to the attach instant (no crash) — the same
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
                }],
                quitting_ms: None,
                uptime_ms: 0,
                view: None,
            })
        );

        // The true skew shape for the newest of those fields: a daemon that knows **lanes**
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
    fn unknown_fields_are_ignored() {
        // A known message with an extra field a newer peer added still decodes.
        let line =
            r#"{"type":"event","event":"run_ok","service":"x","elapsed_ms":29,"future":true}"#;
        assert_eq!(
            from_line::<Frame>(line).unwrap(),
            Frame::Event(Event::RunOk {
                service: "x".into(),
                elapsed_ms: 29,
            })
        );
    }

    #[test]
    fn unknown_message_type_decodes_to_the_catch_all() {
        // An unknown top-level `type` is ignored (decoded as `Frame::Unknown`).
        assert_eq!(
            from_line::<Frame>(r#"{"type":"quux","whatever":1}"#).unwrap(),
            Frame::Unknown
        );
    }

    #[test]
    fn unknown_event_tag_decodes_to_the_catch_all() {
        // An unknown inner `event` is ignored (decoded as `Event::Unknown`).
        assert_eq!(
            from_line::<Frame>(r#"{"type":"event","event":"future_thing","service":"x"}"#).unwrap(),
            Frame::Event(Event::Unknown)
        );
    }

    #[test]
    fn unknown_meta_tag_decodes_to_the_catch_all() {
        // A new daemon's unknown `meta` variant does not break an older client:
        // the frame decodes to `Meta::Unknown` rather than failing (§3 skew).
        assert_eq!(
            from_line::<Frame>(r#"{"type":"meta","meta":"future_meta"}"#).unwrap(),
            Frame::Meta(Meta::Unknown)
        );
    }

    #[test]
    fn unknown_command_tag_decodes_to_the_catch_all() {
        assert_eq!(
            from_line::<Frame>(r#"{"type":"command","command":"nuke","service":"x"}"#).unwrap(),
            Frame::Command(Command::Unknown)
        );
    }

    #[test]
    fn unknown_auth_decodes_to_the_catch_all() {
        // A newer daemon's unknown `auth` mechanism does not break an older client:
        // the whole `Welcome` frame still decodes, with `auth: Auth::Unknown`, rather
        // than faulting on the bare string (§3 skew rule).
        let welcome = from_line::<Handshake>(
            r#"{"afkd":"welcome","proto":1,"daemon":"0.1.0","auth":"biometric"}"#,
        )
        .unwrap();
        assert_eq!(
            welcome,
            Handshake::Welcome {
                proto: 1,
                daemon: "0.1.0".into(),
                auth: Auth::Unknown,
            }
        );
    }

    #[test]
    fn unknown_log_stream_decodes_to_the_catch_all() {
        // A newer daemon's unknown `stream` does not break an older client: the whole
        // `Log` frame still decodes, with `stream: LogStream::Unknown`, rather than
        // faulting on the bare string (§3 skew rule).
        let frame =
            from_line::<Frame>(r#"{"type":"log","service":"a","stream":"trace","line":"x"}"#)
                .unwrap();
        assert_eq!(
            frame,
            Frame::Log(Log {
                service: "a".into(),
                stream: LogStream::Unknown,
                line: "x".into(),
                node: None,
            })
        );
    }

    #[test]
    fn a_reason_with_a_newline_stays_one_line() {
        // A payload string containing a literal newline is escaped by serde, so the
        // JSONL one-line-per-message invariant holds.
        let line = to_line(&Frame::Event(Event::RunFailed {
            service: "x".into(),
            reason: "line one\nline two".into(),
            elapsed_ms: 5,
        }));
        assert!(!line.contains('\n'));
        assert!(line.contains(r"line one\nline two"));
        // And it still round-trips back to the embedded newline.
        assert_eq!(
            from_line::<Frame>(&line).unwrap(),
            Frame::Event(Event::RunFailed {
                service: "x".into(),
                reason: "line one\nline two".into(),
                elapsed_ms: 5,
            })
        );
    }

    #[test]
    fn malformed_line_is_a_decode_error() {
        // A non-JSON line surfaces as `ProtoError::Decode`, not a panic.
        let err = from_line::<Frame>("this is not json").unwrap_err();
        assert!(matches!(err, ProtoError::Decode(_)));
    }

    #[test]
    fn log_frame_round_trips() {
        // The fourth `type` (ADR-0063) carries losslessly through the wire and back,
        // for each stream — and now with the ADR-0068 `node` tag, when set.
        for stream in [LogStream::Stdout, LogStream::Stderr] {
            let frame = Frame::Log(Log {
                service: "deploy_stage".into(),
                stream,
                line: "> workflow coder - step 2/4 implement".into(),
                node: Some(7),
            });
            let line = to_line(&frame);
            assert!(!line.contains('\n'), "line has interior newline: {line}");
            assert!(line.contains(r#""node":7"#), "node rides the wire: {line}");
            assert_eq!(from_line::<Frame>(&line).unwrap(), frame);
        }
    }

    #[test]
    fn log_node_is_omitted_when_none_and_an_old_peer_decodes() {
        // A `None` node serializes with NO `node` key (additive, `skip_serializing_if`),
        // and a wire line written by an OLDER peer that never knew the field still decodes —
        // to `None` — so no `PROTO_VERSION` bump is needed (it is still 1).
        let none = to_line(&Frame::Log(Log {
            service: "a".into(),
            stream: LogStream::Stdout,
            line: "x".into(),
            node: None,
        }));
        assert!(!none.contains("node"), "no node key when None: {none}");
        // An old-peer line (no `node` at all) decodes to `node: None` (§3 skew rule).
        let old = r#"{"type":"log","service":"a","stream":"stdout","line":"x"}"#;
        assert_eq!(
            from_line::<Frame>(old).unwrap(),
            Frame::Log(Log {
                service: "a".into(),
                stream: LogStream::Stdout,
                line: "x".into(),
                node: None,
            })
        );
        assert_eq!(PROTO_VERSION, 1, "the field is additive — no version bump");
    }

    #[test]
    fn log_wire_shape_is_pinned() {
        // The on-wire spelling of a log frame is locked to the ADR §1 example exactly:
        // the `type` tag, the flattened struct fields in `service`/`stream`/`line`
        // order, so the shape a third-party client reads cannot drift.
        let line = to_line(&Frame::Log(Log {
            service: "deploy_stage".into(),
            stream: LogStream::Stdout,
            line: "> workflow coder - step 2/4 implement".into(),
            node: None,
        }));
        assert_eq!(
            line,
            r#"{"type":"log","service":"deploy_stage","stream":"stdout","line":"> workflow coder - step 2/4 implement"}"#
        );
    }

    #[test]
    fn log_stream_spellings_are_lowercase() {
        // The `stream` field spells lowercase `stdout`/`stderr` (the §1 example + the
        // `JsonSink` field), so the wire matches the engine's structured stream label.
        let out = to_line(&Frame::Log(Log {
            service: "a".into(),
            stream: LogStream::Stdout,
            line: "x".into(),
            node: None,
        }));
        assert!(out.contains(r#""stream":"stdout""#), "{out}");
        let err = to_line(&Frame::Log(Log {
            service: "a".into(),
            stream: LogStream::Stderr,
            line: "x".into(),
            node: None,
        }));
        assert!(err.contains(r#""stream":"stderr""#), "{err}");
    }

    #[test]
    fn log_line_with_a_newline_stays_one_line() {
        // An embedded newline in the `line` text is serde-escaped, so the JSONL
        // one-line-per-message invariant holds and it round-trips back.
        let frame = Frame::Log(Log {
            service: "a".into(),
            stream: LogStream::Stderr,
            line: "line one\nline two".into(),
            node: None,
        });
        let line = to_line(&frame);
        assert!(!line.contains('\n'));
        assert!(line.contains(r"line one\nline two"));
        assert_eq!(from_line::<Frame>(&line).unwrap(), frame);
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
    fn trace_frame_round_trips() {
        // Both events, carrying every optional, round-trip losslessly and stay one line
        // (the JSONL invariant): an `Opened` with a parented node + detail, and a `Closed`
        // carrying `out`/`cost`/`turns`/`tokens`.
        let opened = Frame::Trace(Trace {
            service: "deploy_stage".into(),
            event: TraceEvent::Opened {
                node: TraceNode {
                    id: 2,
                    parent: Some(1),
                    kind: NodeKind::Cmd,
                    label: "true".into(),
                    detail: "note".into(),
                },
                at: trace_stamp(),
            },
        });
        let closed = Frame::Trace(Trace {
            service: "deploy_stage".into(),
            event: TraceEvent::Closed {
                id: 2,
                status: NodeStatus::Ok,
                elapsed_ms: 128,
                out: Some(OutSize::Lines { n: 5 }),
                cost: Some(0.05),
                turns: Some(3),
                tokens: Some(2048),
            },
        });
        let relabeled = Frame::Trace(Trace {
            service: "deploy_stage".into(),
            event: TraceEvent::Relabeled {
                id: 2,
                // A label with a quote, a tab and wide/unicode chars: the round-trip must
                // stay one line, so the escaping is not cosmetic.
                label: "times 2/3 \"\u{90e8}\u{7f72}\"\tstep".into(),
            },
        });
        for frame in [opened, closed, relabeled] {
            let line = to_line(&frame);
            assert!(!line.contains('\n'), "line has interior newline: {line}");
            assert_eq!(from_line::<Frame>(&line).unwrap(), frame);
        }
    }

    #[test]
    fn trace_wire_shape_is_pinned() {
        // Lock the exact on-wire spelling of an `Opened` and a `Closed`, so the `type`/`op`/
        // `out` tag keys and every field name cannot drift under the nested internal tagging.
        let opened = to_line(&Frame::Trace(Trace {
            service: "svc".into(),
            event: TraceEvent::Opened {
                node: TraceNode {
                    id: 2,
                    parent: Some(1),
                    kind: NodeKind::Cmd,
                    label: "true".into(),
                    detail: "note".into(),
                },
                at: trace_stamp(),
            },
        }));
        assert_eq!(
            opened,
            r#"{"type":"trace","service":"svc","event":{"op":"opened","node":{"id":2,"parent":1,"kind":"cmd","label":"true","detail":"note"},"at":{"year":2026,"month":7,"day":14,"hour":9,"minute":30,"second":15,"millis":250}}}"#
        );
        let closed = to_line(&Frame::Trace(Trace {
            service: "svc".into(),
            event: TraceEvent::Closed {
                id: 2,
                status: NodeStatus::Ok,
                elapsed_ms: 128,
                out: Some(OutSize::Lines { n: 5 }),
                cost: Some(0.05),
                turns: Some(3),
                tokens: Some(2048),
            },
        }));
        assert_eq!(
            closed,
            r#"{"type":"trace","service":"svc","event":{"op":"closed","id":2,"status":"ok","elapsed_ms":128,"out":{"out":"lines","n":5},"cost":0.05,"turns":3,"tokens":2048}}"#
        );
        let relabeled = to_line(&Frame::Trace(Trace {
            service: "svc".into(),
            event: TraceEvent::Relabeled {
                id: 2,
                label: "times 2/3".into(),
            },
        }));
        assert_eq!(
            relabeled,
            r#"{"type":"trace","service":"svc","event":{"op":"relabeled","id":2,"label":"times 2/3"}}"#
        );
    }

    #[test]
    fn trace_opened_root_omits_parent_and_closed_omits_absent_usage() {
        // A root node (`parent: None`) drops the `parent` key; a bare `Closed` (all-`None`
        // usage, no `out`) drops every optional — the skip-if-none forward-compat rule.
        let root = to_line(&Frame::Trace(Trace {
            service: "svc".into(),
            event: TraceEvent::Opened {
                node: TraceNode {
                    id: 1,
                    parent: None,
                    kind: NodeKind::Workflow,
                    label: "wf".into(),
                    detail: String::new(),
                },
                at: trace_stamp(),
            },
        }));
        assert!(!root.contains("parent"), "a root omits parent: {root}");
        let bare = to_line(&Frame::Trace(Trace {
            service: "svc".into(),
            event: TraceEvent::Closed {
                id: 1,
                status: NodeStatus::Ok,
                elapsed_ms: 3,
                out: None,
                cost: None,
                turns: None,
                tokens: None,
            },
        }));
        assert_eq!(
            bare,
            r#"{"type":"trace","service":"svc","event":{"op":"closed","id":1,"status":"ok","elapsed_ms":3}}"#
        );
    }

    #[test]
    fn trace_out_size_variants_round_trip() {
        // Each `OutSize` shape crosses losslessly under its internal `out` tag.
        for out in [
            OutSize::Lines { n: 12 },
            OutSize::Bytes { n: 4096 },
            OutSize::Diff {
                added: 7,
                removed: 2,
            },
        ] {
            let frame = Frame::Trace(Trace {
                service: "svc".into(),
                event: TraceEvent::Closed {
                    id: 1,
                    status: NodeStatus::Failed,
                    elapsed_ms: 1,
                    out: Some(out),
                    cost: None,
                    turns: None,
                    tokens: None,
                },
            });
            assert_eq!(from_line::<Frame>(&to_line(&frame)).unwrap(), frame);
        }
    }

    #[test]
    fn trace_unknown_op_decodes_to_unknown() {
        // A newer daemon's unknown `op` decodes to `TraceEvent::Unknown` (§3 skew rule).
        assert_eq!(
            from_line::<Frame>(r#"{"type":"trace","service":"svc","event":{"op":"future"}}"#)
                .unwrap(),
            Frame::Trace(Trace {
                service: "svc".into(),
                event: TraceEvent::Unknown,
            })
        );
    }

    #[test]
    fn trace_unknown_kind_status_and_outsize_decode_to_unknown() {
        // An unknown `kind` string on an `Opened` node degrades to `NodeKind::Unknown`.
        let opened = from_line::<Frame>(
            r#"{"type":"trace","service":"svc","event":{"op":"opened","node":{"id":1,"kind":"future","label":"x"},"at":{"year":2026,"month":7,"day":14,"hour":9,"minute":30,"second":15,"millis":250}}}"#,
        )
        .unwrap();
        assert_eq!(
            opened,
            Frame::Trace(Trace {
                service: "svc".into(),
                event: TraceEvent::Opened {
                    node: TraceNode {
                        id: 1,
                        parent: None,
                        kind: NodeKind::Unknown,
                        label: "x".into(),
                        detail: String::new(),
                    },
                    at: trace_stamp(),
                },
            })
        );
        // An unknown `status` string and an unknown `out` tag both degrade to `Unknown`.
        let closed = from_line::<Frame>(
            r#"{"type":"trace","service":"svc","event":{"op":"closed","id":1,"status":"future","elapsed_ms":1,"out":{"out":"future","n":9}}}"#,
        )
        .unwrap();
        assert_eq!(
            closed,
            Frame::Trace(Trace {
                service: "svc".into(),
                event: TraceEvent::Closed {
                    id: 1,
                    status: NodeStatus::Unknown,
                    elapsed_ms: 1,
                    out: Some(OutSize::Unknown),
                    cost: None,
                    turns: None,
                    tokens: None,
                },
            })
        );
    }

    #[test]
    fn trace_unknown_field_is_ignored() {
        // An extra field a newer peer added on a known trace event still decodes (we never
        // set `deny_unknown_fields`).
        let line = r#"{"type":"trace","service":"svc","event":{"op":"closed","id":1,"status":"ok","elapsed_ms":1,"future":true}}"#;
        assert_eq!(
            from_line::<Frame>(line).unwrap(),
            Frame::Trace(Trace {
                service: "svc".into(),
                event: TraceEvent::Closed {
                    id: 1,
                    status: NodeStatus::Ok,
                    elapsed_ms: 1,
                    out: None,
                    cost: None,
                    turns: None,
                    tokens: None,
                },
            })
        );
    }

    #[test]
    fn trace_line_with_a_newline_stays_one_line() {
        // A `label`/`detail` carrying an embedded newline is serde-escaped, so the JSONL
        // one-line-per-message invariant holds and the frame round-trips back.
        let frame = Frame::Trace(Trace {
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
        });
        let line = to_line(&frame);
        assert!(!line.contains('\n'), "line has interior newline: {line}");
        assert!(line.contains(r"echo one\ntwo"));
        assert_eq!(from_line::<Frame>(&line).unwrap(), frame);
    }

    #[test]
    fn proto_version_is_still_one_and_an_older_peer_drops_a_trace_frame() {
        // AC#3: the trace frame is additive, so `PROTO_VERSION` does not bump — and an older
        // `top` (a decoder that predates the `Trace` variant) degrades a trace line to its
        // `Unknown` catch-all and drops it, rather than erroring. Modelled by a test-local
        // `FrameV0` that mirrors `Frame` *without* `Trace`.
        assert_eq!(PROTO_VERSION, 1);

        #[derive(Debug, PartialEq, Deserialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum FrameV0 {
            Event(Event),
            Log(Log),
            #[serde(other)]
            Unknown,
        }

        let line = to_line(&Frame::Trace(Trace {
            service: "svc".into(),
            event: TraceEvent::Opened {
                node: TraceNode {
                    id: 1,
                    parent: None,
                    kind: NodeKind::Workflow,
                    label: "wf".into(),
                    detail: String::new(),
                },
                at: trace_stamp(),
            },
        }));
        assert_eq!(from_line::<FrameV0>(&line).unwrap(), FrameV0::Unknown);
    }
}
