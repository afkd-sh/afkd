//! The `afkd top` client (ADR-0060 §1/§3/§7): attach to a running daemon's local
//! control socket, seed the afkd-tui dashboard from the attach snapshot, fold the
//! wire event + log stream into that same model, and send the operator-subset
//! controls back over the wire.
//!
//! This is the **client** half of the client/server split — the mirror of
//! [`crate::host`]. It is a **pure observer** (ADR-0060 §1): `q`/`Ctrl-C` detach the
//! client (exit 0) without ever draining the daemon. A daemon that goes away
//! **mid-session** is not a client failure either — the dashboard holds, shows a
//! disconnected banner, and reconnects when the daemon comes back (a full handshake,
//! the proto re-checked, then a fresh snapshot reseed). The only failure exits are
//! *no-daemon-at-startup* (a clear pointer at how to start one) and an *incompatible
//! daemon on re-attach* — both exit 1. A daemon self-update / restart (the `afkd_quit`
//! flow) is thus survivable, not fatal.
//!
//! The heavy lifting is reused, not re-implemented: the dashboard model, its fold
//! reducer, and the terminal shell are the **same** [`afkd_tui`] surface — the live
//! dashboard now attaches from this client rather than an in-process TUI (ADR-0060
//! [D3]); the log fold reuses the tested [`afkd_tui::log_channel`] `ChannelLogSink`
//! path. What is client-specific is the
//! wire seam — the handshake, the reader thread, and the two testable decision
//! halves ([`top_command`] / [`dispatch_top_control`]) plus the small pure
//! conversions ([`badge_from_state`] / [`event_to_service_event`]).
//!
//! **Local by default, remote over TCP when configured (ADR-0060 §7).** With no argument
//! `afkd top` attaches to the default local UDS the daemon binds ([`crate::socket_path`]),
//! or to the client `top { endpoint }` default; `afkd @<ip:port> top` (or a `top { endpoint }`
//! address) attaches over TCP, supplying the password from `top { password }` or an
//! interactive no-echo prompt (§6). The UDS never uses a password (local trust).

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use afkd_engine::log::{LogSink, LogStream as EngineLogStream};
use afkd_engine::logclock::StampTime;
use afkd_engine::trace::{
    NodeKind as EngineNodeKind, NodeStatus as EngineNodeStatus, OutSize as EngineOutSize,
    TraceEvent as EngineTraceEvent, TraceNode as EngineTraceNode,
};
use afkd_engine::wallclock::WallClock;
use afkd_lang::{Config, TopSetting};
use afkd_system::{SystemLogClock, SystemWallClock};
use afkd_tui::palette::{self, Palette};
use afkd_tui::{
    Ack, Badge, CardModel, ConfirmVerb, Control, DashboardModel, HostLoad, KeyContext, LogLine,
    Notice, PendingConfirm, Refusal, ServiceEvent, ServiceSpec, Shell, Verb, ViewState,
};

use crate::endpoint::with_default_port;
use crate::host::ControlStream;
use crate::proto::{
    self, Command, Event, Frame, Handshake, LogStream, Meta, NodeKind, NodeStatus, OutSize,
    ServiceState, Trace, TraceEvent, TraceNode, TraceStamp, PROTO_VERSION,
};
use crate::{default_config_path, socket_path, DefaultConfigPathError, Outcome};

/// Where `afkd top` attaches: the default local UDS (path) or a TCP endpoint (address +
/// the password to send). Resolved once by [`run_top`] from the `<ip:port>` arg / the
/// `top { }` config; threaded through [`attach`] and the session loop so a reconnect targets
/// the same endpoint. `pub(crate)` alongside [`seed_from_snapshot`], whose signature names it.
pub(crate) enum Target {
    /// The local unix-domain socket at this path — no password (local trust, §6).
    Uds(PathBuf),
    /// A remote TCP endpoint and the password to authenticate with, if the client has
    /// one yet (§6). `None` is the dial-first state: no `top { password }` was stored, so
    /// the client asks the daemon whether the endpoint is gated at all before prompting —
    /// an open or misconfigured endpoint is never prompted for. Filled in from the prompt
    /// after a [`Handshake::Challenge`], and reused unchanged by every reconnect.
    Tcp {
        addr: String,
        password: Option<String>,
    },
}

impl Target {
    /// The dashboard header / unreachable-message label for this endpoint (the socket path
    /// or the TCP address) — there is no config path on the wire. Also what `afkd stop` and
    /// its siblings name in every diagnostic they print ([`crate::control`]).
    pub(crate) fn label(&self) -> String {
        match self {
            Target::Uds(path) => path.display().to_string(),
            Target::Tcp { addr, .. } => addr.clone(),
        }
    }

    /// The endpoint to *show* in the header, or `None` to hide it. A `Uds` is always the
    /// default local socket (the only UDS `resolve_target` yields), which carries no
    /// information — you already know it — so it is hidden; a `Tcp` target is a remote
    /// `ip:port` worth naming, so it renders. Distinct from [`label`](Self::label), which
    /// still spells out either endpoint for the unreachable-message path.
    fn display(&self) -> Option<String> {
        match self {
            Target::Uds(_) => None,
            Target::Tcp { addr, .. } => Some(addr.clone()),
        }
    }

    /// Whether this endpoint shares the daemon's filesystem — the local UDS. Only a local
    /// client can read the daemon's persisted `<state dir>/runs` to seed each service's run tree,
    /// activity peek, and log view on attach (ADR-0068/ADR-0063); a TCP client has no
    /// filesystem path, so it reads nothing itself.
    ///
    /// A TCP client is **not** left live-only, though: the daemon serves it the *tree* half of
    /// that read instead, as a `Frame::Backfill` burst ahead of the live stream (ADR-0068
    /// decision 5's remote amendment) — same reader, same `TRACE_TREE_CAPACITY` bound, same
    /// `TraceTree` fold, so a remote run tree matches a local one. The **log** half is not
    /// served yet (its overlap guard, `LogSeam`, is armed client-side from the exact texts the
    /// backfill pushed, which a wire replay would have to re-plumb): a remote client's log pane
    /// still starts empty and fills forward. So this predicate now means exactly "read the disk
    /// yourself" — cheaper and off the wire — not "is a backfill possible at all".
    fn is_local(&self) -> bool {
        matches!(self, Target::Uds(_))
    }
}

/// The endpoint + stored-password decision `afkd top` makes before connecting, pure and
/// testable: the address comes from the `<ip:port>` arg, else `top { endpoint }`, else the
/// local UDS (`None`); the stored password always comes from `top { password }`, independent
/// of where the address came from (§6/§7 precedence). A `None` address ⇒ UDS (no password).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TargetSpec {
    /// The resolved TCP address, or `None` for the local UDS.
    pub(crate) addr: Option<String>,
    /// The stored password from `top { password }`, if any (used only for a TCP address).
    pub(crate) stored_password: Option<String>,
}

/// Resolve the endpoint + stored password from the CLI arg and the client `top { }` config
/// (ADR-0060 §6/§7). Precedence: the `<host[:port]>` arg wins over `top { endpoint }`; the
/// stored password is `top { password }` regardless of the address source. Pure — the
/// prompt-vs-stored and UDS-vs-TCP effects happen in [`run_top`].
///
/// Whichever source wins is normalized through [`with_default_port`], so a portless
/// address dials [`DEFAULT_TOP_PORT`](crate::endpoint::DEFAULT_TOP_PORT) — the very port a
/// portless `bind { listen }` binds. Normalizing *here*, before [`Target::Tcp`] is built,
/// means the dial, the header label, and the unreachable-daemon message all name the
/// resolved `host:port`. Shared verbatim with [`crate::control::run_control`], so the
/// one-shot verbs and the dashboard cannot drift on endpoint precedence.
pub(crate) fn resolve_target(arg: Option<String>, config: Option<&Config>) -> TargetSpec {
    let top = config.and_then(|c| c.top.as_ref());
    let configured_endpoint = top.and_then(|t| t.settings.opt_scalar("endpoint").map(String::from));
    let stored_password = top.and_then(|t| t.settings.opt_scalar("password").map(String::from));
    TargetSpec {
        addr: arg
            .or(configured_endpoint)
            .map(|addr| with_default_port(&addr).into_owned()),
        stored_password,
    }
}

/// Resolve the palette depth the client paints at from its own `top { color … }` key,
/// with `auto` decided against the `COLORTERM` value handed in as data. Pure — the
/// environment read and the stderr line are [`run_top`]'s.
///
/// The switch is **client-local**: `afkd top` reads the config on the machine the
/// operator is sitting at, so a session attached over TCP takes its colours from there
/// and not from the daemon's file. The daemon parses the same block and ignores the key,
/// exactly as it already ignores `keys { }`.
///
/// Fail-**open**, unlike its sibling [`crate::host::parse_tcp_endpoint`]: a missing key,
/// a valueless one, or a word that is not one of the three returns [`Palette::Ansi`] —
/// today's render — alongside a `<config>:<line>: …` message for the caller to print. A
/// colour is not worth refusing to start over, and this whole config read is best-effort
/// (`top` is not a config-run mode). The stamp falls back to the `top` block's own line
/// when the key has none ([`crate::setting_stamp`], shared with `parse_tcp_endpoint`).
pub(crate) fn parse_palette(
    top: Option<&TopSetting>,
    colorterm: Option<&OsStr>,
    config_path: &Path,
) -> (Palette, Option<String>) {
    let Some(top) = top.filter(|t| t.settings.has("color")) else {
        return (Palette::Ansi, None);
    };
    let settings = &top.settings;
    let stamp = |key: &str, problem: String| {
        crate::setting_stamp(config_path, settings, top.line, key, problem)
    };
    // `scalar` already words the valueless and block-valued cases ("setting `color`
    // expects a single value"), so the two failure kinds stay distinguishable rather
    // than collapsing into one vague line.
    let word = match settings.scalar("color") {
        Ok(word) => word,
        Err(err) => return (Palette::Ansi, Some(stamp("color", err.problem))),
    };
    match palette::from_setting(word, colorterm) {
        Some(depth) => (depth, None),
        None => (
            Palette::Ansi,
            Some(stamp(
                "color",
                format!("`{word}` is not a color depth (expected `ansi`, `truecolor`, or `auto`)"),
            )),
        ),
    }
}

/// How often the shell redraws / polls for a key when idle (a 100ms dashboard tick).
const TICK: Duration = Duration::from_millis(100);

/// How long the pre-TUI handshake reads wait before giving up: a stuck daemon must
/// not hang the client on plain stderr before the dashboard is ever entered. Cleared
/// once streaming begins (streaming reads block).
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// How often a detached client re-probes the endpoint while waiting for the daemon to
/// come back. Fixed cadence, retry-forever (no backoff, no give-up): a daemon
/// self-update / restart is a seconds-scale event and the operator launched `afkd top`
/// precisely to watch *this* daemon, so giving up would defeat the purpose.
const RECONNECT_INTERVAL: Duration = Duration::from_millis(500);

/// A live attachment to the daemon: the buffered reader positioned **past** the seed
/// snapshot (its handshake read-timeout cleared, streaming reads block), the socket's
/// write half, and the snapshot's service vector for the seed. Produced by [`attach`]
/// for both the initial connect and every reconnect — and by the one-shot control client,
/// which reads its `services` snapshot and then drives the same reader/write half.
#[derive(Debug)]
pub(crate) struct Attached {
    pub(crate) reader: BufReader<ControlStream>,
    pub(crate) write_half: ControlStream,
    pub(crate) services: Vec<ServiceState>,
    /// How long the daemon had been draining at attach time (the snapshot's `quitting_ms`),
    /// `None` when it was not. Seeds the model into `Quitting` so a re-attach mid-drain
    /// still reads it, back-dated by this age so the header shows the drain's true age.
    quitting_ms: Option<u64>,
    /// The daemon's version, carried off the `Welcome` handshake so the dashboard header
    /// names the daemon it watches rather than the client build. Re-read on every attach,
    /// so a self-updated daemon's new version replaces the old on re-seed.
    daemon: String,
    /// The watched daemon's uptime at attach, a **duration** measured on the daemon's own
    /// monotonic clock (ADR-0060 §3). The seed back-dates the header `up` anchor by it, so
    /// `up` reads the daemon's uptime — and, re-read on every re-attach, jumps to the
    /// daemon's now-larger uptime rather than resetting to 0. `0` from an older daemon that
    /// omits the field, which falls the header back to the attach instant.
    daemon_uptime_ms: u64,
    /// The dashboard fold state the daemon was holding at attach (ADR-0066 amendment), or
    /// `None` if it holds none (a daemon nobody has pushed to yet — including one just
    /// restarted, which legitimately loses it — or an older daemon). The seed restores it
    /// onto the fresh model, so a reconnect keeps its expanded groups and open peeks.
    view: Option<proto::ViewState>,
}

/// Why an [`attach`] attempt failed, and whether it is worth retrying. `retryable`
/// distinguishes a *transport* fault (no socket / refused / EOF or malformed mid-
/// handshake — the daemon is simply not up yet) from a *fatal* one (a completed
/// handshake at an incompatible proto or an explicit reject — retrying cannot fix a
/// version mismatch). The initial attach ignores the flag (any miss exits 1 with the
/// message); only the reconnect loop acts on it.
#[derive(Debug)]
pub(crate) struct AttachError {
    pub(crate) message: String,
    retryable: bool,
    /// The daemon answered a password-less `Hello` with a [`Handshake::Challenge`]: the
    /// endpoint is gated and the client has no password yet (§6 amendment). Fatal like any
    /// other completed-handshake refusal — retrying the same password-less dial cannot fix
    /// it — but the one fault [`run_top`] answers by prompting and dialling once more,
    /// rather than by exiting. `false` on every other constructor.
    pub(crate) challenged: bool,
}

impl AttachError {
    /// No endpoint to connect to — the *no daemon (yet)* miss. Retryable (the reconnect loop
    /// spins on it). Target-aware: a local UDS points at how to start a daemon; a TCP address
    /// points at the daemon's `daemon { listen }` setting (lang-v2 §17.1), the remote
    /// counterpart.
    fn unreachable(target: &Target) -> Self {
        let message = match target {
            Target::Uds(path) => format!(
                "no afkd daemon reachable at {} - start one with `afkd` (or its systemd unit)",
                path.display()
            ),
            Target::Tcp { addr, .. } => format!(
                "no afkd daemon reachable at {addr} - does the daemon's config set \
                 `daemon {{ listen }}`?"
            ),
        };
        AttachError {
            message,
            retryable: true,
            challenged: false,
        }
    }

    /// A transport-level fault: the daemon is not up yet, so keep retrying.
    fn retryable(message: impl Into<String>) -> Self {
        AttachError {
            message: message.into(),
            retryable: true,
            challenged: false,
        }
    }

    /// A permanent fault (incompatible proto / reject / malformed socket): tear the TUI
    /// down and exit 1 — retrying cannot fix it.
    fn fatal(message: impl Into<String>) -> Self {
        AttachError {
            message: message.into(),
            retryable: false,
            challenged: false,
        }
    }

    /// The endpoint is password-gated and this dial carried none (§6 amendment). Fatal to
    /// the *attach*, but [`run_top`] reads `challenged` and answers with a prompt + one
    /// redial; the reconnect loop, whose target by then carries the password, never sees it.
    fn challenged() -> Self {
        AttachError {
            message: "the daemon requires a password".to_string(),
            retryable: false,
            challenged: true,
        }
    }
}

/// Classify the handshake reply into the proto-recheck decision (ADR-0060 §3), pure and
/// testable. A `Welcome` re-runs [`proto::check_proto`] (an incompatible integer is
/// **fatal** — a self-updated daemon may have bumped it); an explicit `Reject` or an
/// unexpected reply is fatal; a `Challenge` is fatal-but-`challenged`, which [`run_top`]
/// answers with a password prompt and one redial (§6 amendment); a read fault (EOF /
/// malformed / timeout mid-handshake) is **retryable** — the daemon is mid-restart, not
/// incompatible. On success it yields the daemon's version (off the `Welcome`), which the
/// header renders in place of the client's.
fn classify_handshake(reply: Result<Handshake, io::Error>) -> Result<String, AttachError> {
    match reply {
        Ok(Handshake::Welcome { proto, daemon, .. }) => proto::check_proto(proto)
            .map(|()| daemon)
            .map_err(|err| AttachError::fatal(err.to_string())),
        Ok(Handshake::Reject { message, .. }) => Err(AttachError::fatal(format!(
            "daemon refused connection: {message}"
        ))),
        Ok(Handshake::Challenge { .. }) => Err(AttachError::challenged()),
        Ok(_) => Err(AttachError::fatal(
            "unexpected handshake reply from the daemon",
        )),
        Err(err) => Err(AttachError::retryable(format!(
            "cannot read the handshake reply: {err}"
        ))),
    }
}

/// Everything the attach snapshot seeds the model from, once [`classify_snapshot`] has
/// unwrapped the frame: a named struct rather than a widening tuple, since the pieces are
/// unrelated (a service vector, two clock/state scalars, and the daemon-held fold state).
#[derive(Debug)]
struct Seed {
    services: Vec<ServiceState>,
    quitting_ms: Option<u64>,
    uptime_ms: u64,
    view: Option<proto::ViewState>,
}

/// Classify the seed-snapshot frame, pure and testable. A `Snapshot` yields its service
/// vector, its drain age (so a client attaching after the daemon's drain edge seeds
/// `Quitting`, not `Running`, and measures from the true edge), the daemon uptime, and
/// the fold state the daemon is
/// holding for its clients (ADR-0066 amendment; `None` from a daemon holding none, or an
/// older one that omits the field); any other frame is **fatal** (a protocol breach); a
/// read fault is **retryable** (the daemon dropped mid-attach).
fn classify_snapshot(reply: Result<Frame, io::Error>) -> Result<Seed, AttachError> {
    match reply {
        Ok(Frame::Meta(Meta::Snapshot {
            services,
            quitting_ms,
            uptime_ms,
            view,
        })) => Ok(Seed {
            services,
            quitting_ms,
            uptime_ms,
            view,
        }),
        Ok(_) => Err(AttachError::fatal("daemon did not send an attach snapshot")),
        Err(err) => Err(AttachError::retryable(format!(
            "cannot read the attach snapshot: {err}"
        ))),
    }
}

/// Connect + handshake + seed-snapshot, with the handshake read-timeout applied then
/// cleared for streaming — the pure-of-TTY attach used identically at startup and on
/// every reconnect. Failures carry an [`AttachError`] whose `retryable` flag the
/// reconnect loop reads (the initial attach just reports the message and exits 1). Shared
/// verbatim with [`crate::control::run_control`], which needs the same connect + snapshot and
/// nothing else.
pub(crate) fn attach(target: &Target) -> Result<Attached, AttachError> {
    // Connect over the target's transport; a TCP target carries the password to send in the
    // `Hello`, a UDS target sends none (local trust, §6).
    let (stream, password) = match target {
        Target::Uds(path) => {
            let stream = UnixStream::connect(path).map_err(|_| AttachError::unreachable(target))?;
            (ControlStream::Uds(stream), None)
        }
        Target::Tcp { addr, password } => {
            let stream = TcpStream::connect(addr).map_err(|_| AttachError::unreachable(target))?;
            // Arm TCP keepalive: the streaming reads below block with no timeout, so a
            // half-open daemon (peer vanished mid-attach) would never error out and the
            // "reconnecting" banner would never appear. Best-effort — a failed setsockopt
            // just leaves the connection at today's no-keepalive behaviour.
            let _ = crate::keepalive::arm_tcp_keepalive(&stream);
            (ControlStream::Tcp(stream), password.clone())
        }
    };
    // A short read timeout for the handshake only — a stuck daemon must not hang the
    // client before the TUI is up (or block a reconnect indefinitely). Cleared below once
    // streaming begins.
    let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
    let mut write_half = stream
        .try_clone()
        .map_err(|err| AttachError::fatal(format!("cannot use the daemon socket: {err}")))?;
    let mut reader = BufReader::new(stream);

    // Handshake: open with a `Hello` (carrying the password for TCP), expect a `Welcome` at a
    // compatible version, then the seed `Snapshot`. A failed write is a lost connection
    // (retryable).
    if let Err(err) = write_frame(
        &mut write_half,
        &Handshake::Hello {
            proto: PROTO_VERSION,
            password,
        },
    ) {
        return Err(AttachError::retryable(format!(
            "cannot send the handshake: {err}"
        )));
    }
    let daemon = classify_handshake(read_frame::<Handshake>(&mut reader))?;
    let seed = classify_snapshot(read_frame::<Frame>(&mut reader))?;

    // Streaming reads block from here on (an idle daemon is silent for long stretches).
    let _ = reader.get_ref().set_read_timeout(None);
    Ok(Attached {
        reader,
        write_half,
        services: seed.services,
        quitting_ms: seed.quitting_ms,
        daemon,
        daemon_uptime_ms: seed.uptime_ms,
        view: seed.view,
    })
}

/// Prompt for the TCP password on stderr with **no echo** (§6): toggle the terminal's `ECHO`
/// bit off via termios for the read, restore it after, and print the trailing newline the
/// suppressed Enter would have. Best-effort — a non-tty stdin (a `tcgetattr` failure) just
/// reads with echo rather than faulting, so a piped password still works. Linux/termios,
/// matching the repo's target.
///
/// coverage: Category-A effectful exclusion — it drives the real terminal (raw termios on
/// stdin), like `Shell::enter`; the prompt-vs-stored *decision* is `resolve_target` /
/// `run_top` (unit-tested), and the authenticated wire path is proven by the `host`
/// stored-password integration tests.
pub(crate) fn prompt_password() -> io::Result<String> {
    use std::io::BufRead as _;

    eprint!("Password: ");
    io::stderr().flush()?;

    let fd = io::stdin().as_raw_fd();
    // Snapshot the current termios so we can restore it; on a non-tty this fails and we read
    // with echo (a piped secret still works).
    let saved = unsafe {
        let mut term = std::mem::zeroed::<libc::termios>();
        if libc::tcgetattr(fd, &mut term) == 0 {
            let mut quiet = term;
            quiet.c_lflag &= !libc::ECHO;
            libc::tcsetattr(fd, libc::TCSANOW, &quiet);
            Some(term)
        } else {
            None
        }
    };

    let mut line = String::new();
    let read = io::stdin().lock().read_line(&mut line);

    // Restore the saved termios (echo back on) and emit the newline the hidden Enter ate.
    if let Some(term) = saved {
        unsafe {
            libc::tcsetattr(fd, libc::TCSANOW, &term);
        }
    }
    eprintln!();

    read?;
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

/// Attach to the local daemon and drive the dashboard as a pure observer (ADR-0060
/// §1), returning the exit intent.
///
/// The failure paths are deliberate (see the module docs): *no daemon at startup*
/// prints a start-a-daemon pointer and exits **1** (a distinct state from a mid-session
/// loss — "no daemon yet" ≠ "daemon went away"); an *incompatible daemon on re-attach*
/// exits 1 with a clear line. A clean detach (`q`) or a survived daemon restart exits
/// **0**. HOME-unset propagates through `socket_path`'s `?` (a
/// [`DefaultConfigPathError`]) to `main`'s config banner (exit 1), like every other mode.
pub fn run_top(endpoint: Option<String>) -> Result<Outcome, DefaultConfigPathError> {
    // coverage: Category-A effectful exclusion — this body needs a live daemon socket
    // and a real raw-mode TTY (`Shell::enter`), so it is not hermetically testable. The
    // liftable decision logic is in `top_command` / `dispatch_top_control`, the pure
    // attach classifiers (`classify_handshake` / `classify_snapshot`), `resolve_target`, and
    // the seed/conversion free fns (unit-tested); the `cli` e2e suite covers the attach and
    // reconnect paths end-to-end (a headless daemon + a PTY-driven `afkd top`), and the
    // client↔server password wire path is proven by the `host` two-sided integration tests.
    //
    // Read the client defaults best-effort (§7): the `top.afkd` beside the entry file, read
    // whether or not a `daemon.afkd` sits beside it (lang-v2 §17.2's client machine). A load
    // failure just means no configured endpoint/password, not a fatal — `top` is not a
    // config-run mode. What `top.afkd` could not give is said here, on plain stderr, before
    // any alternate screen.
    let client = default_config_path()
        .ok()
        .map(|path| crate::configload::client(&path));
    for notice in client.iter().flat_map(|client| &client.notices) {
        eprintln!("afkd top: {notice}");
    }
    let (config, client_path) = match client {
        Some(client) => (client.config, Some(client.path)),
        None => (None, None),
    };
    let spec = resolve_target(endpoint, config.as_ref());
    let mut target = match spec.addr {
        // A TCP target dials **first**, with the stored `top { password }` if there is one
        // and nothing otherwise (§6 amendment): only the daemon knows whether the endpoint
        // is gated, so prompting up front would extract a secret that an open endpoint — or
        // an unreachable one — never wants. The prompt happens below, on a `Challenge`.
        Some(addr) => Target::Tcp {
            addr,
            password: spec.stored_password,
        },
        // No address ⇒ the default local UDS (HOME-unset propagates through this one `?`).
        None => Target::Uds(socket_path()?),
    };

    // Initial attach — before any raw-mode entry, so a no-daemon refusal is plain stderr.
    // The *initial* miss keeps ADR-0060 §1's start-a-daemon exit 1; only a mid-session
    // loss reconnects (decision: "no daemon yet" is not the same state as "went away").
    // A `Challenge` is the one miss answered rather than reported: prompt for the password,
    // fold it into the target (so every later reconnect carries it), and dial once more.
    let first = match attach(&target) {
        Ok(attached) => attached,
        Err(err) if err.challenged => {
            let entered = match prompt_password() {
                Ok(password) => password,
                Err(_) => {
                    eprintln!("afkd top: could not read the password");
                    return Ok(Outcome::Failure);
                }
            };
            if let Target::Tcp { password, .. } = &mut target {
                *password = Some(entered);
            }
            match attach(&target) {
                Ok(attached) => attached,
                Err(err) => {
                    eprintln!("afkd top: {}", err.message);
                    return Ok(Outcome::Failure);
                }
            }
        }
        Err(err) => {
            eprintln!("afkd top: {}", err.message);
            return Ok(Outcome::Failure);
        }
    };

    // Seed the dashboard from the snapshot, then enter the shell (RAII-restored on every
    // return/panic). A no-TTY `afkd top` refuses with a clear line rather than a silent
    // exit 1 — the dashboard needs a real terminal.
    let mut model = attached_model(&first, &target);
    // The palette depth the same file asks for (`top { color … }`), read before the config
    // moves into the keymap below. A bad value is reported and falls back to today's
    // 16-colour render — the line lands on plain stderr *here*, ahead of the alternate
    // screen, and the session runs on, because `top`'s config read is best-effort. The
    // line names the file the setting came from, `top.afkd` for a v2 config.
    let colorterm = std::env::var_os("COLORTERM");
    let (palette, palette_fault) = client_path
        .as_deref()
        .map_or((Palette::Ansi, None), |path| {
            parse_palette(
                config.as_ref().and_then(|c| c.top.as_ref()),
                colorterm.as_deref(),
                path,
            )
        });
    if let Some(message) = palette_fault {
        eprintln!("afkd top: {message}");
    }
    // The keymap that drives dispatch (keybindings slice 2): the loaded config's, or the
    // stock default when no config loaded (a best-effort `top` load failure ⇒ today's keys).
    // `resolve_target` and `parse_palette` both took their `&Config` above, so moving
    // `config` here is clean.
    let keymap = config.map(|c| c.keymap).unwrap_or_default();
    let mut shell = match Shell::enter(Arc::new(SystemLogClock::new()), keymap, palette) {
        Ok(shell) => shell,
        Err(_) => {
            eprintln!("afkd top requires a terminal");
            return Ok(Outcome::Failure);
        }
    };

    let session = run_session(&mut shell, &mut model, &target, first);
    // Restore the terminal *before* any stderr — a fatal re-attach line must not land in
    // raw mode.
    drop(shell);
    match session {
        Session::Detached => Ok(Outcome::Success),
        Session::Incompatible(message) => {
            eprintln!("afkd top: {message}");
            Ok(Outcome::Failure)
        }
    }
}

/// How a whole `afkd top` session ended, once the shell is torn down: a clean detach or
/// survived-restart-then-quit (`Detached`, exit 0), or an incompatible daemon met on a
/// re-attach (`Incompatible`, exit 1 after the message is printed post-teardown).
enum Session {
    Detached,
    Incompatible(String),
}

/// The outer session loop: drive the dashboard against `first`, and on a **mid-session**
/// disconnect hold the TUI and wait for the daemon to return, reseeding from each fresh
/// attach. Ends only when the operator quits (`Detached`) or a re-attach meets an
/// incompatible daemon (`Incompatible`).
///
/// The log-fold channel is minted **once** and reused across reconnects (the sink
/// factory and receiver outlive each attach); each attach gets a fresh reader thread and
/// wire writer over its own socket.
fn run_session(
    shell: &mut Shell,
    model: &mut DashboardModel,
    target: &Target,
    first: Attached,
) -> Session {
    // Reuse the tested log-fold path (ADR-0027): a per-service `ChannelLogSink` — the same
    // `afkd-tui` sink the fold is specified against — sanitizes, stamps, and
    // physical-line-splits each `log` frame's text, and the shell drains `log_rx` into the
    // model's per-service `LogRing`.
    let (log_sink_for, log_rx) = afkd_tui::log_channel(Arc::new(SystemLogClock::new()));
    // The last fold state pushed to the daemon (ADR-0066 amendment), the dedupe the dispatch
    // compares each control's after-state against. Initialized from the just-seeded model —
    // and re-initialized after every reseed below — so the state the daemon just handed back
    // is never immediately echoed to it.
    let mut last_view = model.view_state();
    let mut conn = first;
    loop {
        // The reader thread owns this connection's buffered reader (any bytes read past
        // the snapshot carry over): decode each line to a `Frame` and forward it; skip a
        // lone malformed line (§3 skew rule); exit on EOF / read error, dropping its
        // `Sender` so the drive loop sees `Disconnected`. Detached — it dies on process
        // exit (or when its socket is dropped), like the daemon's per-connection threads.
        let Attached {
            reader,
            mut write_half,
            ..
        } = conn;
        let (frame_tx, frame_rx) = mpsc::channel::<Frame>();
        thread::Builder::new()
            .name("afkd-top-read".into())
            .spawn(move || read_loop(reader, frame_tx))
            .ok();

        // The wire writer: every inbound frame this client sends — an operator command and
        // the fold-state push alike — is written on the write half; a broken write ends the
        // drive loop as a *lost connection* (`Step::Lost`). One closure, not two: both share
        // the single mutable borrow of the write half.
        let mut writer = move |frame: &Frame| write_frame(&mut write_half, frame);

        match drive_top(
            shell,
            model,
            &frame_rx,
            &log_rx,
            &log_sink_for,
            &mut writer,
            &mut last_view,
        ) {
            // A clean detach (`q`) — the operator is done watching.
            Ended::Quit => return Session::Detached,
            // The daemon went away mid-session: hold the TUI and wait for it to return.
            Ended::Disconnected => match await_reconnect(shell, model, target) {
                Reconnect::Quit => return Session::Detached,
                Reconnect::Fatal(message) => return Session::Incompatible(message),
                Reconnect::Attached(attached) => {
                    // Reseed from the fresh stream (fresh cards, banner cleared) and loop. On a
                    // local reconnect the per-card run tree and log (ADR-0068/ADR-0063) are no
                    // longer left empty to refill forward: they reseed from every service's
                    // latest persisted run on disk, exactly as the initial attach does
                    // — so a reconnect shows the latest run, not a blank board. The id-reset
                    // worry (a restarted daemon resets its per-service node ids, so a fresh live
                    // run re-uses a backfilled run's low ids) is now handled by
                    // `TraceTree::open`'s generation guard, not by refusing to backfill.
                    // A *remote* reconnect reseeds too, without a call site here: the daemon
                    // serves its backfill per **connection**, and `await_reconnect` opened a
                    // fresh one, so the burst arrives ahead of the new live stream.
                    // The reseed also restores the fold state the daemon held for us
                    // (ADR-0066 amendment), so the reconnected board keeps its expanded
                    // groups and open peeks; `last_view` re-baselines to it so the restore is
                    // not echoed straight back.
                    *model = attached_model(&attached, target);
                    last_view = model.view_state();
                    conn = attached;
                }
            },
        }
    }
}

/// The outcome of an `await_reconnect` wait: the operator quit while detached (`Quit`),
/// the daemon came back but is incompatible (`Fatal`, tears the session down), or a
/// fresh attach succeeded (`Attached`).
enum Reconnect {
    Quit,
    Fatal(String),
    Attached(Attached),
}

/// Hold the TUI while the daemon is away and re-probe the endpoint until it returns
/// (decision: retry forever at a fixed cadence). Freezes the board and raises the
/// centered disconnected overlay (last-known cards stay on screen, frozen, behind it),
/// then loops on the shell tick: it draws on the heartbeat, honours `q`/`Ctrl-C` (there
/// is nothing to drain, so it is a clean detach), swallows every other key (no daemon to
/// serve), and every [`RECONNECT_INTERVAL`] calls [`attach`]. A retryable miss keeps
/// spinning; a fatal one (incompatible / reject) ends the session; a success returns the
/// fresh attach.
///
/// The board is frozen by **pinning the render clock**: the model is clock-free (`now`
/// arrives as data), so drawing every frame with the single `frozen` instant captured at
/// entry holds every `now`-fed cell (elapsed/uptime timers) at its disconnect value. A
/// terminal resize repaints on its own [`Control::Redraw`] — still with `frozen`, so the
/// board reflows without unfreezing; the heartbeat gate is what keeps the frozen frame
/// alive in between, and each such repaint carries the same frame, which ratatui diffs to
/// zero writes.
fn await_reconnect(shell: &mut Shell, model: &mut DashboardModel, target: &Target) -> Reconnect {
    // coverage: Category-A effectful exclusion — the wait scaffold needs a real shell and
    // a live socket to re-probe; the retryable/fatal decision it acts on is
    // `classify_handshake` / `classify_snapshot` (unit-tested), and the reconnect is
    // driven end-to-end by the `cli` e2e (a restarted headless daemon).
    let frozen = Instant::now();
    model.mark_disconnected();
    let _ = shell.draw(model, frozen);
    // First re-probe after one full interval — the daemon just left; nothing to gain from
    // an immediate retry into a dead socket.
    let mut last_attempt = Instant::now();
    loop {
        let now = Instant::now();
        // Keep the frozen frame alive on the heartbeat, but always with the `frozen` clock
        // so the board stays frozen (no motion) while detached.
        if shell.heartbeat_due(now) {
            let _ = shell.draw(model, frozen);
        }
        let polled = shell
            .poll_control(
                TICK,
                // While detached there is no daemon to force-stop against, so the confirm
                // modal never captures here — pass `false` so `q` always detaches even if a
                // modal was open at the disconnect (the reseed on reconnect clears it anyway).
                KeyContext {
                    confirm: false,
                    ..KeyContext::of(model)
                },
            )
            .map_err(|_| ());
        // `q`/`Ctrl-C` (or a terminal read error) detach cleanly; every other key is
        // swallowed — there is no daemon to serve while detached.
        if matches!(polled, Ok(Control::Quit) | Err(())) {
            return Reconnect::Quit;
        }
        // A resize reflows the detached board on the event rather than at the next tick —
        // same `frozen` instant, so the reflowed frame reads exactly like the one it replaces.
        if matches!(polled, Ok(Control::Redraw)) {
            let _ = shell.draw(model, frozen);
        }
        if now.saturating_duration_since(last_attempt) >= RECONNECT_INTERVAL {
            last_attempt = Instant::now();
            match attach(target) {
                Ok(attached) => return Reconnect::Attached(attached),
                Err(err) if !err.retryable => return Reconnect::Fatal(err.message),
                Err(_) => {} // the daemon is not up yet — keep spinning
            }
        }
    }
}

/// How one drive-loop attach ended: a clean detach (`q` / a terminal read error) or a
/// lost connection (the reader thread's `Sender` dropped, or a broken write) — the
/// latter routes into [`await_reconnect`], not an exit.
enum Ended {
    Quit,
    Disconnected,
}

/// The client drive loop: fold the wire event + log stream into the model, paint on
/// change, and dispatch each polled control back over the wire. The client-side
/// parallel of a supervised run's drive loop, minus the supervisor/interrupt/reload
/// machinery a pure client has no counterpart for.
///
/// It returns [`Ended::Quit`] on a clean detach (`q`, an abort key mapping to
/// `Step::Stop`, or a terminal read error) and [`Ended::Disconnected`] on a lost
/// connection (the reader thread's `Sender` dropped, or a broken write mapping to
/// `Step::Lost`) — a watched daemon going away is not the client's failure, so the caller
/// reconnects rather than exits.
fn drive_top<F>(
    shell: &mut Shell,
    model: &mut DashboardModel,
    frames: &Receiver<Frame>,
    log_lines: &Receiver<LogLine>,
    log_sink_for: &F,
    writer: &mut dyn FnMut(&Frame) -> io::Result<()>,
    last_view: &mut ViewState,
) -> Ended
where
    F: Fn(&str) -> Arc<dyn LogSink>,
{
    // coverage: Category-A effectful exclusion — the loop scaffold (draw/poll) needs a
    // real shell; the dispatch decision it calls is `dispatch_top_control` (unit-tested).
    // A tiny per-service sink cache avoids re-minting a `ChannelLogSink` per log line.
    let mut sinks: HashMap<String, Arc<dyn LogSink>> = HashMap::new();
    let mut pending_redraw = true;
    // The held 1 Hz render clock: every draw this loop renders against `render_now`, which
    // advances only when a new heartbeat bucket begins (`render_clock`, gated on the same
    // `bucket_due` as `heartbeat_due`). Nav/folded-frame redraws thus repaint fresh content but
    // read the held instant for every time-derived cell (elapsed/age/uptime/Next), so those
    // timers tick at exactly 1 Hz instead of racing per keypress. This is the live analogue of
    // `await_reconnect`'s `frozen` pin: pinned between ticks here, released each second.
    let mut render_now = Instant::now();
    loop {
        // Fold every pending wire frame into the model (an event → the shared reducer, a
        // log → the reused sink, a meta-error → a flash). Each fold reports how urgently it
        // wants paint; the drain keeps the most urgent verdict of the burst (`Repaint` is
        // ordered least→most urgent). A disconnected reader ends the loop into a reconnect.
        let mut repaint = Repaint::None;
        let mut disconnected = false;
        loop {
            match frames.try_recv() {
                Ok(frame) => {
                    repaint = repaint.max(apply_frame(frame, model, log_sink_for, &mut sinks));
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
        // Drain every captured log line into its service's scrollback ring (ADR-0027),
        // exactly as a supervised run's drive loop does.
        let mut got_line = false;
        while let Ok(line) = log_lines.try_recv() {
            got_line = true;
            model.apply_log(line);
        }
        if disconnected {
            return Ended::Disconnected;
        }

        let now = Instant::now();
        let heartbeat = shell.heartbeat_due(now);
        // Advance the held render clock only when the heartbeat bucket rolls (before `draw`, so
        // it compares against the on-screen frame's bucket). Between ticks it holds, so a nav or
        // folded-frame redraw shows new content but leaves the time cells put — content is
        // event-driven, timers are 1 Hz.
        render_now = shell.render_clock(render_now, now);
        // Refresh every peeked service's activity peek on the 1 Hz heartbeat as the
        // time-derived catch-all (elapsed-in-peek, a just-closed peek's `clear()`). A peeked
        // service's *content* already moved in-band: `apply_trace`/`apply_log` recompute that
        // one service's peek beside the age stamp (`refresh_peek_for`), so the peek and the
        // `Last Activity` cell it's drawn beside reset in lockstep instead of the peek lagging
        // this heartbeat. A busy *collapsed* service is spared either way (both gate on peeked).
        if heartbeat {
            model.refresh_peek();
        }
        // The log pane renders under either focus in the combined run view (ADR-0071), so a
        // streamed log line is on screen whenever the run view is open — not only when the
        // log pane is focused. Redraw so the tail keeps moving beside the tree.
        let log_visible = got_line && model.is_run_view();
        if should_draw(
            pending_redraw,
            repaint,
            model.is_run_view(),
            log_visible,
            heartbeat,
        ) {
            let _ = shell.draw(model, render_now);
        }

        let polled = shell
            .poll_control(TICK, KeyContext::of(model))
            .map_err(|_| ());
        let d = dispatch_top_control(polled, model, writer, now, last_view);
        match d.step {
            // A clean detach (`q` / a terminal read error).
            Step::Stop => return Ended::Quit,
            // A broken write is a lost connection, not a quit — reconnect.
            Step::Lost => return Ended::Disconnected,
            Step::Continue => {}
        }
        pending_redraw = d.redraw;
    }
}

/// How urgently a folded [`Frame`] wants the board repainted. Ordered least→most urgent so
/// a drain folds a burst with `.max()` — one lifecycle edge among a hundred telemetry
/// frames still paints at once.
///
/// The split is by frame kind: a frame that moved a card's *lifecycle* (a service appeared
/// or vanished, a badge flipped, a flash was raised) is [`Repaint::Now`]; a frame that only
/// advanced the in-progress detail of an already-known service (a trace node, a breadcrumb,
/// a countdown re-anchor) is [`Repaint::Coalesced`] — its content is either 1 Hz-quantized
/// already (`render_now` is held between heartbeat buckets) or off-screen unless the run
/// view is open, so it rides the heartbeat instead of forcing a paint per 100 ms poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub(crate) enum Repaint {
    /// The fold changed nothing on screen (an ignored frame, or one carried downstream).
    #[default]
    None,
    /// In-progress detail advanced: paint it in the run view (where the tree/log tail lives),
    /// otherwise let the 1 Hz heartbeat carry it.
    Coalesced,
    /// A state change the operator must see without waiting for the heartbeat.
    Now,
}

/// Whether this loop iteration paints. The pure half of the draw decision, lifted out of
/// [`drive_top`] (which is a Category-A effectful exclusion) so the coalescing is testable.
///
/// A keypress redraw, the heartbeat and a streamed log line in the run view all paint as
/// before. What changed is the frame trigger: it is no longer "any frame folded" but the
/// [`Repaint`] verdict — `Now` always paints, `Coalesced` only in the run view, whose tree
/// and log panes are fed by exactly those telemetry frames. In the overview/info views a
/// busy service's stream thus paints at the heartbeat's 1 Hz, not the poll's 10 Hz.
fn should_draw(
    pending_redraw: bool,
    repaint: Repaint,
    run_view: bool,
    log_visible: bool,
    heartbeat: bool,
) -> bool {
    pending_redraw
        || heartbeat
        || log_visible
        || repaint == Repaint::Now
        || (repaint == Repaint::Coalesced && run_view)
}

/// Classify one inbound [`Event`] for the general `Frame::Event` fold (the `ServiceNextRun`
/// re-anchor is classified at its own arm in [`apply_frame`]). See [`Repaint`] for the rule.
fn event_repaint(event: &Event) -> Repaint {
    match event {
        // Lifecycle edges: a badge flips, a run starts or ends, a service faults.
        Event::ServiceArmed { .. }
        | Event::ServicePaused { .. }
        | Event::ServiceStopping { .. }
        | Event::ServiceQueued { .. }
        | Event::ServiceChecking { .. }
        | Event::ServiceCheckDone { .. }
        | Event::RunStarted { .. }
        | Event::RunOk { .. }
        | Event::RunFailed { .. }
        | Event::ServiceError { .. }
        | Event::ServiceCrashed { .. } => Repaint::Now,
        // In-progress detail of an in-flight run: the breadcrumb, and the once-per-run usage
        // stamp whose cost/turns cells only redraw with the rest of the row anyway.
        Event::StepEntered { .. } | Event::AgentFinished { .. } => Repaint::Coalesced,
        // Classified at `apply_frame`'s dedicated arm; unreachable through this one, but it
        // shares that arm's classifier so the two cannot hold a split verdict.
        Event::ServiceNextRun { next_ms, .. } => next_run_repaint(*next_ms),
        // An unknown event folds to nothing (the §3 skew rule).
        Event::Unknown => Repaint::None,
    }
}

/// Classify a next-run re-anchor by its polarity, for both [`apply_frame`]'s dedicated arm
/// and [`event_repaint`]'s unreachable twin.
///
/// A *clearing* (`None`) next-run is the visible half of a run on a poller: the woken poll
/// loop blanks the countdown before it polls ("an Idle badge with a dead countdown is a lie",
/// ADR-0070 §5), so it is a state change the operator must see on the frame that carried it,
/// not one the overview may hold back to the 1 Hz heartbeat. A live re-anchor (`Some`) is the
/// per-beat countdown stamp the coalescing exists to throttle — `Next` only ticks at the held
/// render clock anyway.
fn next_run_repaint(next_ms: Option<u64>) -> Repaint {
    match next_ms {
        None => Repaint::Now,
        Some(_) => Repaint::Coalesced,
    }
}

/// One wire [`ServiceState`]'s card metadata as the [`ServiceEvent`] `$variant` (`Added` or
/// `Changed`), for the three folds that cross a whole card: a pool's `Spawned`, and a
/// reload's `added` and `changed`.
macro_rules! card_event {
    ($variant:ident, $svc:expr) => {{
        let svc: ServiceState = $svc;
        ServiceEvent::$variant {
            service: svc.name,
            spec: ServiceSpec {
                trigger_label: svc.trigger_label,
                trigger_detail: svc.trigger_detail,
                trigger_fields: svc.trigger_fields,
                confined: svc.confined,
                group: svc.group,
                icon: svc.icon,
                description: svc.description,
                queue: svc.queue,
                queue_priority: svc.queue_priority,
                queue_capacity: svc.queue_capacity,
                is_poller: svc.is_poller,
            },
        }
    }};
}

/// Fold one inbound wire [`Frame`] into the model. An `Event` maps to the shared
/// [`ServiceEvent`] reducer (folds by name; unknown services ignored — §8), a `Log`
/// routes through the reused `ChannelLogSink` (drained separately into the ring), a
/// `Trace` folds into its service's run tree (ADR-0068, the structural sibling of the
/// log fold; unknown services ignored the same way), a
/// meta-`Error` and a meta-`Reloaded` (the `Ctrl+R` reload outcome) both flash — and a
/// `Reloaded` additionally folds its per-service reconcile verdicts (ADR-0028 across the
/// ADR-0060 split): each `added` service becomes a card with its full trigger label +
/// sandbox flag, each `orphaned` lights the 🪦 marker, each `adopted` clears it, and each
/// `dropped` (removed + not running) has its card pulled from the dashboard. Every
/// other frame (snapshot / command / unknown meta / unknown) is ignored.
///
/// Returns how urgently the fold wants paint ([`Repaint`]) — the caller's draw trigger.
pub(crate) fn apply_frame<F>(
    frame: Frame,
    model: &mut DashboardModel,
    log_sink_for: &F,
    sinks: &mut HashMap<String, Arc<dyn LogSink>>,
) -> Repaint
where
    F: Fn(&str) -> Arc<dyn LogSink>,
{
    match frame {
        // The live next-run re-anchor (ADR-0070 §2) is a card-field stamp, not a state
        // transition, so it routes straight to `stamp_next_run` — the between-snapshots twin
        // of the snapshot seed's `now + next_ms` anchoring (`seed_from_snapshot`), not through
        // the `ServiceEvent` reducer. A poller re-reports each beat, keeping `Next` alive; a
        // `None` frame clears the deadline. Placed above the general `Event` arm so the
        // reducer never sees it.
        Frame::Event(Event::ServiceNextRun { service, next_ms }) => {
            let repaint = next_run_repaint(next_ms);
            let deadline =
                next_ms.and_then(|ms| Instant::now().checked_add(Duration::from_millis(ms)));
            model.stamp_next_run(&service, deadline);
            repaint
        }
        Frame::Event(event) => {
            let repaint = event_repaint(&event);
            if let Some(se) = event_to_service_event(event) {
                model.apply(se, Instant::now());
            }
            repaint
        }
        Frame::Log(log) => {
            let sink = sinks
                .entry(log.service.clone())
                .or_insert_with(|| log_sink_for(&log.service));
            // Carry the emitting node (ADR-0068) onto the re-minted ring line, so the client
            // can scope the body under its run-tree leaf. An old-daemon frame carries `None`.
            sink.write_line_tagged(engine_stream(log.stream), log.line.as_bytes(), log.node);
            // The line re-enters this loop through the sink channel and is drained in the same
            // iteration, so its repaint need is already stated once by `log_visible`.
            Repaint::None
        }
        // A trace event (ADR-0068) folds into its service's run tree — the structural
        // sibling of the `Log` fold. The proto→engine conversion is the inverse of the
        // host's engine→proto map; an unknown service (a card we lack) is ignored by
        // `apply_trace`, exactly as the log fold ignores one.
        Frame::Trace(t) => {
            let (service, event) = trace_to_engine(t);
            model.apply_trace(&service, event);
            // The high-rate telemetry stream: on screen only in the run view's tree pane.
            Repaint::Coalesced
        }
        // A **replayed** trace event: the daemon's on-attach run-tree backfill, served to this
        // client because it is remote and has no filesystem path of its own (ADR-0068 decision
        // 5's remote amendment). Identical payload, identical fold — the whole difference is
        // that history must not restamp the card's last-activity age, which the snapshot's
        // `last_activity_ms` already seeded from the daemon's own truth.
        //
        // `Now`, not the `Frame::Trace` stream's `Coalesced`: this is a **bounded, one-off**
        // seed the daemon drains to completion ahead of the first live frame, whose whole
        // purpose is to be on screen before the operator looks — the state the enum's `Now`
        // names. Coalescing it (`Coalesced` paints only in the run view) leaves a restored
        // peek painting its `empty` placeholder in the overview until the next 1 Hz heartbeat
        // rolls, up to a second late. The live `Trace` stream stays `Coalesced` because it is
        // **unbounded** (a `Now` per frame would paint every poll forever); the backfill burst
        // is finite, so the drive-loop drain (`repaint.max(..)`, one draw per iteration) folds
        // the whole burst — however deep the tree — to a single `Now` and one paint.
        Frame::Backfill(t) => {
            let (service, event) = trace_to_engine(t);
            model.apply_replayed_trace(&service, event);
            Repaint::Now
        }
        // A **served** `run.log` tail line: the log analogue of `Frame::Backfill`, served to this
        // client because it is remote and has no filesystem path of its own (ADR-0068 decision 5's
        // remote *log* amendment). It folds through the same ring path the live `Frame::Log` uses
        // (the seam is disarmed during the burst, so every served line is admitted), then — for a
        // busy service, on the `last` line — arms the ring's content-keyed seam from the served
        // texts, so the daemon's live replay of the in-progress run's trailing lines folds once.
        // The text is already the sanitized ring bytes (the daemon sanitized on its read), so it
        // is byte-identical to what a local backfill would have folded. An unknown service is
        // ignored inside `apply_served_log`, exactly as the log/trace folds ignore one.
        //
        // `Now`, for the reason `Frame::Backfill` uses it: a bounded, one-off seed the daemon
        // drains to completion ahead of the live stream, whose purpose is to be on screen before
        // the operator looks — the whole burst folds to one paint via the drive loop's coalescing.
        Frame::BackfillLog(bl) => {
            model.apply_served_log(
                &bl.service,
                stamp_to_engine(bl.stamp),
                bl.line,
                bl.busy,
                bl.last,
            );
            Repaint::Now
        }
        Frame::Meta(Meta::Error { message }) => {
            model.flash(Notice::DaemonError(message), Instant::now());
            Repaint::Now
        }
        // The daemon no-op'd a command this client sent: the settle event the optimistic edge
        // was waiting for will never come, so revert the card instead of leaving it
        // mid-transition with a ticking clock — the reducer also posts the refusal that says
        // so. A lifecycle edge like the other `Meta` arms — repaint now.
        Frame::Meta(Meta::ControlNoOp { service }) => {
            model.apply(ServiceEvent::ControlNoOp { service }, Instant::now());
            Repaint::Now
        }
        // A quitting daemon refused a command this client sent (ADR-0026's 2026-10-07
        // amendment): that service's quit stage has begun. Revert the card's optimistic edge
        // as a no-op does, and flash the daemon's reason — repaint now.
        Frame::Meta(Meta::ControlRefused { service, message }) => {
            model.apply(
                ServiceEvent::ControlRefused { service, message },
                Instant::now(),
            );
            Repaint::Now
        }
        // An orphan stopped, so the daemon pulled its card out of band from any reload — the
        // same fold a reload's `dropped` verdict takes, one name at a time. No flash: the
        // operator pressed the key, and a footer message for their own stop would be noise.
        Frame::Meta(Meta::Dropped { service }) => {
            model.apply(ServiceEvent::Dropped { service }, Instant::now());
            Repaint::Now
        }
        // An `instances auto` pool minted a copy, out of band from any reload: fold it
        // exactly as a reload's `added` list is — a full card from the carried seed, then
        // a re-sort onto the pool-spliced order so it lands beside its base rather than
        // appended past every configured service. No flash: the pool grows on its own
        // schedule, and a footer message per mint would be noise.
        Frame::Meta(Meta::Spawned { service, order }) => {
            let now = Instant::now();
            model.apply(card_event!(Added, *service), now);
            model.apply_config_order(&order);
            Repaint::Now
        }
        Frame::Meta(Meta::Reloaded {
            message,
            // The dashboard flashes the daemon's prose, and reads the machine-readable outcome
            // only for the line's class: a `Failed` reload kept the previous config, so it is
            // a refusal and wears the `✕`. An `Unknown` one (an older daemon) is not claimed
            // as either and reads as a plain report.
            outcome,
            added,
            changed,
            orphaned,
            adopted,
            dropped,
            stale,
            order,
            // The config's warnings are the one-shot `afkd reload`'s to print; the footer
            // flashes the verdict alone.
            warnings: _,
        }) => {
            let now = Instant::now();
            let failed = outcome == proto::ReloadOutcome::Failed;
            model.flash(Notice::Reload { message, failed }, now);
            // Render the reconcile outcome across the split: an added service becomes a
            // card carrying its full trigger label/detail + sandbox flag (not a husk), a
            // changed one has its existing card's metadata overwritten in place (a regroup
            // moves the row), an orphaned one lights the 🪦 marker, a re-adopted one
            // clears it.
            // Reusing the model's `ServiceEvent` handlers keeps the mid-session-add
            // ring-capacity logic in the model; the `Added` fold's `Stopped` badge is the
            // terminal truth, since a hot reload inserts parked and no `armed` `Event`
            // follows to move it — the operator's `s` is what arms the add.
            for svc in added {
                model.apply(card_event!(Added, svc), now);
            }
            for svc in changed {
                model.apply(card_event!(Changed, svc), now);
            }
            for service in orphaned {
                model.apply(ServiceEvent::Orphaned { service }, now);
            }
            for service in adopted {
                model.apply(ServiceEvent::Adopted { service }, now);
            }
            // A changed running service is staged, not bounced (ADR-0028): light its 🕸️
            // stale marker. Stale names are the running subset of the drift, disjoint from
            // added/dropped, so loop order is immaterial.
            for service in stale {
                model.apply(ServiceEvent::Staled { service }, now);
            }
            // A dropped service (removed + not running) has its card pulled entirely; the
            // names are disjoint from added/changed/orphaned/adopted, so loop order is
            // immaterial.
            for service in dropped {
                model.apply(ServiceEvent::Dropped { service }, now);
            }
            // Last, over the settled card set: normalize back to the daemon's config order,
            // so a service the `Added` fold appended lands at its config position (ADR-0066)
            // instead of after every card the boot seed knew. A no-change/failed reload (or
            // an older daemon) states no order and this is a no-op.
            model.apply_config_order(&order);
            Repaint::Now
        }
        // A lane's capacity moved — this dashboard's own `+`/`-`, another dashboard's, or
        // a reload putting the declared capacity back. The flash comes from *here* rather than
        // from the send (`ack_for` has no arm for the verb) for three reasons that are one
        // reason: the daemon's answer is the effective value, so a press at either bound still
        // flashes the number the lane actually holds — `0` reading as the pause it is — two
        // dashboards' footers agree, and the operator who did not press is told the lane
        // moved under them.
        Frame::Meta(Meta::QueueCapacity { queue, capacity }) => {
            let now = Instant::now();
            model.flash(
                Notice::Lane {
                    queue: queue.clone(),
                    capacity,
                },
                now,
            );
            model.apply(ServiceEvent::QueueCapacity { queue, capacity }, now);
            Repaint::Now
        }
        // The daemon host's load, sampled once a second on the daemon (ADR-0080): folded
        // straight onto the model, stamped with *this* client's `Instant` so the layout can
        // age it, and rendered by the list view's strip. The client samples nothing itself —
        // these five numbers describe the machine the daemon runs on, which under
        // `afkd @host:port top` is not the one this terminal is on.
        //
        // `Coalesced`, never `Now`: the strip lives in the list view, which the 1 Hz
        // heartbeat repaints anyway, and a `Coalesced` verdict is the one kind that *adds*
        // nothing to `should_draw` — a pending redraw, the heartbeat and a visible log pane
        // each paint on their own strength regardless, and the run view (where a `Coalesced`
        // frame does force a paint) does not draw the strip at all. So a load frame never
        // buys a paint between heartbeats.
        Frame::Meta(Meta::HostLoad {
            cpu_pct,
            mem_used,
            mem_total,
            rx_bps,
            tx_bps,
        }) => {
            model.set_host_load(
                HostLoad {
                    cpu_pct,
                    mem_used,
                    mem_total,
                    rx_bps,
                    tx_bps,
                },
                Instant::now(),
            );
            Repaint::Coalesced
        }
        // The daemon crossed its drain edge: enter `Quitting` live (a client already
        // attached at the edge). A late attacher instead seeds it from the snapshot flag.
        Frame::Meta(Meta::Quitting) => {
            model.begin_quitting(Instant::now());
            Repaint::Now
        }
        // `View` and `Command` are inbound-only (the client pushes them, the daemon never
        // sends them); a second `Snapshot`, the status, run-listing, readiness and findings-card
        // answers only the one-shot `afkd status` / `afkd runs` / `afkd doctor` /
        // `afkd validate` clients ever ask for (ADR-0079 §2b/§2d/§2f/§2g), and an unknown type
        // are ignored (§3 skew).
        Frame::Meta(
            Meta::Snapshot { .. }
            | Meta::Status { .. }
            | Meta::Runs { .. }
            | Meta::Doctor { .. }
            | Meta::Validate { .. }
            | Meta::Unknown,
        )
        | Frame::Command(_)
        | Frame::View(_)
        | Frame::Unknown => Repaint::None,
    }
}

/// Read one `\n`-delimited line, capping the buffer at [`proto::MAX_LINE`] the same way
/// the daemon does (`host.rs` handshake / mux loop). A hostile or buggy daemon — the real
/// threat model for `afkd @<remote-tcp> top` — could otherwise send a huge line with no
/// newline and make `BufReader::read_line` grow the client's buffer unboundedly. `take`
/// bounds each read to `MAX_LINE` bytes, so an over-cap line is drained in bounded chunks
/// that each fail to decode (skipped in [`read_loop`]) or error the handshake
/// ([`read_frame`]) — never buffered whole. Generic over `BufRead` so it is unit-testable
/// with an in-memory cursor.
fn read_capped_line<R: BufRead>(reader: &mut R, line: &mut String) -> io::Result<usize> {
    reader.by_ref().take(proto::MAX_LINE as u64).read_line(line)
}

/// The reader thread body: decode each `\n`-delimited line to a [`Frame`] and forward
/// it, skipping a lone malformed line (§3 skew rule) and exiting on EOF / read error or
/// once the receiver is gone. Shared with [`crate::control`], whose one-shot driver reads its
/// verdict off the same channel seam.
pub(crate) fn read_loop(mut reader: BufReader<ControlStream>, frames: mpsc::Sender<Frame>) {
    loop {
        let mut line = String::new();
        match read_capped_line(&mut reader, &mut line) {
            Ok(0) => return, // EOF: the daemon closed the connection
            Ok(_) => {
                if let Ok(frame) = proto::from_line::<Frame>(line.trim_end()) {
                    if frames.send(frame).is_err() {
                        return; // the drive loop is gone
                    }
                }
                // A malformed line is skipped best-effort (the §3 skew rule).
            }
            Err(_) => return,
        }
    }
}

/// The drive loop's control-flow outcome, lifted out so the dispatch is testable
/// (the client-side analogue of a supervised run's per-iteration step).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// Keep driving the shell.
    Continue,
    /// Detach and exit cleanly (a `q`, an abort key, or a terminal read error).
    Stop,
    /// The connection is lost (a broken write): hold the TUI and reconnect, don't exit.
    Lost,
}

/// The result of dispatching one polled control: the loop [`Step`] and whether the
/// control mutated visible model state (`redraw`) — the next iteration's paint trigger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Dispatched {
    step: Step,
    redraw: bool,
}

/// Whether `control` is refused *right now*: a drain is in flight and it is one of the verbs
/// [`afkd_tui::quitting_refuses`] names. That predicate is the display side's own table, so
/// the keys the footer stops advertising while quitting are exactly the ones gated here.
fn refused_now(model: &DashboardModel, control: &Control) -> bool {
    model.is_quitting() && afkd_tui::quitting_refuses(control)
}

/// One wire command plus the optimistic model edge it folds, if any.
type Dispatch = (proto::Command, Option<ServiceEvent>);

/// What [`top_command`] decided for one operator key: the batch to write, or why nothing
/// will be written. An enum rather than a `(commands, refusal)` pair, so "a refusal exactly
/// when nothing is sent" is the type's, not a convention — `Send` is never empty.
#[derive(Debug, Clone, PartialEq)]
enum TopCommand {
    /// The non-empty batch the key dispatches.
    Send(Vec<Dispatch>),
    /// Nothing reaches the wire, and this is the gate that swallowed the key.
    Refused(Refusal),
}

impl TopCommand {
    /// The batch this decision writes — empty for a refusal. Test-only: production matches,
    /// so it cannot drop the refusal on the floor.
    #[cfg(test)]
    fn sent(self) -> Vec<Dispatch> {
        match self {
            TopCommand::Send(batch) => batch,
            TopCommand::Refused(_) => Vec::new(),
        }
    }
}

/// Map a polled [`Control`] to the wire [`Command`]s it sends plus each optimistic model
/// edge to fold, gated by the selected row's state — the **decision** half, pure and
/// testable (no socket, no shell).
///
/// Mirrors the supervised run's control gating but emits **wire** commands (no
/// `ControlSender`, no recipe): the operator subset carries only
/// `Start`/`Stop`/`Run`/`Restart` plus the global `Reload`. `Reload` runs regardless of
/// selection (it is daemon-global). Every other verb fans out over
/// [`selected_targets`](DashboardModel::selected_targets) — one card for a service row, every
/// live copy for a multi-copy family's, or every member for a group header (ADR-0064) —
/// keeping only the eligible members
/// ([`command_for_card`] drops the rest).
///
/// A key that sends nothing comes back [`TopCommand::Refused`] with the reason minted by the
/// gate that swallowed it — the drain, the selection, or the card's own state — so the
/// status line says why without a second predicate re-deciding it.
fn top_command(control: &Control, model: &DashboardModel) -> TopCommand {
    // While the daemon is draining, refuse the global Reload: the restart reads the config
    // anyway, and forwarding it would only earn a `Meta::Error`. The service verbs and lane
    // capacity changes go through — a quit serves them per service, by its stop band, and answers one
    // it will not serve with `Meta::ControlRefused` (ADR-0026's 2026-10-07 amendment). The
    // refusal is read from the shared table, which the footer and `?` legend consult to hide
    // exactly these keys — one source of truth, so the two sides cannot drift.
    if refused_now(model, control) {
        return TopCommand::Refused(Refusal::Draining);
    }
    // Reload is the one global verb — no selected row required.
    if matches!(control, Control::Reload) {
        return TopCommand::Send(vec![(Command::Reload, None)]);
    }
    // The two lane verbs, ahead of the fan-out: they act on **a lane** — the one the selected
    // card names, or the one the selected `Queues` row *is* — never on a set of services, so a
    // group header (neither a card nor a lane) is refused and never raises a confirm modal.
    // The target is **absolute** — `current ± 1` off the capacity the selected row is
    // showing — so two dashboards pressing `+` in the same second
    // converge instead of stacking two deltas. No bound is applied here and none is checked:
    // the daemon clamps into `0..=MAX_QUEUE_CAPACITY` and broadcasts the capacity the lane
    // ends up holding, which is what flashes and what re-stamps every card on the lane. A row
    // whose daemon sent **no** capacity at all (`None` — wire skew, or a husk with no live
    // slot) has no number on screen to step from, so it is read as the default lane of one:
    // `+` asks for 2 and `-` asks for 0, and the broadcast then corrects. No optimistic edge
    // either: the number on screen is the daemon's, always.
    if let Control::QueueWiden | Control::QueueNarrow = control {
        // Two selections name a lane, and the keys are the two spellings of one verb: a
        // **service** row on a lane (`+`/`-`), read first, and a **lane row** in the `Queues`
        // section (`h`/`l`), the fallback. Both read the capacity the row in front of the
        // operator is showing — a card's own, or the lane's `max` over its members — so the
        // absolute target is computed off the number on screen either way. Neither resolving
        // is refused, naming what the selection is instead.
        let lane = match model.selected_card() {
            Some(card) if !card.queue.is_empty() => Ok((card.queue.clone(), card.queue_capacity)),
            Some(card) => Err(Refusal::NotOnAQueue {
                service: card.name.clone(),
            }),
            None => match (model.selected_queue(), model.selected_group()) {
                (Some((lane, capacity)), _) => Ok((lane.to_string(), capacity)),
                (None, Some(_)) => Err(Refusal::GroupNotQueue),
                (None, None) => Err(Refusal::NothingSelected),
            },
        };
        let (queue, capacity) = match lane {
            Ok(lane) => lane,
            Err(refusal) => return TopCommand::Refused(refusal),
        };
        let base = capacity.unwrap_or(1);
        let capacity = match control {
            Control::QueueWiden => base.saturating_add(1),
            _ => base.saturating_sub(1),
        };
        return TopCommand::Send(vec![(Command::QueueCapacity { queue, capacity }, None)]);
    }
    // Fan out to each targeted card, dropping the ineligible ones (the "skip the rest"
    // rule); the returned commands own their names, so the vec holds no borrow of `model`.
    let targets = model.selected_targets();
    if targets.is_empty() {
        // A lane row names no set of services, and an empty board names nothing at all.
        return TopCommand::Refused(match model.selected_queue() {
            Some((lane, _)) => Refusal::LaneNotService {
                lane: lane.to_string(),
            },
            None => Refusal::NothingSelected,
        });
    }
    let mut refusals = Vec::new();
    let mut batch = Vec::new();
    for card in targets {
        match command_for_card(control, card) {
            Ok(dispatch) => batch.push(dispatch),
            Err(refusal) => refusals.push(refusal),
        }
    }
    if !batch.is_empty() {
        return TopCommand::Send(batch);
    }
    // Nothing eligible. A group header refuses as the group — its members' reasons differ
    // and the operator pressed the key on the header — while a service row passes its one
    // card's own reason through. A multi-copy family's row refuses as the one service it
    // shows: in its folded state, or as poisoned when that is every copy's reason.
    TopCommand::Refused(
        match (
            model.selected_group(),
            model.selected_card().filter(|c| c.family.is_some()),
            verb_for(control),
        ) {
            (Some(group), _, Some(verb)) => Refusal::NothingInGroup {
                group: group.to_string(),
                verb,
            },
            (None, Some(row), _)
                if refusals
                    .iter()
                    .all(|r| matches!(r, Refusal::Poisoned { .. })) =>
            {
                Refusal::Poisoned {
                    service: row.name.clone(),
                }
            }
            (None, Some(row), _) => Refusal::CardState {
                service: row.name.clone(),
                badge: row.badge,
            },
            // `targets` was non-empty and nothing was sent, so every card left its reason here.
            _ => refusals.pop().unwrap_or(Refusal::NothingSelected),
        },
    )
}

/// The rows `services` show on, in order, each once: a copy of a multi-copy family reads as
/// its family's base ([`DashboardModel::row_name`]). What the confirm modal lists and the ack
/// counts — one family is one service, however many copies a key reached.
fn distinct_rows<'a>(
    model: &DashboardModel,
    services: impl Iterator<Item = &'a str>,
) -> Vec<String> {
    let mut rows: Vec<String> = Vec::new();
    for service in services {
        let row = model.row_name(service);
        if !rows.iter().any(|r| r == row) {
            rows.push(row.to_string());
        }
    }
    rows
}

/// The operator [`Verb`] a fan-out control carries out — the word its ack leads with and a
/// group refusal tails with. `None` for the controls that are not one of the five verbs.
fn verb_for(control: &Control) -> Option<Verb> {
    match control {
        Control::StartSelected => Some(Verb::Start),
        Control::StopSelected => Some(Verb::Stop),
        Control::ForceConfirmed => Some(Verb::ForceStop),
        Control::RunSelected => Some(Verb::Run),
        Control::RestartSelected => Some(Verb::Restart),
        _ => None,
    }
}

/// The confirm an operator fan-out key would raise over the current selection, or `None`
/// when it acts on ≤1 service — the instant path, which covers every individual-service row
/// as well as a group with a single eligible member. A multi-copy family counts as **one**
/// service: its row's key reaches every copy at once with no modal, as naming its base on the
/// CLI does (ADR-0047 #8, as amended 2026-10-20).
///
/// The displayed set is derived from [`top_command`]'s own output — the same source of truth
/// the dispatch writes from, not a re-implemented predicate — so the rows shown are the rows
/// dispatched, each family once ([`distinct_rows`]), and `skipped` is the selected rows
/// `command_for_card` left nothing eligible in.
/// A refused key needs no separate check: `top_command` refuses while the daemon is
/// draining, so it yields no confirm and falls through to the operator arm's refusal.
fn fanout_confirm(control: &Control, model: &DashboardModel) -> Option<(ConfirmVerb, Vec<String>)> {
    let TopCommand::Send(batch) = top_command(control, model) else {
        return None;
    };
    let targets = distinct_rows(
        model,
        batch
            .iter()
            .filter_map(|(command, _)| command_service(command)),
    );
    if targets.len() <= 1 {
        return None;
    }
    let selected = distinct_rows(
        model,
        model.selected_targets().iter().map(|c| c.name.as_str()),
    );
    let skipped = selected.len() - targets.len();
    let verb = match control {
        Control::StartSelected => ConfirmVerb::Start { skipped },
        Control::StopSelected => ConfirmVerb::Stop { skipped },
        Control::RunSelected => ConfirmVerb::Run { skipped },
        Control::RestartSelected => ConfirmVerb::Restart { skipped },
        // No other control fans out over a selection; the dispatch arm only offers these four.
        _ => return None,
    };
    Some((verb, targets))
}

/// Gate one card's state against a polled operator [`Control`], emitting the wire
/// [`Command`] plus the optimistic edge to fold — or the [`Refusal`] naming why the card
/// cannot take the op. The per-badge gating (`can_start`/`can_stop`/`can_run`, and the
/// `Restart` running/terminal split) is the exact per-service rule the footer advertises, so
/// a group op reuses one member-eligibility source of truth, and the refusal is read off the
/// same arm that swallowed the key.
fn command_for_card(control: &Control, card: &CardModel) -> Result<Dispatch, Refusal> {
    let name = card.name.clone();
    match control {
        // A **poisoned** (force-abandoned) card refuses a re-arm (Decision 2): its leaked
        // thread may still hold the trigger's claim, so `[s]` is gated off here as well as
        // suppressed in the footer — the client never sends a `Start` the daemon would no-op.
        Control::StartSelected if card.badge.can_start() && !card.poisoned => Ok((
            Command::Start {
                service: name.clone(),
            },
            Some(ServiceEvent::Starting { service: name }),
        )),
        Control::StopSelected if card.badge.can_stop() => Ok((
            Command::Stop {
                service: name.clone(),
            },
            Some(ServiceEvent::Stopping { service: name }),
        )),
        // The confirmed force-stop fans out over the selected targets, keeping only the
        // members actually wedged in `Stopping` (Decision 5) — a mixed group forces just the
        // stuck ones. No optimistic edge: the poisoned `Crashed` settles from the event.
        Control::ForceConfirmed if matches!(card.badge, Badge::Stopping) => {
            Ok((Command::Abandon { service: name }, None))
        }
        Control::RunSelected if card.badge.can_run() => Ok((Command::Run { service: name }, None)),
        // A live service restarts through the stop edge (optimistic `Stopping`); a
        // stopped/crashed one re-arms with no local edge (the daemon settles it via
        // events). A draining card (`Stopping`) is refused, as on the run side — its
        // thread is already joining and the supervisor drops the restart. No poison gate on
        // this arm: `can_stop()` refuses a `Crashed` card, which is what a poisoned one
        // always is, so it can only reach the terminal arm below.
        Control::RestartSelected if card.badge.can_stop() => Ok((
            Command::Restart {
                service: name.clone(),
            },
            Some(ServiceEvent::Stopping { service: name }),
        )),
        // …which carries the same poison gate `[s]` does: the daemon no-ops a `Restart` on a
        // force-abandoned service, and this arm mints no optimistic edge, so an ungated
        // dispatch would leave the ack asserting a `Restarting <name>` that never happened.
        Control::RestartSelected
            if matches!(card.badge, Badge::Stopped | Badge::Crashed) && !card.poisoned =>
        {
            Ok((Command::Restart { service: name }, None))
        }
        // The two poison gates above refuse on the flag, not the badge — a poisoned card is
        // `Crashed`, which `s`/`r` would otherwise take — so they name the flag.
        Control::StartSelected | Control::RestartSelected if card.poisoned => {
            Err(Refusal::Poisoned { service: name })
        }
        // Every other refusal is the badge's: the card is in a state the verb cannot leave.
        _ => Err(Refusal::CardState {
            service: name,
            badge: card.badge,
        }),
    }
}

/// The service a per-service wire [`Command`] names — `Reload` and the read-only queries, the
/// global ones, name none (nor does the lane verb, which names a queue, nor an unknown tag).
fn command_service(command: &proto::Command) -> Option<&str> {
    match command {
        Command::Start { service }
        | Command::Stop { service }
        | Command::Run { service }
        | Command::Restart { service }
        | Command::Abandon { service } => Some(service.as_str()),
        Command::Reload
        | Command::Status
        | Command::Runs { .. }
        | Command::Doctor
        | Command::Validate
        | Command::QueueCapacity { .. }
        | Command::Unknown => None,
    }
}

/// The footer acknowledgement one dispatched batch owes the operator: every verb that reached
/// the wire says so, whether or not its optimistic edge also flipped a badge — a badge flip is
/// invisible for a fan-out whose members are collapsed out of view, and a row that flickers is
/// not a sentence.
///
/// - the five operator verbs (the confirmed force included) — `{participle} {service}` for
///   one, `{participle} {count} {noun}` for a fan-out, the confirm modal's shape off the same
///   [`Verb`] table. `batch` is the **dispatched**, post-gate set, so the count is what
///   reached the wire rather than what was selected — counted in rows ([`distinct_rows`]), so
///   a key that reached a family's three copies acks `Stopping develop`;
/// - `Reload` — `Reloading config`, until the daemon's own verdict replaces it;
/// - the two lane verbs — `None`: their report is the daemon's `Meta::QueueCapacity`,
///   which carries the capacity the lane really holds after the clamp.
fn ack_for(control: &Control, batch: &[Dispatch], model: &DashboardModel) -> Option<Notice> {
    if matches!(control, Control::Reload) {
        return Some(Notice::Ack(Ack::Reload));
    }
    let verb = verb_for(control)?;
    let rows = distinct_rows(
        model,
        batch
            .iter()
            .filter_map(|(command, _)| command_service(command)),
    );
    match rows.as_slice() {
        [] => None,
        [service] => Some(Notice::Ack(Ack::Service {
            verb,
            service: service.clone(),
        })),
        _ => Some(Notice::Ack(Ack::Fanout {
            verb,
            count: rows.len(),
        })),
    }
}

/// Carry out one [`top_command`] decision: a refusal is posted to the footer and nothing is
/// written; a batch is written to the wire, folding each optimistic edge, and acknowledged in
/// the footer ([`ack_for`]). `Err(())` is a broken write — the caller's [`Step::Lost`].
///
/// Both dispatch sites route through here: a single-row verb comes off the operator arm, a
/// group verb only ever reaches the wire through the confirm modal's `y`, so one helper is
/// what keeps the two from drifting. The ack is computed before the loop (which moves the
/// commands into frames) but posted after it, so a fan-out that died mid-write leaves no
/// `Running 3 services` on screen for a session that just ended.
fn dispatch_commands(
    control: &Control,
    decision: TopCommand,
    model: &mut DashboardModel,
    writer: &mut dyn FnMut(&Frame) -> io::Result<()>,
    now: Instant,
) -> Result<(), ()> {
    let commands = match decision {
        TopCommand::Send(commands) => commands,
        TopCommand::Refused(refusal) => {
            model.flash(Notice::Refused(refusal), now);
            return Ok(());
        }
    };
    let ack = ack_for(control, &commands, model);
    for (command, edge) in commands {
        if writer(&Frame::Command(command)).is_err() {
            return Err(());
        }
        if let Some(edge) = edge {
            model.apply(edge, now);
        }
    }
    if let Some(notice) = ack {
        model.flash(notice, now);
    }
    Ok(())
}

/// The effectful half of the dispatch: apply one polled control's model/wire effect and
/// return the loop [`Step`] + redraw. `Quit` (and a terminal read error) detach; a pure
/// selection/filter `Intent` mutates the model; the five operator keys route through
/// [`top_command`] into [`dispatch_commands`], which writes the wire command (a broken write
/// signals a lost connection), folds the optimistic edge and acks the ack-less verbs in the
/// footer; everything else is a no-op.
///
/// Whatever the control did, the model's fold state is compared against `last_view`
/// afterwards and pushed as one [`Frame::View`] when it moved (ADR-0066 amendment) — so an
/// expand/collapse/peek reaches the daemon on the keystroke that made it, not at a detach a
/// killed connection never gets to make. A control that left the fold alone (every selection
/// move, every operator verb) pushes nothing.
fn dispatch_top_control(
    ctl: Result<Control, ()>,
    model: &mut DashboardModel,
    writer: &mut dyn FnMut(&Frame) -> io::Result<()>,
    now: Instant,
    last_view: &mut ViewState,
) -> Dispatched {
    let redraw = match &ctl {
        // `q`/`Ctrl-C` detach the client (exit 0) — a pure observer never drains the
        // daemon (§1). A terminal read error detaches too, so the RAII guard restores the
        // terminal rather than spinning on broken input.
        Ok(Control::Quit) | Err(()) => {
            return Dispatched {
                step: Step::Stop,
                redraw: false,
            }
        }
        // A pure selection/filter intent applies to the local model (the client is not
        // quitting, so there is no drain frame to gate against).
        Ok(Control::Intent(intent)) => {
            model.apply_intent(intent.clone());
            true
        }
        // The **second `x`** — a `Stop` gesture whose selection includes ≥1 service already
        // wedged in `Stopping` — opens the force-stop confirm modal instead of writing (the
        // first press already sent the `Stop`; ADR-0026). A mixed group captures only its
        // `Stopping` members (Decision 5), and a multi-copy family is listed once, as its row.
        // A `Stop` on a live `Idle`/`Busy` card (no `Stopping` target) falls through to the
        // plain-stop wire path below.
        Ok(Control::StopSelected)
            if !refused_now(model, &Control::StopSelected)
                && model
                    .selected_targets()
                    .iter()
                    .any(|c| matches!(c.badge, Badge::Stopping)) =>
        {
            let targets = distinct_rows(
                model,
                model
                    .selected_targets()
                    .iter()
                    .filter(|c| matches!(c.badge, Badge::Stopping))
                    .map(|c| c.name.as_str()),
            );
            model.request_confirm(ConfirmVerb::Force, targets);
            true
        }
        // An operator key that would fan out over **>1** service opens the confirm modal
        // instead of writing (ADR-0026): a group `t`/`s`/`x`/`r` reaches every member at once,
        // so a multi-service op must state what it is about to do and wait for a `y`. Placed
        // **after** the force arm on purpose — an `x` whose selection holds a `Stopping` member
        // is the force gate, not a plain group stop. A single-eligible key skips this arm (see
        // [`fanout_confirm`]'s `> 1`) and stays instant on the operator path below.
        Ok(
            control @ (Control::StartSelected
            | Control::StopSelected
            | Control::RunSelected
            | Control::RestartSelected),
        ) if fanout_confirm(control, model).is_some() => {
            // `Some` by the guard; recomputed rather than unwrapped (the crate denies
            // `expect`), and `fanout_confirm` is a pure read of the same model.
            if let Some((verb, targets)) = fanout_confirm(control, model) {
                model.request_confirm(verb, targets);
            }
            true
        }
        // The confirm modal's `y`: read the pending verb, synthesize its emit control, re-gate
        // through `top_command` (honest if a daemon event flipped a member's badge while the
        // modal was up — the dispatched set may be a subset of the displayed one, never a
        // superset), and hand the batch to the shared [`dispatch_commands`]. A broken write is
        // a lost connection. `take_confirm` closes the modal.
        Ok(Control::ConfirmAccepted) => {
            let control = match model.take_confirm() {
                Some(PendingConfirm {
                    verb: ConfirmVerb::Force,
                    ..
                }) => Control::ForceConfirmed,
                Some(PendingConfirm {
                    verb: ConfirmVerb::Run { .. },
                    ..
                }) => Control::RunSelected,
                Some(PendingConfirm {
                    verb: ConfirmVerb::Start { .. },
                    ..
                }) => Control::StartSelected,
                Some(PendingConfirm {
                    verb: ConfirmVerb::Stop { .. },
                    ..
                }) => Control::StopSelected,
                Some(PendingConfirm {
                    verb: ConfirmVerb::Restart { .. },
                    ..
                }) => Control::RestartSelected,
                // Only emitted while the modal is up, so `take_confirm` is always `Some`; a
                // missing pending is a no-op rather than an unwrap.
                None => {
                    return Dispatched {
                        step: Step::Continue,
                        redraw: false,
                    }
                }
            };
            let decision = top_command(&control, model);
            if dispatch_commands(&control, decision, model, &mut *writer, now).is_err() {
                return Dispatched {
                    step: Step::Lost,
                    redraw: false,
                };
            }
            // The modal closed, so the frame moved even when the re-gate dispatched nothing —
            // and then the footer says why.
            true
        }
        // The confirm modal's `n`/`Esc`: dismiss it, nothing reaches the wire.
        Ok(Control::ConfirmCancelled) => {
            model.cancel_confirm();
            true
        }
        // The operator subset: resolve the wire command + optimistic edge, write it, fold.
        // A group key over >1 eligible member is intercepted above, so `Start`/`Stop`/`Run`/
        // `Restart` reach here only for the instant ≤1-eligible case.
        Ok(
            control @ (Control::StartSelected
            | Control::StopSelected
            | Control::RunSelected
            | Control::RestartSelected
            | Control::Reload
            // The two lane verbs ride the same path: one command, no optimistic edge, and no
            // confirm modal — they act on the selected card's lane rather than fanning out
            // over a set of services, so there is no blast radius to state before pressing.
            | Control::QueueWiden
            | Control::QueueNarrow),
        ) => {
            // A group op fans out to N per-service commands; write each, fold each optimistic
            // edge, and ack in the footer. A refused key writes nothing and says why there
            // instead — either way the footer moved, so repaint. A broken write on *any*
            // command is a *lost connection* (the daemon went away), not a quit: signal `Lost`
            // so the loop reconnects rather than exiting.
            let decision = top_command(control, model);
            if dispatch_commands(control, decision, model, &mut *writer, now).is_err() {
                return Dispatched {
                    step: Step::Lost,
                    redraw: false,
                };
            }
            true
        }
        // `ForceConfirmed` is synthesized inside the `ConfirmAccepted` arm (the force-emit
        // control) and handed straight to `top_command` — no key polls it, so it never reaches
        // this dispatch match as a live control. Present only to keep the match exhaustive.
        Ok(Control::ForceConfirmed) => false,
        // The terminal changed shape: the frame on screen is stale, so ask for a repaint.
        // Neither the model nor the wire is touched, so the fold cannot have moved and the
        // `view_state()` push below is a no-op by construction — the reflow only relays out
        // the frame the operator is already looking at, on the held render clock.
        Ok(Control::Redraw) => true,
        // An idle tick changes nothing — nothing to paint.
        Ok(Control::Continue) => false,
    };
    // Push the fold state when this control moved it (ADR-0066 amendment). Deduped against
    // the last pushed value, so the keystroke-rate path writes at most one ~50-byte frame per
    // *actual* fold change; a broken write is a lost connection, like any other. The early
    // `Step::Stop`/`Step::Lost` returns above skip this deliberately — the session is over.
    // The comparison itself is two small vectors off the `BTreeSet`s, cheap enough to run on
    // every control (the idle tick included) rather than enumerating which controls can move
    // the fold — a list that would silently rot the next time one is added.
    let view = model.view_state();
    if view != *last_view {
        if writer(&Frame::View(view_to_wire(&view))).is_err() {
            return Dispatched {
                step: Step::Lost,
                redraw: false,
            };
        }
        *last_view = view;
    }
    Dispatched {
        step: Step::Continue,
        redraw,
    }
}

/// The dashboard model a fresh attach starts from — the initial one and every reconnect:
/// [`seed_from_snapshot`] over the attach, then, on a local attach, **every** service's run
/// tree, activity peek, and log view from its latest persisted run on disk
/// (ADR-0068/ADR-0063) — the durable files are the only source (no daemon ring), read on
/// demand before any live frame folds. A TCP client has no filesystem path: the *daemon*
/// serves it the tree half of this read instead, as a `Frame::Backfill` burst on the
/// connection it just attached over, so nothing is read here.
fn attached_model(attached: &Attached, target: &Target) -> DashboardModel {
    let mut model = seed_from_snapshot(
        &attached.services,
        &attached.daemon,
        target,
        attached.quitting_ms,
        attached.daemon_uptime_ms,
        attached.view.as_ref(),
    );
    if target.is_local() {
        crate::backfill::backfill_latest_runs(
            &mut model,
            &attached.services,
            crate::paths::state_dir().as_deref(),
        );
    }
    model
}

/// Seed the dashboard model from the attach snapshot (ADR-0060 §3): one card per
/// service (name, trigger label/detail, sandbox flag, and a badge derived from the
/// coarse state), the header labelled with the endpoint (the socket path or TCP address —
/// there is no config path on the wire), the wall-clock anchor read once via
/// [`SystemWallClock`], and the header version stamped to the
/// `daemon`'s wire version so it names the daemon it watches. Called on the initial attach
/// and every re-attach, so a self-updated daemon's new version re-seeds cleanly.
///
/// When `quitting_ms` is `Some` (the daemon was already draining at attach), the fresh model
/// is moved straight into `Quitting` via [`begin_quitting`](DashboardModel::begin_quitting) —
/// the post-seed setter that survives a re-attach mid-drain (the `Meta::Quitting` broadcast is
/// transient, so a late client learns of the drain only from the snapshot) — with the drain's
/// start back-dated by that age, the same trick `daemon_uptime_ms` gets, so the header reads
/// the drain's true age and not the age of this connection. Its view/filter/help resets are
/// no-ops on a just-built model, so only `run_state` moves.
///
/// When `view` is `Some` (the daemon is holding a client's fold state, ADR-0066 amendment),
/// the fresh model's expanded groups and open peeks are restored from it post-seed, so a
/// reconnect resumes the board the operator left rather than a fully-collapsed one. The
/// restore lives here — in the one "seed the model from the snapshot" function — so a future
/// call site cannot silently skip it.
///
/// `pub(crate)` so [`crate::parity`] can drive the **real** remote seam in its activity-parity
/// assertion rather than re-implementing it (the same justification `backfill_latest_runs`
/// carries).
pub(crate) fn seed_from_snapshot(
    services: &[ServiceState],
    daemon: &str,
    target: &Target,
    quitting_ms: Option<u64>,
    daemon_uptime_ms: u64,
    view: Option<&proto::ViewState>,
) -> DashboardModel {
    let now = Instant::now();
    let cards = services
        .iter()
        .map(|svc| {
            let mut card =
                CardModel::seed(svc.name.clone(), svc.trigger_label.clone(), svc.confined);
            card.trigger_detail.clone_from(&svc.trigger_detail);
            card.trigger_fields.clone_from(&svc.trigger_fields);
            card.group.clone_from(&svc.group);
            card.icon.clone_from(&svc.icon);
            // The service's own sentence, so a cold attach opens the info page on the same
            // `About` band a client attached across the reload already reads.
            card.description.clone_from(&svc.description);
            card.queue.clone_from(&svc.queue);
            // The level rides beside the lane: a cold attach reads the pair the info view's
            // `Queue` row renders, not just the bucket.
            card.queue_priority.clone_from(&svc.queue_priority);
            // …and so does the lane's **live** capacity, which the daemon reads off its registry
            // at snapshot time: a client attaching after somebody's `+` seeds the runtime
            // number, and its own first `+` moves from that rather than from the declared one.
            card.queue_capacity = svc.queue_capacity;
            // A removed-but-running orphan carries its 🪦 marker in the snapshot (host
            // folds the reconcile verdict into the entry), so a cold attach and a reconnect
            // both light it — not only a client attached at the reload instant.
            card.orphan = svc.orphan;
            // A changed-but-running stale service carries its 🕸️ marker in the snapshot (host
            // folds the reconcile verdict into the entry), so a cold attach and a reconnect
            // both light it — not only a client attached at the reload instant.
            card.stale = svc.stale;
            card.badge = badge_from_state(&svc.state);
            // Re-seed the poison bit from the snapshot so a reconnect brings a force-abandoned
            // service back poisoned — `[s]` stays suppressed and the re-arm dispatch still
            // refuses it — rather than as a plain re-armable `Crashed` (blocking #2). Set
            // directly (like the badge), not via a fold, so it survives the seed.
            card.poisoned = svc.poisoned;
            // The poller bit rides the wire (ADR-0070 §4b): mirror it onto the card. It is
            // render-unused since the `~` sigil was dropped, but stays plumbed for a possible
            // future poller/scheduler view. Set directly (like the badge), not via a fold, so
            // it survives the seed.
            card.is_poller = svc.is_poller;
            // Seed the cumulative usage from the daemon's per-service totals,
            // so the header `tok`/`$` and the info-view per-service usage reflect the daemon's
            // real session spend at attach — not a client-side zero. Re-derived fresh on every
            // re-attach, so a reconnect re-stamps to the daemon's now-larger totals instead of
            // resetting to 0. The live `AgentFinished` fold (`model.rs`) adds post-attach
            // finishes on top; the daemon only broadcasts a finish *after* the client
            // registered (host `emit`'s lock), so no double-count.
            card.tokens_total = svc.tokens;
            card.cost_total = svc.cost;
            card.turns_total = svc.turns;
            // Seed the run history the same way and for the same reason: the daemon folds it
            // off its own run dirs at boot and keeps it current, so the info view's `Runs`,
            // `Failures`, `Stats`, `Total run time` and `Avg run time` read the whole history
            // on the first frame after attach — on **both** transports, since a TCP client
            // runs no local backfill — instead of the zeros a client-session fold starts at.
            // Re-derived fresh on every re-attach, so a reconnect re-stamps to the daemon's
            // now-larger totals rather than resetting or double-counting; the live
            // `RunOk`/`RunFailed` fold (`model.rs`) adds post-attach runs on top, and the
            // daemon only broadcasts a completion *after* the client registered (host
            // `emit_guarded`'s lock), so a run crossing the attach instant counts once. The
            // ok-run *count* needs no field of its own: it is `runs - fail`.
            card.runs = svc.runs_total;
            card.fail = svc.run_failures_total;
            card.busy_total = Duration::from_millis(svc.run_time_total_ms);
            card.ok_busy_total = Duration::from_millis(svc.ok_run_time_total_ms);
            // Anchor the next-run deadline on the client's own monotonic clock: the wire
            // carried the remaining `next_ms`, so `now + next_ms` re-anchors it locally and
            // the `Next` cell counts down skew-free (ADR-0070 §2) — re-derived fresh on each
            // re-attach. Placed after the direct badge set (not routed through `enter`, which
            // clears it), so the seeded deadline survives; `None` on the wire leaves it blank.
            card.next_run_at = svc
                .next_ms
                .and_then(|ms| now.checked_add(Duration::from_millis(ms)));
            // Seed the in-flight marker for a run already running at attach, back-dated to
            // its real start (`now − busy_ms`) so the `Liveness` `busy …` elapsed counts up from
            // the moment the run began — not from when `top` connects. An older daemon sends no
            // `busy_ms`; fall back to the attach instant for a busy card so the elapsed still
            // ticks (it just cannot recover the pre-attach span).
            if svc.busy_ms > 0 {
                card.in_flight_since = now
                    .checked_sub(Duration::from_millis(svc.busy_ms))
                    .or(Some(now));
            } else if matches!(card.badge, Badge::Busy) {
                card.in_flight_since = Some(now);
            }
            // Anchor last-activity on the client's own monotonic clock from the wire's
            // idle-since (`now − last_activity_ms`), for **every** service — busy included, so
            // a group with a busy member reads the correct rollup age immediately on attach
            // rather than jumping once the first live frame lands. It is also the only seed a
            // TCP attach runs (no backfill), so a remote `top` seeds all services — and the
            // local backfill re-asserts this very value. `checked_sub` saturates a would-be-negative
            // anchor near process boot; `None` on the wire — a service with no run on disk,
            // since the daemon boot-seeds this value from its own run dirs — leaves it blank,
            // the only remaining source on both transports (the local backfill re-asserts this
            // very value rather than reading disk itself).
            card.last_activity_at = svc
                .last_activity_ms
                .and_then(|ms| now.checked_sub(Duration::from_millis(ms)));
            // Anchor the state dwell on the client's own monotonic clock from the wire's
            // state age (`now − state_ms`), so a service that has been `Stopping` for an hour
            // reads that hour on a fresh attach instead of counting up from 0 — the `busy_ms`
            // treatment for the states with no run clock. Placed after the direct badge set
            // (not routed through `enter`, which would re-stamp it to `now`), so the back-date
            // survives; `DashboardModel::seed` then fills the attach instant for a `None`,
            // which is what an older daemon (no field) degrades to.
            card.state_entered_at = svc
                .state_ms
                .and_then(|ms| now.checked_sub(Duration::from_millis(ms)));
            card
        })
        .collect();
    // `model.started` stays the **attach instant** — the anchor the info-view time-of-day
    // and the per-card fallback measure from. Only the header `up` back-dates (below), so
    // the tod projection and busy-run back-dating above keep reading the attach instant.
    let mut model = DashboardModel::seed(target.label(), now, cards);
    // Hide the default local socket, name a remote endpoint: `seed` stores the label
    // unconditionally (keeping its `Into<String>` arg), so the app resets the header target
    // to what should actually show — `None` for the default UDS, `Some(ip:port)` for a TCP
    // attach that labels which daemon the header watches.
    model.target = target.display();
    // Read the real wall clock once (ADR-0034 §1): seconds since local midnight at attach.
    let civil = SystemWallClock.civil_now("");
    let started_tod =
        u32::from(civil.hour) * 3600 + u32::from(civil.minute) * 60 + u32::from(civil.second);
    model.started_tod = started_tod;
    // Back-date the header `up` anchor to the watched daemon's boot, reconstructed on the
    // client's OWN monotonic clock: `up_since = now − daemon_uptime`. The wire carried a
    // duration measured entirely on the daemon's clock, so the two machines' wall clocks are
    // never subtracted — a clock-skewed remote daemon still reads the true uptime. Re-derived
    // on every re-attach, so a reconnect jumps to the daemon's now-larger uptime, not 0. An
    // older daemon omits the field (`daemon_uptime_ms == 0`) → `up_since = now`, the header
    // falling back to the attach instant (today's degraded-but-not-broken behaviour).
    model.up_since = now
        .checked_sub(Duration::from_millis(daemon_uptime_ms))
        .unwrap_or(now);
    // Stamp the daemon's wire version so the header names the daemon it watches, not the
    // client build rendering it — re-read on every re-attach (a self-updated daemon).
    model.version = daemon.to_string();
    // A daemon already draining at attach seeds `Quitting` — the re-attach path the
    // transient `Meta::Quitting` broadcast cannot reach. The drain's start is reconstructed
    // on the client's own monotonic clock exactly as `up_since` is two statements above, so
    // the header counts the drain's true age instead of restarting at `0s` per connection
    // (`checked_sub` guards the same near-boot corner: a client younger than the drain age
    // falls back to `now`).
    if let Some(quitting_ms) = quitting_ms {
        model.begin_quitting(
            now.checked_sub(Duration::from_millis(quitting_ms))
                .unwrap_or(now),
        );
    }
    // Restore the fold the daemon was holding (ADR-0066 amendment). After `begin_quitting`,
    // which resets the *view mode* but never the fold sets — so a re-attach mid-drain keeps
    // both. Names the config has since dropped are inert. The restore **replaces**
    // `expanded`, so it wins over `seed`'s boot expansion — correct: it is the fold the
    // operator left. The daemon holds `None` until some client pushes, so a first attach
    // keeps the seed.
    if let Some(view) = view {
        model.restore_view_state(&view_from_wire(view));
    }
    model
}

/// Convert the model's view state to its wire twin (ADR-0066 amendment) — the client-side
/// half of the `afkd-tui`/`proto` seam, beside [`trace_to_engine`]'s inverse pair. Both
/// vectors arrive in `BTreeSet` order, which the wire preserves.
fn view_to_wire(view: &ViewState) -> proto::ViewState {
    proto::ViewState {
        expanded: view.expanded.clone(),
        peeked: view.peeked.clone(),
        grouped: view.grouped,
        busy_only: view.busy_only,
    }
}

/// Convert a wire view state to the model's — the inverse of [`view_to_wire`]. The names are
/// carried verbatim: the daemon never validates them against its service set, and the model
/// treats an unknown one as inert.
fn view_from_wire(view: &proto::ViewState) -> ViewState {
    ViewState {
        expanded: view.expanded.clone(),
        peeked: view.peeked.clone(),
        grouped: view.grouped,
        busy_only: view.busy_only,
    }
}

/// Map a coarse wire state label ([`ServiceState::state`], the daemon's Badge string)
/// to a [`Badge`] — the inverse of `host::BroadcastReporter::emit`'s state folding. An
/// unknown label degrades to [`Badge::Idle`] (a live, waiting service) rather than
/// faulting.
fn badge_from_state(state: &str) -> Badge {
    match state {
        "starting" => Badge::Starting,
        "armed" => Badge::Idle,
        "busy" => Badge::Busy,
        "queued" => Badge::Queued,
        "checking" => Badge::Checking,
        "stopping" => Badge::Stopping,
        "stopped" => Badge::Stopped,
        "crashed" => Badge::Crashed,
        _ => Badge::Idle,
    }
}

/// Map a wire [`Event`] to the afkd-tui [`ServiceEvent`] the model folds — the inverse of
/// the host's `Reporter` → wire transcription ([`crate::host`]). The three timed variants
/// convert ms → [`Duration`]; usage passes through on `AgentFinished`. An unknown event
/// decodes to nothing (§3 skew rule) so a newer daemon's event never faults an older client.
fn event_to_service_event(event: Event) -> Option<ServiceEvent> {
    Some(match event {
        Event::ServiceArmed { service } => ServiceEvent::Armed { service },
        Event::ServicePaused { service, paused } => ServiceEvent::Paused { service, paused },
        Event::ServiceStopping { service } => ServiceEvent::Draining { service },
        Event::ServiceQueued { service, queue } => ServiceEvent::Queued { service, queue },
        Event::ServiceChecking { service } => ServiceEvent::Checking { service },
        Event::ServiceCheckDone { service } => ServiceEvent::CheckDone { service },
        Event::RunStarted { service } => ServiceEvent::RunStarted { service },
        Event::StepEntered {
            service,
            breadcrumb,
        } => ServiceEvent::StepEntered {
            service,
            breadcrumb,
        },
        Event::RunOk {
            service,
            elapsed_ms,
        } => ServiceEvent::RunOk {
            service,
            elapsed: Duration::from_millis(elapsed_ms),
        },
        Event::RunFailed {
            service,
            reason,
            elapsed_ms,
        } => ServiceEvent::RunFailed {
            service,
            reason,
            elapsed: Duration::from_millis(elapsed_ms),
        },
        Event::AgentFinished {
            service,
            turns,
            tokens,
            cost,
        } => ServiceEvent::AgentFinished {
            service,
            turns,
            tokens,
            cost,
        },
        Event::ServiceError { service, reason } => ServiceEvent::Errored { service, reason },
        Event::ServiceCrashed {
            service,
            reason,
            poisoned,
        } => ServiceEvent::Crashed {
            service,
            reason,
            poisoned,
        },
        // Handled upstream in `apply_frame` as a direct card-field stamp (a next-run
        // re-anchor is not a state transition), so it never folds through the reducer.
        Event::ServiceNextRun { .. } => return None,
        Event::Unknown => return None,
    })
}

/// Map the proto-local [`LogStream`] to the engine's `LogStream` (a 2-arm mirror) so
/// the reused sink sees the right stream tag.
fn engine_stream(stream: LogStream) -> EngineLogStream {
    match stream {
        LogStream::Stdout => EngineLogStream::Stdout,
        LogStream::Stderr => EngineLogStream::Stderr,
        // An unrecognised future stream is not an error; keep the line visible on
        // the neutral (non-`Stderr`) channel rather than dropping it (§3 skew rule).
        LogStream::Unknown => EngineLogStream::Stdout,
    }
}

/// Convert a wire [`Trace`] frame into the service name it belongs to plus the engine
/// [`TraceEvent`](afkd_engine::trace::TraceEvent) the client folds — the inverse of
/// `host::trace_event_to_wire`. `pub` so the `cli` e2e can fold a captured wire frame into a
/// real [`TraceTree`](afkd_tui::tracetree::TraceTree) "via the model" (the only reading
/// possible before the renderer card).
pub fn trace_to_engine(t: Trace) -> (String, EngineTraceEvent) {
    (t.service, trace_event_to_engine(t.event))
}

/// The proto→engine `TraceEvent` map. An [`Unknown`](TraceEvent::Unknown) op degrades to a
/// no-op close of a sentinel id (a fold ignores a `Closed` for an id it never opened, and
/// the per-service id allocator starts at 1), so a newer daemon's event never faults the
/// client — the same "ignore what you don't understand" posture the rest of the fold takes.
fn trace_event_to_engine(event: TraceEvent) -> EngineTraceEvent {
    match event {
        TraceEvent::Opened { node, at } => EngineTraceEvent::Opened {
            node: trace_node_to_engine(node),
            at: stamp_to_engine(at),
        },
        TraceEvent::Closed {
            id,
            status,
            elapsed_ms,
            out,
            cost,
            turns,
            tokens,
        } => EngineTraceEvent::Closed {
            id,
            status: status_to_engine(status),
            elapsed_ms,
            out: out.and_then(outsize_to_engine),
            cost,
            turns,
            tokens,
        },
        TraceEvent::Relabeled { id, label } => EngineTraceEvent::Relabeled { id, label },
        // An unknown op is dropped: a `Closed` for id 0 is a no-op (the fold ignores a close
        // of an id it never opened — the per-service id allocator starts at 1).
        TraceEvent::Unknown => EngineTraceEvent::Closed {
            id: 0,
            status: EngineNodeStatus::Ok,
            elapsed_ms: 0,
            out: None,
            cost: None,
            turns: None,
            tokens: None,
        },
    }
}

/// Map a wire [`TraceNode`] to the engine's node. An unknown [`NodeKind::Unknown`] (a newer
/// daemon's kind) degrades to [`Cmd`](EngineNodeKind::Cmd) — a neutral leaf that folds
/// without faulting, since the tree structure is carried by the ids, not the kind.
fn trace_node_to_engine(node: TraceNode) -> EngineTraceNode {
    EngineTraceNode {
        id: node.id,
        parent: node.parent,
        kind: kind_to_engine(node.kind),
        label: node.label,
        detail: node.detail,
    }
}

/// Map a wire [`NodeKind`] to the engine's. The client-only [`Unknown`](NodeKind::Unknown)
/// (an unrecognised kind from a newer daemon) degrades to `Cmd`.
fn kind_to_engine(kind: NodeKind) -> EngineNodeKind {
    match kind {
        NodeKind::Workflow => EngineNodeKind::Workflow,
        NodeKind::Agent => EngineNodeKind::Agent,
        NodeKind::Cmd => EngineNodeKind::Cmd,
        NodeKind::Tool => EngineNodeKind::Tool,
        NodeKind::Sandbox => EngineNodeKind::Sandbox,
        NodeKind::Worktree => EngineNodeKind::Worktree,
        NodeKind::Guard => EngineNodeKind::Guard,
        NodeKind::Parallel => EngineNodeKind::Parallel,
        NodeKind::Repeat => EngineNodeKind::Repeat,
        NodeKind::Sleep => EngineNodeKind::Sleep,
        NodeKind::Fs => EngineNodeKind::Fs,
        NodeKind::Lifecycle => EngineNodeKind::Lifecycle,
        NodeKind::Unknown => EngineNodeKind::Cmd,
    }
}

/// Map a wire [`NodeStatus`] to the engine's terminal status. The engine has no `Unknown`
/// variant (it is the client's own reconciliation status the fold assigns, never a status
/// the daemon *sends*), so a wire [`Unknown`](NodeStatus::Unknown) — only reachable from a
/// newer daemon — degrades to [`Failed`](EngineNodeStatus::Failed) (a terminal close).
fn status_to_engine(status: NodeStatus) -> EngineNodeStatus {
    match status {
        NodeStatus::Ok => EngineNodeStatus::Ok,
        NodeStatus::Failed => EngineNodeStatus::Failed,
        NodeStatus::Skipped => EngineNodeStatus::Skipped,
        NodeStatus::Killed => EngineNodeStatus::Killed,
        NodeStatus::Running => EngineNodeStatus::Running,
        NodeStatus::Unknown => EngineNodeStatus::Failed,
    }
}

/// Map a wire [`OutSize`] to the engine's. An unknown [`Unknown`](OutSize::Unknown) (a newer
/// daemon's output kind) yields `None` — the node simply shows no output size.
fn outsize_to_engine(out: OutSize) -> Option<EngineOutSize> {
    Some(match out {
        OutSize::Lines { n } => EngineOutSize::Lines(n),
        OutSize::Bytes { n } => EngineOutSize::Bytes(n),
        OutSize::Diff { added, removed } => EngineOutSize::Diff { added, removed },
        OutSize::Unknown => return None,
    })
}

/// Map a wire [`TraceStamp`] to the engine's [`StampTime`](afkd_engine::logclock::StampTime).
pub(crate) fn stamp_to_engine(at: TraceStamp) -> StampTime {
    StampTime {
        year: at.year,
        month: at.month,
        day: at.day,
        hour: at.hour,
        minute: at.minute,
        second: at.second,
        millis: at.millis,
    }
}

/// Frame `msg` as a JSONL line and write it (`to_line` + `\n` + flush) — the framing
/// the codec leaves to the I/O layer.
pub(crate) fn write_frame<W: Write, T: serde::Serialize>(w: &mut W, msg: &T) -> io::Result<()> {
    w.write_all(proto::to_line(msg).as_bytes())?;
    w.write_all(b"\n")?;
    w.flush()
}

/// Read one `\n`-delimited line and decode it as `T`. Maps EOF and a read fault to a
/// [`ProtoError::Decode`](crate::proto::ProtoError::Decode)-adjacent error via a plain
/// `io::Error`, so the handshake's caller reports a clear line either way.
fn read_frame<T: serde::de::DeserializeOwned>(
    reader: &mut BufReader<ControlStream>,
) -> Result<T, io::Error> {
    let mut line = String::new();
    if read_capped_line(reader, &mut line)? == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "daemon closed the connection during the handshake",
        ));
    }
    proto::from_line::<T>(line.trim_end()).map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::endpoint::DEFAULT_TOP_PORT;
    use crate::proto::ReloadOutcome;
    use afkd_engine::testutil::RecordingSink;
    use afkd_tui::UiIntent;

    /// A card in a named badge state (bypassing `CardModel::seed`'s `Starting` default).
    fn card(name: &str, badge: Badge) -> CardModel {
        let mut card = CardModel::seed(name, "interval 1h", false);
        card.badge = badge;
        card
    }

    /// A model whose selection sits on row 0, for the control-gating tests.
    fn model_with(cards: Vec<CardModel>) -> DashboardModel {
        DashboardModel::seed("sock", Instant::now(), cards)
    }

    /// One minimal wire service — the base every snapshot fixture below overrides.
    fn seed_service() -> ServiceState {
        ServiceState {
            name: "web".into(),
            state: "armed".into(),
            trigger_label: "interval 30s".into(),
            trigger_detail: "interval · every 30s".into(),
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

    /// The sink factory for a fold that must mint none: every frame these tests fold
    /// outside [`verdicts`] is a meta, event or trace frame.
    fn no_sink(_: &str) -> Arc<dyn LogSink> {
        unreachable!("this frame mints no sink")
    }

    #[test]
    fn read_capped_line_bounds_an_oversized_line_but_still_reads_a_following_frame() {
        // The client mirror of the daemon's over-cap guard (`host.rs`): a hostile daemon
        // sends a line far larger than `MAX_LINE` with no newline, then a well-formed frame.
        // The first read is bounded at `MAX_LINE` (never the full input, so no unbounded
        // grow → no OOM), and the following frame still decodes cleanly.
        let mut wire = vec![b'x'; proto::MAX_LINE * 2];
        wire.push(b'\n');
        let good = proto::to_line(&Frame::Meta(Meta::Quitting));
        wire.extend_from_slice(good.as_bytes());
        wire.push(b'\n');
        let mut reader = io::BufReader::new(io::Cursor::new(wire));

        // (a) The over-cap line is truncated to at most `MAX_LINE` bytes — bounded, not buffered whole.
        let mut line = String::new();
        let n = read_capped_line(&mut reader, &mut line).unwrap();
        assert_eq!(n, proto::MAX_LINE, "the first read is capped at MAX_LINE");
        assert_eq!(
            line.len(),
            proto::MAX_LINE,
            "the buffer never grows past the cap"
        );
        assert!(
            proto::from_line::<Frame>(line.trim_end()).is_err(),
            "the truncated garbage fails to decode and is skipped, per the skew rule"
        );

        // (b) The next well-formed frame — the tail of the truncated garbage plus the real
        // line — still yields a decodable `Frame` once the cap boundary is crossed.
        let mut found = None;
        for _ in 0..3 {
            let mut next = String::new();
            if read_capped_line(&mut reader, &mut next).unwrap() == 0 {
                break;
            }
            if let Ok(frame) = proto::from_line::<Frame>(next.trim_end()) {
                found = Some(frame);
                break;
            }
        }
        assert!(
            matches!(found, Some(Frame::Meta(Meta::Quitting))),
            "a well-formed frame after an over-cap line still decodes"
        );
    }

    #[test]
    fn a_reload_meta_frame_flashes_in_the_footer() {
        // A bare `Meta::Reloaded` frame (no verdicts) lands in the flash with the daemon's
        // prose verbatim — the client is message-agnostic, so this covers every reload
        // outcome (no-op, change count, malformed fault) uniformly. The outcome picks only
        // the line's class: a `Failed` reload kept the previous config, so it is a refusal
        // behind the `✕`; an applied one, and an older daemon's `Unknown`, are plain reports.
        let mut model = model_with(vec![card("web", Badge::Idle)]);
        let mut sinks: HashMap<String, Arc<dyn LogSink>> = HashMap::new();
        let now = Instant::now();
        let failure = "Reload failed · unknown property in service block: bogus_key (line 4) \
                       · previous config still active";
        for (outcome, message, line) in [
            (
                ReloadOutcome::Applied,
                "Config reloaded · no changes",
                "Config reloaded · no changes".to_string(),
            ),
            (ReloadOutcome::Failed, failure, format!("✕ {failure}")),
            (
                ReloadOutcome::Unknown,
                "Config reloaded · 1 added",
                "Config reloaded · 1 added".to_string(),
            ),
        ] {
            apply_frame(
                Frame::Meta(Meta::reloaded(outcome, message.into())),
                &mut model,
                &no_sink,
                &mut sinks,
            );
            assert_eq!(model.flash_message(now), Some(line), "{outcome:?}");
        }
    }

    #[test]
    fn a_reload_result_renders_added_changed_orphaned_and_adopted_verdicts() {
        // An applied `Meta::Reloaded` folds its per-service verdicts (ADR-0028 across the
        // ADR-0060 split): an added service becomes a card carrying its full trigger label +
        // sandbox flag (not a husk), a changed service has its existing card's metadata
        // overwritten in place (a regroup moves the row), an orphaned name lights `!`, a
        // re-adopted name clears it, and a changed-but-running service lights the 🕸️ stale
        // marker without its badge being disturbed (a cold reload never bounces it) until
        // the operator's re-arm adopts the staged recipe.
        let mut web = card("web", Badge::Idle);
        web.group = "old".into();
        // A stale boot-seed lane, so the `Changed` fold has something to overwrite: a lane
        // edit must repaint an already-attached client's `Queue` row, not freeze it. Its
        // **level** is stale for the same reason — a priority-only edit moves nothing else,
        // so the row's parenthetical is the whole visible change.
        web.queue = "old.lane".into();
        web.queue_priority = "low".into();
        let mut model = model_with(vec![
            web,
            card("web2", Badge::Idle),
            card("gone", Badge::Idle),
            card("ghost", Badge::Idle),
        ]);
        let mut sinks: HashMap<String, Arc<dyn LogSink>> = HashMap::new();
        let now = Instant::now();
        apply_frame(
            Frame::Meta(Meta::Reloaded {
                message: "Config reloaded · 2 changed".into(),
                outcome: ReloadOutcome::Applied,
                added: vec![ServiceState {
                    name: "fresh".into(),
                    state: "starting".into(),
                    trigger_label: "interval 1h".into(),
                    trigger_detail: "interval · every 1h".into(),
                    confined: true,
                    group: "fresh.conf".into(),
                    icon: "📁".into(),
                    queue: "fresh.lane".into(),
                    queue_priority: "normal".into(),
                    ..seed_service()
                }],
                changed: vec![ServiceState {
                    name: "web".into(),
                    trigger_label: "interval 45m".into(),
                    trigger_detail: "interval · every 45m".into(),
                    confined: true,
                    group: "new".into(),
                    icon: "🎯".into(),
                    queue: "ops.heavy".into(),
                    queue_priority: "high".into(),
                    ..seed_service()
                }],
                orphaned: vec!["gone".into()],
                adopted: Vec::new(),
                dropped: vec!["ghost".into()],
                stale: vec!["web2".into()],
                order: Vec::new(),
                warnings: Vec::new(),
            }),
            &mut model,
            &no_sink,
            &mut sinks,
        );
        assert_eq!(
            model.flash_message(now).as_deref(),
            Some("Config reloaded · 2 changed")
        );
        let card_of = |model: &DashboardModel, name: &str| {
            model
                .cards
                .iter()
                .find(|c| c.name == name)
                .unwrap_or_else(|| panic!("`{name}` has a card"))
                .clone()
        };
        // The added service is a full card, not a blank husk: its group (never hoisted to
        // the top level, ADR-0066 amendment), icon and lane crossed the `Added` seam — a lane
        // *distinct* from the changed service's below, so a copy-paste between the two
        // `Meta::Reloaded` loops fails here rather than passing.
        let fresh = card_of(&model, "fresh");
        assert_eq!(
            (
                fresh.trigger_label.as_str(),
                fresh.trigger_detail.as_str(),
                fresh.confined,
                fresh.group.as_str(),
                fresh.icon.as_str(),
                fresh.queue.as_str(),
                fresh.queue_priority.as_str(),
            ),
            (
                "interval 1h",
                "interval · every 1h",
                true,
                "fresh.conf",
                "📁",
                "fresh.lane",
                "normal",
            ),
        );
        // The changed service's card metadata was overwritten in place: the regroup moved
        // it to `new`, and the new lane and level overwrote the stale boot-seed ones — an
        // already-attached client re-renders the `Queue` row without a reconnect.
        let web = card_of(&model, "web");
        assert_eq!(
            (
                web.trigger_label.as_str(),
                web.trigger_detail.as_str(),
                web.confined,
                web.group.as_str(),
                web.icon.as_str(),
                web.queue.as_str(),
                web.queue_priority.as_str(),
            ),
            (
                "interval 45m",
                "interval · every 45m",
                true,
                "new",
                "🎯",
                "ops.heavy",
                "high",
            ),
        );
        assert!(card_of(&model, "gone").orphan, "the orphan is flagged");
        assert!(
            !model.cards.iter().any(|c| c.name == "ghost"),
            "the dropped service's card is gone from the dashboard"
        );
        let web2 = card_of(&model, "web2");
        assert!(web2.stale, "the stale verdict lit the 🕸️ marker");
        assert_eq!(web2.badge, Badge::Idle, "the running badge is untouched");

        // A later reload re-adopts the orphan, and the re-arm clears the stale sigil.
        apply_frame(
            Frame::Meta(Meta::Reloaded {
                message: "Config reloaded · 1 changed".into(),
                outcome: ReloadOutcome::Applied,
                added: Vec::new(),
                changed: Vec::new(),
                orphaned: Vec::new(),
                adopted: vec!["gone".into()],
                dropped: Vec::new(),
                stale: Vec::new(),
                order: Vec::new(),
                warnings: Vec::new(),
            }),
            &mut model,
            &no_sink,
            &mut sinks,
        );
        apply_frame(
            Frame::Event(Event::ServiceArmed {
                service: "web2".into(),
            }),
            &mut model,
            &no_sink,
            &mut sinks,
        );
        assert!(
            !card_of(&model, "gone").orphan,
            "the re-adoption clears `!`"
        );
        assert!(!card_of(&model, "web2").stale, "the re-arm clears the 🕸️");
    }

    /// A compile-time exhaustiveness guard: every [`ServiceEvent`] variant must be
    /// constructable from **outside** `crates/tui` — otherwise the reconcile family rots
    /// again (it decayed precisely because nothing failed when a variant became unreachable).
    /// Adding a future variant forces a new arm here, in the app crate that must wire it. The
    /// lifecycle group crosses via [`event_to_service_event`]; the reconcile group
    /// (`Added`/`Changed`/`Orphaned`/`Adopted`/`Staled`/`Dropped`) is constructed by
    /// [`apply_frame`]'s `Reloaded` arm; the optimistic group (`Starting`/`Stopping`, and the
    /// `ControlNoOp`/`ControlRefused` that take one back) is minted by the control dispatch
    /// and [`apply_frame`]'s `ControlNoOp`/`ControlRefused` arms.
    // Allowed because the guard is a *compile-time* check: it is never called, by design, so
    // rustc sees it as dead. Deleting it would let a new `ServiceEvent` variant land unwired.
    #[allow(dead_code)]
    fn every_service_event_is_constructable(e: ServiceEvent) {
        match e {
            ServiceEvent::Armed { .. }
            | ServiceEvent::Paused { .. }
            | ServiceEvent::Queued { .. }
            | ServiceEvent::Checking { .. }
            | ServiceEvent::CheckDone { .. }
            | ServiceEvent::RunStarted { .. }
            | ServiceEvent::StepEntered { .. }
            | ServiceEvent::RunOk { .. }
            | ServiceEvent::RunFailed { .. }
            | ServiceEvent::AgentFinished { .. }
            | ServiceEvent::Errored { .. }
            | ServiceEvent::Crashed { .. }
            | ServiceEvent::Draining { .. }
            | ServiceEvent::QuitRequested { .. }
            | ServiceEvent::Starting { .. }
            | ServiceEvent::Stopping { .. }
            | ServiceEvent::ControlNoOp { .. }
            | ServiceEvent::ControlRefused { .. }
            | ServiceEvent::Added { .. }
            | ServiceEvent::Changed { .. }
            | ServiceEvent::Orphaned { .. }
            | ServiceEvent::Adopted { .. }
            | ServiceEvent::Staled { .. }
            | ServiceEvent::Dropped { .. }
            // The lane group of one: constructed by [`apply_frame`]'s
            // `Meta::QueueCapacity` arm, which is the only thing that can move a lane's
            // capacity on this client.
            | ServiceEvent::QueueCapacity { .. } => {}
        }
    }

    /// A wire civil stamp for the trace tests.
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

    /// One 100 ms window of a *busy* service's wire traffic: the frames a long-running run
    /// actually streams — a deep trace node with a wide-glyph label, a unicode breadcrumb, a
    /// long captured log line, and the countdown re-anchor a poller re-reports each beat.
    /// This is the burst that must not force ~10 repaints a second.
    fn busy_service_burst() -> Vec<Frame> {
        vec![
            Frame::Trace(Trace {
                service: "デプロイ".into(),
                event: TraceEvent::Opened {
                    node: TraceNode {
                        id: 7,
                        parent: Some(1),
                        kind: NodeKind::Cmd,
                        label: "cargo test --workspace --all-targets".into(),
                        detail: "第 3 段階 — 単体テスト".into(),
                    },
                    at: trace_stamp(),
                },
            }),
            Frame::Event(Event::StepEntered {
                service: "デプロイ".into(),
                breadcrumb: "build › test › 単体テスト › cargo test --workspace".into(),
            }),
            Frame::Log(proto::Log {
                service: "デプロイ".into(),
                stream: LogStream::Stdout,
                line: format!("[デプロイ] {}", "warning: unused variable `x` ".repeat(8)),
                node: Some(7),
            }),
            Frame::Event(Event::ServiceNextRun {
                service: "デプロイ".into(),
                next_ms: Some(59_000),
            }),
            Frame::Trace(Trace {
                service: "デプロイ".into(),
                event: TraceEvent::Closed {
                    id: 7,
                    status: NodeStatus::Ok,
                    elapsed_ms: 4_200,
                    out: Some(OutSize::Lines { n: 412 }),
                    cost: None,
                    turns: None,
                    tokens: None,
                },
            }),
        ]
    }

    /// A remote attach's run-tree backfill: the daemon serves a client its persisted run tree
    /// as a burst of `Frame::Backfill` ahead of the live stream. A *deep* one — a workflow root
    /// with a wide-glyph label, a step under it, several command children with unicode/long
    /// labels, and the closes that settle them — so "one paint per node" would be a dozen draws,
    /// exactly the thrash the coalescing exists to prevent. Unlike `busy_service_burst`, every
    /// frame here is a `Backfill`: the wire's backfill channel carries only replayed trace.
    fn backfill_burst() -> Vec<Frame> {
        let open = |id: u64, parent: Option<u64>, kind, label: &str, detail: &str| {
            Frame::Backfill(Trace {
                service: "デプロイ".into(),
                event: TraceEvent::Opened {
                    node: TraceNode {
                        id,
                        parent,
                        kind,
                        label: label.into(),
                        detail: detail.into(),
                    },
                    at: trace_stamp(),
                },
            })
        };
        let close = |id: u64, n: u64| {
            Frame::Backfill(Trace {
                service: "デプロイ".into(),
                event: TraceEvent::Closed {
                    id,
                    status: NodeStatus::Ok,
                    elapsed_ms: 4_200,
                    out: Some(OutSize::Lines { n }),
                    cost: None,
                    turns: None,
                    tokens: None,
                },
            })
        };
        vec![
            open(1, None, NodeKind::Workflow, "🚀 部署 selfdev", "履歴"),
            open(2, Some(1), NodeKind::Agent, "build › test › 単体テスト", ""),
            open(
                3,
                Some(2),
                NodeKind::Cmd,
                "cargo test --workspace --all-targets",
                "第 3 段階 — 単体テスト",
            ),
            close(3, 412),
            open(
                4,
                Some(2),
                NodeKind::Cmd,
                &"warning: unused variable `x` ".repeat(8),
                "第 4 段階",
            ),
            close(4, 7),
            close(2, 419),
            close(1, 419),
        ]
    }

    /// Fold `frames` into a seeded model, returning each frame's [`Repaint`] verdict.
    fn verdicts(model: &mut DashboardModel, frames: Vec<Frame>) -> Vec<Repaint> {
        let sink: Arc<dyn LogSink> = RecordingSink::shared();
        let sink_for = |_: &str| -> Arc<dyn LogSink> { RecordingSink::shared() };
        let mut sinks: HashMap<String, Arc<dyn LogSink>> = HashMap::new();
        sinks.insert("デプロイ".into(), Arc::clone(&sink));
        frames
            .into_iter()
            .map(|f| apply_frame(f, model, &sink_for, &mut sinks))
            .collect()
    }

    #[test]
    fn apply_frame_classifies_telemetry_apart_from_state_changes() {
        // The split the coalescing rests on: a busy run's telemetry is `Coalesced`, a
        // lifecycle edge is `Now`, an ignored/carried-downstream frame is `None`. Driven over
        // a real burst (see `busy_service_burst`) so the verdict is not bought at the cost of
        // the fold — each assertion below also checks the model actually moved.
        let mut model = model_with(vec![
            card("デプロイ", Badge::Busy),
            card("older.chore", Badge::Stopped),
            card("older.chore_backup", Badge::Idle),
        ]);
        let logged: Arc<RecordingSink> = RecordingSink::shared();
        let recorder = Arc::clone(&logged);
        let sink_for =
            move |_: &str| -> Arc<dyn LogSink> { Arc::clone(&recorder) as Arc<dyn LogSink> };
        let mut sinks: HashMap<String, Arc<dyn LogSink>> = HashMap::new();
        let mut fold = |frame: Frame, model: &mut DashboardModel| {
            apply_frame(frame, model, &sink_for, &mut sinks)
        };
        let svc = |m: &DashboardModel| {
            m.cards
                .iter()
                .find(|c| c.name == "デプロイ")
                .unwrap()
                .clone()
        };

        // The host-load strip describes the **daemon's** host: the client samples nothing,
        // so values no machine running this test could produce (a 7.6 TB working set on an
        // 8 TiB box moving 3 GiB/s) land on the model exactly as sent. It rides the
        // heartbeat rather than buying a paint of its own, and is stamped on the client's
        // own monotonic clock at fold time — no wall clock crosses the wire.
        assert_eq!(model.host_load(), None, "nothing before the first frame");
        assert_eq!(
            fold(
                Frame::Meta(Meta::HostLoad {
                    cpu_pct: 97,
                    mem_used: 7_600_000_000_000,
                    mem_total: 8 * 1024 * 1024 * 1024 * 1024,
                    rx_bps: 3 * 1024 * 1024 * 1024,
                    tx_bps: 0,
                }),
                &mut model,
            ),
            Repaint::Coalesced
        );
        let (load, at) = model.host_load().expect("the frame folded");
        assert_eq!(
            load,
            afkd_tui::HostLoad {
                cpu_pct: 97,
                mem_used: 7_600_000_000_000,
                mem_total: 8 * 1024 * 1024 * 1024 * 1024,
                rx_bps: 3 * 1024 * 1024 * 1024,
                tx_bps: 0,
            },
            "every field is the daemon's, carried through untouched"
        );
        assert!(
            at.elapsed() < Duration::from_secs(5),
            "stamped when it lands"
        );
        // A future daemon's `Meta::Unknown` (the §3 skew catch-all) folds to nothing.
        assert_eq!(fold(Frame::Meta(Meta::Unknown), &mut model), Repaint::None);
        assert_eq!(
            model.flash_message(Instant::now()),
            None,
            "and flashes nothing"
        );

        // Telemetry: the trace node, the breadcrumb, the countdown re-anchor, the usage stamp.
        let burst = busy_service_burst();
        let (trace_open, step, log, next_run, trace_close) = (
            burst[0].clone(),
            burst[1].clone(),
            burst[2].clone(),
            burst[3].clone(),
            burst[4].clone(),
        );
        assert_eq!(fold(trace_open, &mut model), Repaint::Coalesced);
        assert_eq!(fold(step, &mut model), Repaint::Coalesced);
        assert_eq!(fold(next_run, &mut model), Repaint::Coalesced);
        assert_eq!(fold(trace_close, &mut model), Repaint::Coalesced);
        assert_eq!(
            fold(
                Frame::Event(Event::AgentFinished {
                    service: "デプロイ".into(),
                    turns: Some(12),
                    tokens: Some(48_000),
                    cost: Some(0.42),
                }),
                &mut model,
            ),
            Repaint::Coalesced
        );
        assert_eq!(svc(&model).trace.len(), 1, "the trace still folded");
        // A newer daemon's unknown trace op degrades to a no-op, never a fault.
        fold(
            Frame::Trace(Trace {
                service: "デプロイ".into(),
                event: TraceEvent::Unknown,
            }),
            &mut model,
        );
        assert_eq!(svc(&model).trace.len(), 1, "an unknown op folds to nothing");
        assert_eq!(
            svc(&model).breadcrumb,
            "build › test › 単体テスト › cargo test --workspace",
            "the breadcrumb still folded"
        );
        // A trace for a service the client was not seeded with is dropped silently.
        fold(
            Frame::Trace(Trace {
                service: "ghost".into(),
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
            }),
            &mut model,
        );
        assert_eq!(
            model.cards.len(),
            3,
            "an unknown-service trace mints no card"
        );

        // Carried downstream / ignored: the log line (re-drained as a ring line), a snapshot,
        // a command echo, an unknown event.
        assert_eq!(fold(log, &mut model), Repaint::None);
        assert!(
            logged.texts()[0].contains("unused variable"),
            "the log line still reached its sink"
        );
        assert_eq!(
            fold(Frame::Event(Event::Unknown), &mut model),
            Repaint::None
        );
        assert_eq!(
            fold(Frame::Command(Command::Reload), &mut model),
            Repaint::None
        );
        assert_eq!(fold(Frame::Unknown, &mut model), Repaint::None);

        // The woken poll loop blanks the countdown before it polls, and that clear is the
        // visible half of an operator `[t]` on a poller — so it paints now, where the live
        // re-anchor above waits for the heartbeat.
        assert_eq!(
            fold(
                Frame::Event(Event::ServiceNextRun {
                    service: "デプロイ".into(),
                    next_ms: None,
                }),
                &mut model,
            ),
            Repaint::Now
        );
        // A card leaving the dashboard is a lifecycle edge — exactly the named card, not the
        // neighbour that shares its prefix.
        assert_eq!(
            fold(
                Frame::Meta(Meta::Dropped {
                    service: "older.chore".into(),
                }),
                &mut model,
            ),
            Repaint::Now
        );
        assert_eq!(
            model
                .cards
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            ["デプロイ", "older.chore_backup"]
        );
        // A service appearing on a reload paints now, and lands on the board.
        assert_eq!(
            fold(
                Frame::Meta(Meta::Reloaded {
                    message: "Config reloaded · 1 added".into(),
                    outcome: ReloadOutcome::Applied,
                    added: vec![ServiceState {
                        name: "新しい".into(),
                        state: "starting".into(),
                        ..seed_service()
                    }],
                    changed: Vec::new(),
                    orphaned: Vec::new(),
                    adopted: Vec::new(),
                    dropped: Vec::new(),
                    stale: Vec::new(),
                    order: Vec::new(),
                    warnings: Vec::new(),
                }),
                &mut model,
            ),
            Repaint::Now
        );
        assert!(
            model.cards.iter().any(|c| c.name == "新しい"),
            "the added service landed on the board"
        );

        // Lifecycle edges: a swallowed service error, a crash, a flash, a no-op answer and
        // the drain edge.
        assert_eq!(
            fold(
                Frame::Event(Event::ServiceError {
                    service: "デプロイ".into(),
                    reason: "board unreachable · 東京".into(),
                }),
                &mut model,
            ),
            Repaint::Now
        );
        assert_eq!(
            (svc(&model).errors, svc(&model).last_error),
            (1, Some("board unreachable · 東京".to_string())),
            "the error still folded"
        );
        assert_eq!(
            fold(
                Frame::Event(Event::ServiceCrashed {
                    service: "デプロイ".into(),
                    reason: "supervisor thread panicked".into(),
                    poisoned: true,
                }),
                &mut model,
            ),
            Repaint::Now
        );
        assert_eq!(svc(&model).badge, Badge::Crashed, "the crash still folded");
        assert_eq!(
            fold(
                Frame::Meta(Meta::Error {
                    message: "write failed".into()
                }),
                &mut model,
            ),
            Repaint::Now
        );
        assert_eq!(
            fold(
                Frame::Meta(Meta::ControlNoOp {
                    service: "デプロイ".into()
                }),
                &mut model,
            ),
            Repaint::Now
        );
        assert_eq!(fold(Frame::Meta(Meta::Quitting), &mut model), Repaint::Now);
        assert!(model.is_quitting(), "the drain edge still folded");

        // The remaining lifecycle edges, classified directly: every badge flip and run
        // boundary is `Now`, so none of them can be held back by the coalescing.
        let svc = || "デプロイ".to_string();
        for event in [
            Event::ServiceArmed { service: svc() },
            Event::ServicePaused {
                service: svc(),
                paused: true,
            },
            Event::ServiceStopping { service: svc() },
            Event::RunStarted { service: svc() },
            Event::RunOk {
                service: svc(),
                elapsed_ms: 4_200,
            },
            Event::ServiceError {
                service: svc(),
                reason: "spawn failed".into(),
            },
        ] {
            assert_eq!(event_repaint(&event), Repaint::Now, "{event:?} is an edge");
        }
        // The next-run re-anchor never reaches this function (`apply_frame` matches it
        // first), but it classifies the same way its own arm does — no split verdict, on
        // **both** polarities (they share `next_run_repaint`).
        assert_eq!(
            event_repaint(&Event::ServiceNextRun {
                service: svc(),
                next_ms: Some(59_000),
            }),
            Repaint::Coalesced
        );
        assert_eq!(
            event_repaint(&Event::ServiceNextRun {
                service: svc(),
                next_ms: None,
            }),
            Repaint::Now
        );

        // An on-attach backfill burst paints promptly (unlike the live `Frame::Trace`
        // stream, which coalesces to the heartbeat): every replayed frame asks to paint now,
        // and the whole tree folds — the four opened nodes land.
        let mut attached = model_with(vec![card("デプロイ", Badge::Busy)]);
        let backfill = verdicts(&mut attached, backfill_burst());
        assert!(
            backfill.iter().all(|&v| v == Repaint::Now),
            "every replayed backfill frame paints now: {backfill:?}"
        );
        assert_eq!(svc_trace_len(&attached), 4, "the backfilled tree grew");
    }

    /// The node count of the `デプロイ` card's run tree.
    fn svc_trace_len(model: &DashboardModel) -> usize {
        model
            .cards
            .iter()
            .find(|c| c.name == "デプロイ")
            .unwrap()
            .trace
            .len()
    }

    #[test]
    fn should_draw_paints_on_a_key_an_edge_or_the_heartbeat() {
        // The gate the drive loop checks every spin, as a truth table over
        // `(key, repaint, run_view, log_visible, heartbeat)`. The overview leaves telemetry
        // to the 1 Hz heartbeat and paints a state change at once; the run view's live tail
        // paints on each streamed line under either focus, and its tree pane on the very
        // `Trace` frames the overview coalesces; a key that mutated visible state paints on
        // the next spin. `log_visible = false` is load-bearing in the overview rows: a
        // visible log pane paints every iteration on its own strength.
        for (key, repaint, run_view, log_visible, heartbeat, draws, what) in [
            (
                false,
                Repaint::Coalesced,
                false,
                false,
                false,
                false,
                "telemetry",
            ),
            (
                false,
                Repaint::Coalesced,
                false,
                false,
                true,
                true,
                "the heartbeat",
            ),
            (
                false,
                Repaint::Now,
                false,
                false,
                false,
                true,
                "a state change",
            ),
            (
                false,
                Repaint::None,
                true,
                true,
                false,
                true,
                "a streamed log line",
            ),
            (
                false,
                Repaint::Coalesced,
                true,
                false,
                false,
                true,
                "a streamed trace",
            ),
            (true, Repaint::None, false, false, false, true, "a keypress"),
            (
                false,
                Repaint::None,
                false,
                false,
                false,
                false,
                "an idle spin",
            ),
            (
                false,
                Repaint::None,
                true,
                false,
                false,
                false,
                "the run view alone",
            ),
        ] {
            assert_eq!(
                should_draw(key, repaint, run_view, log_visible, heartbeat),
                draws,
                "{what}"
            );
        }

        // The drain folds a burst with `.max()`. Ten 100 ms windows that each caught a full
        // busy burst draw **zero** times in the overview — ~1 Hz, not ~10 Hz.
        let mut model = model_with(vec![card("デプロイ", Badge::Busy)]);
        let mut draws = 0;
        for _ in 0..10 {
            let repaint = verdicts(&mut model, busy_service_burst())
                .into_iter()
                .fold(Repaint::None, Repaint::max);
            assert_eq!(repaint, Repaint::Coalesced, "the burst folded as telemetry");
            if should_draw(false, repaint, false, false, false) {
                draws += 1;
            }
        }
        assert_eq!(draws, 0, "a streamed burst does not repaint the overview");
        // One lifecycle edge buried in a burst of telemetry is not swallowed by the frames
        // after it, and telemetry still outranks an ignored frame.
        let mut burst = busy_service_burst();
        burst.insert(
            2,
            Frame::Event(Event::RunFailed {
                service: "デプロイ".into(),
                reason: "step `test` exited 1".into(),
                elapsed_ms: 4_200,
            }),
        );
        assert_eq!(
            verdicts(&mut model, burst)
                .into_iter()
                .fold(Repaint::None, Repaint::max),
            Repaint::Now,
            "the failure survives the later telemetry"
        );
        assert_eq!(
            [Repaint::None, Repaint::Coalesced, Repaint::None]
                .into_iter()
                .fold(Repaint::None, Repaint::max),
            Repaint::Coalesced
        );
    }

    /// One `ServiceState` in the post-reload config, with the fields the ordering assertion
    /// reads and inert defaults elsewhere — the fixture builder both models below share, so
    /// neither side hand-writes an expected row list.
    fn state(name: &str, group: &str) -> ServiceState {
        ServiceState {
            name: name.into(),
            state: "stopped".into(),
            trigger_label: "interval 1h".into(),
            trigger_detail: "interval · every 1h".into(),
            confined: true,
            group: group.into(),
            ..seed_service()
        }
    }

    /// The post-reload config, in **config order**: two namespaced groups with the second
    /// written *between* the first and a bare top-level service (a shape a reorder pass can
    /// get wrong), including a wide/emoji member name and a long one.
    fn reloaded_config() -> Vec<ServiceState> {
        vec![
            state("afkd.selfdev", "afkd"),
            state("afkd.prune_runs", "afkd"),
            state("lunchbox.develop", "lunchbox"),
            state("lunchbox.reports_📈_début", "lunchbox"),
            state(
                "lunchbox.print_weekly_résumé_for_every_subscribers",
                "lunchbox",
            ),
            state("printouts", ""),
        ]
    }

    /// The model's flattened row sequence as labels — `[group]` for a header, the service
    /// name for a service row, `<peek>` for an activity-peek row, `<spacer>` for the queues
    /// section's blank separator — exactly as the fold left it.
    fn row_labels(model: &DashboardModel) -> Vec<String> {
        model
            .visible_rows()
            .iter()
            .map(|row| match row {
                afkd_tui::model::VisibleRow::Group { name, .. } => format!("[{name}]"),
                afkd_tui::model::VisibleRow::Service { card, .. } => card.name.clone(),
                afkd_tui::model::VisibleRow::Peek { .. } => "<peek>".to_string(),
                afkd_tui::model::VisibleRow::Spacer => "<spacer>".to_string(),
                afkd_tui::model::VisibleRow::QueuesHeader => "<queues>".to_string(),
                afkd_tui::model::VisibleRow::Queue { lane, .. } => format!("<lane {lane}>"),
            })
            .collect()
    }

    /// [`row_labels`] over the **grouped** tree with every group expanded, so the comparison
    /// covers members as well as group placement. The board boots flat (ADR-0066 amendment), so
    /// the view toggle comes first — the group folds are inert while flat.
    fn expanded_row_labels(model: &mut DashboardModel) -> Vec<String> {
        model.apply_intent(UiIntent::ViewToggle);
        model.apply_intent(UiIntent::GroupExpandAll);
        row_labels(model)
    }

    #[test]
    fn a_reload_add_lands_in_the_same_order_a_fresh_boot_produces() {
        // Boot-order == reload-order for the *same* config. Model A attaches to a daemon
        // already carrying the whole config (the fresh-boot seed, which is in config order by
        // construction). Model B attaches before the `lunchbox` include exists and folds the
        // reload that adds it — the path that used to append the group past `printouts`. One
        // shared fixture, two surfaces, no hand-written expected row list.
        let all = reloaded_config();
        let order: Vec<String> = all.iter().map(|s| s.name.clone()).collect();
        let target = Target::Uds("/tmp/sock".into());

        let mut booted = seed_from_snapshot(&all, "9.9.9", &target, None, 0, None);

        let (added, before): (Vec<ServiceState>, Vec<ServiceState>) =
            all.iter().cloned().partition(|s| s.group == "lunchbox");
        let mut reloaded = seed_from_snapshot(&before, "9.9.9", &target, None, 0, None);
        let mut sinks: HashMap<String, Arc<dyn LogSink>> = HashMap::new();
        apply_frame(
            Frame::Meta(Meta::Reloaded {
                message: "Config reloaded · 3 added".into(),
                outcome: ReloadOutcome::Applied,
                added,
                changed: Vec::new(),
                orphaned: Vec::new(),
                adopted: Vec::new(),
                dropped: Vec::new(),
                stale: Vec::new(),
                order,
                warnings: Vec::new(),
            }),
            &mut reloaded,
            &no_sink,
            &mut sinks,
        );

        assert_eq!(
            expanded_row_labels(&mut reloaded),
            expanded_row_labels(&mut booted),
            "a reload-added group renders where a fresh boot of the same config puts it",
        );
    }

    #[test]
    fn a_snapshot_view_seeds_the_folded_state() {
        // The daemon hands back the fold state at attach, and the seed
        // — the one path a reconnect reseeds through — applies it, so the board comes back
        // with the group the operator had open and the peek they were watching. Over the
        // realistic config fixture (nested groups, an emoji member, a bare top-level
        // service), and with one name the config has since dropped riding along.
        //
        // The board below therefore proves the restore replaced the seed rather than merging with
        // it — `afkd` comes back **collapsed**, which the seed alone would never do.
        let services = reloaded_config();
        let view = proto::ViewState {
            expanded: vec!["lunchbox".into()],
            peeked: vec![
                "lunchbox.reports_📈_début".into(),
                "a_service_the_config_dropped".into(),
            ],
            grouped: true,
            busy_only: false,
        };
        let seed = classify_snapshot(Ok(Frame::Meta(Meta::Snapshot {
            services: services.clone(),
            quitting_ms: None,
            uptime_ms: 0,
            view: Some(view.clone()),
        })))
        .expect("a snapshot yields its seed");
        assert_eq!(
            seed.view.as_ref(),
            Some(&view),
            "the classifier carries the daemon-held fold state through"
        );

        let model = seed_from_snapshot(
            &seed.services,
            "9.9.9",
            &Target::Uds("/tmp/sock".into()),
            None,
            0,
            seed.view.as_ref(),
        );
        assert_eq!(
            row_labels(&model),
            vec![
                "[afkd]",
                "[lunchbox]",
                "lunchbox.develop",
                "lunchbox.reports_📈_début",
                "<peek>",
                "lunchbox.print_weekly_résumé_for_every_subscribers",
                "printouts",
            ],
            "the restored fold opens `lunchbox` and its member's peek, leaves `afkd` \
             collapsed, and the dropped service's peek adds nothing",
        );
        // Nothing was restored that the seed did not carry: a fresh seed with no held state is
        // the **flat** board a daemon restart legitimately falls back to — every service a
        // top-level qualified row, no header, no peek.
        let mut cold = seed_from_snapshot(
            &seed.services,
            "9.9.9",
            &Target::Uds("/tmp/sock".into()),
            None,
            0,
            None,
        );
        assert_eq!(
            row_labels(&cold),
            services.iter().map(|s| s.name.clone()).collect::<Vec<_>>(),
        );
        // …and the seed did expand both groups, which is what makes the restore above
        // discriminating: one `v` on the cold board opens *both* headers with no `L`.
        cold.apply_intent(UiIntent::ViewToggle);
        assert_eq!(
            row_labels(&cold),
            vec![
                "[afkd]",
                "afkd.selfdev",
                "afkd.prune_runs",
                "[lunchbox]",
                "lunchbox.develop",
                "lunchbox.reports_📈_début",
                "lunchbox.print_weekly_résumé_for_every_subscribers",
                "printouts",
            ],
            "the boot seed opens every group the cards imply",
        );
    }

    #[test]
    fn every_real_fold_change_pushes_the_view_once() {
        // A keystroke that moved the fold, the view (`v`) or the busy
        // lens (`b`) writes exactly one `Frame::View` naming the new state; every other
        // keystroke writes nothing (the dedupe against the last pushed value). `v` and `b`
        // are pure `UiIntent`s, not dispatched *controls*, so this pins that they still reach
        // the change-detected push. A *close* is carried too — the daemon holds the whole
        // state, not a growing set of opens. Over a realistic group whose members are the
        // wide/emoji and long names a flat board has to spell out, one of them `Busy` so the
        // lens is not a no-op over the fixture.
        let mut model = grouped_model(vec![
            card("lunchbox.reports_📈_début", Badge::Idle),
            card(
                "lunchbox.print_weekly_résumé_for_every_subscribers",
                Badge::Busy,
            ),
        ]);
        // As production does (`session`'s `last_view = model.view_state()`): the dedupe starts
        // from the state the model is already in, so the fixture's own parking never shows up as
        // a push.
        let mut last_view = model.view_state();
        let mut recorded: Vec<Frame> = Vec::new();
        {
            let mut writer = |frame: &Frame| -> io::Result<()> {
                recorded.push(frame.clone());
                Ok(())
            };
            for intent in [
                UiIntent::ToggleCollapse,
                UiIntent::SelectDown,
                UiIntent::ToggleCollapse,
                UiIntent::SelectUp,
                UiIntent::ToggleCollapse,
                UiIntent::ViewToggle,
                UiIntent::ViewToggle,
                UiIntent::FilterBusyToggle,
                UiIntent::FilterBusyToggle,
            ] {
                dispatch_top_control(
                    Ok(Control::Intent(intent)),
                    &mut model,
                    &mut writer,
                    Instant::now(),
                    &mut last_view,
                );
            }
        }
        let view = |expanded: &[&str], peeked: bool, grouped: bool, busy_only: bool| {
            Frame::View(proto::ViewState {
                expanded: expanded.iter().map(|g| g.to_string()).collect(),
                peeked: if peeked {
                    vec!["lunchbox.reports_📈_début".into()]
                } else {
                    Vec::new()
                },
                grouped,
                busy_only,
            })
        };
        assert_eq!(
            recorded,
            vec![
                view(&["grp"], false, true, false),
                view(&["grp"], true, true, false),
                view(&[], true, true, false),
                view(&[], true, false, false),
                view(&[], true, true, false),
                view(&[], true, true, true),
                view(&[], true, true, false),
            ],
            "one push per real fold change, none for a selection move",
        );

        // The seam itself, both directions, over a realistic blob: the lens reaches the wire
        // and comes back whole, beside the fold and the view flag.
        let lensed = ViewState {
            expanded: vec!["lunchbox".into(), "研究 · агенты 🧪".into()],
            peeked: vec!["lunchbox.reports_📈_début".into()],
            grouped: true,
            busy_only: true,
        };
        let unlensed = ViewState {
            busy_only: false,
            ..lensed.clone()
        };
        for state in [lensed, unlensed] {
            let wire = view_to_wire(&state);
            assert_eq!(wire.busy_only, state.busy_only, "{wire:?}");
            assert_eq!(view_from_wire(&wire), state);
        }
    }

    #[test]
    fn dispatch_steps_per_control() {
        // What one keystroke does to the loop, the wire and the model.
        let now = Instant::now();

        // Quitting detaches.
        let mut model = model_with(vec![card("a", Badge::Idle)]);
        let (d, recorded) = dispatch_at(Control::Quit, &mut model, now);
        assert_eq!((d.step, recorded), (Step::Stop, vec![]), "quit");

        // A selection intent moves the cursor and writes nothing.
        let mut model = model_with(vec![card("a", Badge::Idle), card("b", Badge::Idle)]);
        let (d, recorded) = dispatch_at(Control::Intent(UiIntent::SelectDown), &mut model, now);
        assert_eq!((d.step, recorded), (Step::Continue, vec![]), "an intent");
        assert_eq!(model.selected_card().unwrap().name, "b");

        // Reload writes its one global command.
        let (_, recorded) = dispatch_at(Control::Reload, &mut model, now);
        assert_eq!(recorded, vec![Command::Reload]);

        // A stop writes one command and folds its optimistic edge.
        let mut model = model_with(vec![card("a", Badge::Idle)]);
        let (d, recorded) = dispatch_at(Control::StopSelected, &mut model, now);
        assert_eq!(d.step, Step::Continue);
        assert!(d.redraw, "a real transition redraws");
        assert_eq!(
            recorded,
            vec![Command::Stop {
                service: "a".into()
            }]
        );
        assert_eq!(model.selected_card().unwrap().badge, Badge::Stopping);

        // A terminal resize asks for a repaint and *only* a repaint: `redraw` takes the
        // reflow off the 1 Hz heartbeat, while the wire stays silent and the model is left
        // exactly as it was. The fixture carries a *real* fold (the group expanded, a member
        // peeked), so a stray `Frame::View` push would differ from `last_view` instead of
        // hiding behind an empty default — and the whole-frame recorder sees it, where
        // `record_commands` drops `Frame::View`.
        let mut model = grouped_model(vec![
            card("lunchbox.reports_📈_début", Badge::Idle),
            card(
                "lunchbox.print_weekly_résumé_for_every_subscribers",
                Badge::Busy,
            ),
        ]);
        model.apply_intent(UiIntent::ToggleCollapse);
        model.apply_intent(UiIntent::SelectDown);
        model.apply_intent(UiIntent::ToggleCollapse);
        let mut last_view = model.view_state();
        let before = (
            model.view_state(),
            row_labels(&model),
            model.selected_card().map(|c| c.name.clone()),
        );
        let mut frames: Vec<Frame> = Vec::new();
        let d = dispatch_top_control(
            Ok(Control::Redraw),
            &mut model,
            &mut |frame: &Frame| -> io::Result<()> {
                frames.push(frame.clone());
                Ok(())
            },
            now,
            &mut last_view,
        );
        assert_eq!(d.step, Step::Continue, "a resize is not a detach");
        assert!(d.redraw, "a resize repaints");
        assert_eq!(frames, vec![], "no command frame and no view push");
        assert_eq!(last_view, before.0, "the pushed-view dedupe is untouched");
        assert_eq!(
            (
                model.view_state(),
                row_labels(&model),
                model.selected_card().map(|c| c.name.clone()),
            ),
            before,
            "the fold, the board and the selection did not move"
        );

        // A broken socket write is a *lost connection*, not a quit: the session reconnects.
        let mut model = model_with(vec![card("a", Badge::Idle)]);
        let d = dispatch_top_control(
            Ok(Control::StopSelected),
            &mut model,
            &mut |_: &Frame| -> io::Result<()> { Err(io::Error::other("broken pipe")) },
            now,
            &mut ViewState::default(),
        );
        assert_eq!(d.step, Step::Lost);

        // …on *any* write of a fan-out (here the second), which then aborts; and the ack is
        // posted only after every write landed, so no "Running 2 services" is left on screen
        // for a session that just ended.
        let mut model = grouped_model(vec![
            card("lunchbox.デプロイ", Badge::Idle),
            card("lunchbox.reindex", Badge::Idle),
        ]);
        dispatch_at(Control::RunSelected, &mut model, now);
        assert!(model.is_confirming(), "the run modal is up before y");
        let mut writes = 0;
        let d = dispatch_top_control(
            Ok(Control::ConfirmAccepted),
            &mut model,
            &mut |_: &Frame| -> io::Result<()> {
                writes += 1;
                if writes == 2 {
                    Err(io::Error::other("broken pipe"))
                } else {
                    Ok(())
                }
            },
            now,
            &mut ViewState::default(),
        );
        assert_eq!(d.step, Step::Lost);
        assert_eq!(
            model.flash_message(now),
            None,
            "a broken pipe is not an acknowledgement"
        );
    }

    #[test]
    fn seed_from_snapshot_carries_every_card_field() {
        // `seed_from_snapshot` is both the cold attach and the reconnect reseed, so every
        // field a card renders crosses here: the metadata, the lane and its level (a cold
        // attach names the lane on the info view), the sigils the live-only broadcast could
        // never give a late client (orphan `!`, stale 🕸️, the poison), and the daemon's
        // cumulative usage and run history — each card from its own entry, the header from
        // their sum.
        let services = vec![
            ServiceState {
                name: "web".into(),
                state: "stopped".into(),
                confined: true,
                icon: "🚀".into(),
                queue: "ops.heavy".into(),
                queue_priority: "high".into(),
                tokens: 20_000,
                cost: 0.05,
                turns: 3,
                runs_total: 659,
                run_failures_total: 36,
                run_time_total_ms: 4_920_000,
                ok_run_time_total_ms: 4_380_000,
                orphan: true,
                ..seed_service()
            },
            ServiceState {
                name: "worker".into(),
                state: "busy".into(),
                trigger_label: "fswatch".into(),
                trigger_detail: "fswatch · paths src".into(),
                busy_ms: 5_000,
                group: "workers.conf".into(),
                tokens: 1_000,
                cost: 0.01,
                turns: 2,
                stale: true,
                ..seed_service()
            },
            ServiceState {
                name: "ghost".into(),
                state: "crashed".into(),
                poisoned: true,
                ..seed_service()
            },
            ServiceState {
                name: "plain".into(),
                state: "crashed".into(),
                ..seed_service()
            },
        ];
        let model = seed_from_snapshot(
            &services,
            "9.9.9",
            &Target::Uds("/tmp/sock".into()),
            None,
            0,
            None,
        );
        assert!(
            !model.is_quitting(),
            "a non-draining daemon seeds `Running`"
        );
        assert_eq!(
            model.target, None,
            "the local socket is hidden from the header"
        );
        // The daemon's wire version, not the client's build, is on the model — so the header
        // names the daemon, including on the re-attach path.
        assert_eq!(model.version, "9.9.9");
        assert_ne!(model.version, env!("CARGO_PKG_VERSION"));
        // A reseeded model is born connected, clearing the disconnected overlay (ADR-0060).
        assert!(!model.is_disconnected());
        assert_eq!(model.total_tokens(), 21_000, "the header sums the daemon's");
        assert!((model.total_cost() - 0.06).abs() < 1e-9);
        assert!(
            model.cards.iter().all(|c| c.trace.is_empty()),
            "the run tree does not survive a reconnect: it fills forward (ADR-0068)"
        );

        let [web, worker, ghost, plain] = &model.cards[..] else {
            panic!("one card per service: {:?}", model.cards.len());
        };
        assert_eq!(
            (
                web.name.as_str(),
                web.trigger_label.as_str(),
                web.trigger_detail.as_str(),
                web.confined,
                web.group.as_str(),
                web.icon.as_str(),
                web.queue.as_str(),
                web.queue_priority.as_str(),
                web.badge,
                web.in_flight_since,
                web.orphan,
                web.stale,
            ),
            (
                "web",
                "interval 30s",
                "interval · every 30s",
                true,
                "web.conf",
                "🚀",
                "ops.heavy",
                "high",
                Badge::Stopped,
                None,
                true,
                false,
            ),
        );
        assert_eq!(
            (web.tokens_total, web.turns_total, web.runs, web.fail),
            (20_000, 3, 659, 36)
        );
        assert!((web.cost_total - 0.05).abs() < 1e-9);
        assert_eq!(
            (web.busy_total, web.ok_busy_total),
            (Duration::from_secs(4_920), Duration::from_secs(4_380))
        );

        // A lane-less service seeds an empty lane and no level — the info view's no-row key.
        assert_eq!(
            (
                worker.trigger_detail.as_str(),
                worker.group.as_str(),
                worker.queue.as_str(),
                worker.queue_priority.as_str(),
                worker.confined,
                worker.badge,
                worker.orphan,
                worker.stale,
            ),
            (
                "fswatch · paths src",
                "workers.conf",
                "",
                "",
                false,
                Badge::Busy,
                false,
                true,
            ),
        );
        assert_eq!(
            (
                worker.tokens_total,
                worker.turns_total,
                worker.runs,
                worker.fail
            ),
            (1_000, 2, 0, 0)
        );
        assert_eq!(worker.busy_total, Duration::ZERO);
        // The busy card's run is back-dated by `busy_ms`, so the graph shows it from attach.
        let elapsed = model
            .started
            .saturating_duration_since(worker.in_flight_since.expect("a busy card is in flight"));
        assert!(elapsed >= Duration::from_millis(5_000), "{elapsed:?}");

        // A reattach brings a force-abandoned service back **poisoned**, so the client still
        // refuses the re-arm the daemon would no-op — named by the flag, not the badge. A
        // plain crash is an init fault, not a run failure: it comes back re-armable, with
        // `fail == 0` (the 🔸 icon reads the badge, not the counter).
        assert_eq!((ghost.badge, ghost.poisoned), (Badge::Crashed, true));
        assert_eq!(
            (plain.badge, plain.poisoned, plain.fail),
            (Badge::Crashed, false, 0)
        );
        for control in [Control::StartSelected, Control::RestartSelected] {
            assert_eq!(
                command_for_card(&control, ghost),
                Err(Refusal::Poisoned {
                    service: "ghost".into()
                }),
                "{control:?}"
            );
            assert!(command_for_card(&control, plain).is_ok(), "{control:?}");
        }

        // A TCP attach names its endpoint in the header (which daemon it watches).
        let tcp = Target::Tcp {
            addr: "198.51.100.4:7777".into(),
            password: Some("pw".into()),
        };
        let model = seed_from_snapshot(&services, "9.9.9", &tcp, None, 0, None);
        assert_eq!(model.target.as_deref(), Some("198.51.100.4:7777"));
    }

    #[test]
    fn seed_from_snapshot_back_dates_every_clock_off_the_wire() {
        // Every age the wire carries is a **duration** re-anchored on the client's own
        // monotonic clock (`now − age`), never a daemon wall clock compared with a client one
        // — so a remote host's offset cannot leak in, and an attach reads the true age rather
        // than counting up from the attach instant. The dwells stay minutes-scale on purpose:
        // production subtracts from `Instant::now()`.
        let services = vec![
            ServiceState {
                name: "noodles_dev".into(),
                state: "stopping".into(),
                state_ms: Some(120_000),
                ..seed_service()
            },
            ServiceState {
                name: "slow-boot".into(),
                state: "starting".into(),
                state_ms: Some(90_000),
                ..seed_service()
            },
            // A busy card's run clock comes from `busy_ms`, not the far larger state age; and
            // its idle-since re-anchors too, so the group rollup reads it — the member the local
            // mtime backfill skips is the freshest one.
            ServiceState {
                name: "builder".into(),
                state: "busy".into(),
                group: "afkd.conf".into(),
                busy_ms: 4_200,
                state_ms: Some(120_000),
                last_activity_ms: Some(3_000),
                ..seed_service()
            },
            ServiceState {
                name: "watcher".into(),
                state: "armed".into(),
                group: "afkd.conf".into(),
                last_activity_ms: Some(120_000),
                ..seed_service()
            },
            // Mid-wait and mid-check: the true dwell, the lane and its level (the fact that
            // explains why a 2m dwell is expected), and **no** run clock — `busy_ms` is 0
            // through both, so `Total run time` cannot pick them up on a reconnect.
            ServiceState {
                name: "reindexer".into(),
                state: "queued".into(),
                queue: "ops.heavy".into(),
                queue_priority: "low".into(),
                state_ms: Some(120_000),
                ..seed_service()
            },
            ServiceState {
                name: "checker".into(),
                state: "checking".into(),
                state_ms: Some(120_000),
                ..seed_service()
            },
            // An older daemon sends no state age, and no elapsed for a busy card: both fall back
            // to the attach instant, today's behaviour.
            ServiceState {
                name: "legacy".into(),
                state: "stopping".into(),
                ..seed_service()
            },
            ServiceState {
                name: "legacy-busy".into(),
                state: "busy".into(),
                ..seed_service()
            },
            // ADR-0070: the remaining `next_ms` becomes a **local** deadline, and the
            // additive `is_poller` bit rides onto the card.
            ServiceState {
                name: "poll".into(),
                next_ms: Some(40_000),
                is_poller: true,
                ..seed_service()
            },
            ServiceState {
                name: "tick".into(),
                ..seed_service()
            },
        ];
        const UPTIME: Duration = Duration::from_secs(12 * 3600);
        const DRAIN: Duration = Duration::from_secs(3 * 3600);
        let before = Instant::now();
        let model = seed_from_snapshot(
            &services,
            "9.9.9",
            &Target::Uds("/tmp/s".into()),
            Some(DRAIN.as_millis() as u64),
            UPTIME.as_millis() as u64,
            None,
        );
        let after = Instant::now();
        let card = |name: &str| model.cards.iter().find(|c| c.name == name).unwrap();
        let back = |instant: Instant, age_ms: u64, slack_ms: u64| {
            instant
                .checked_sub(Duration::from_millis(age_ms + slack_ms))
                .expect("a monotonic clock at least minutes past boot")
        };

        for (name, ms) in [
            ("noodles_dev", 120_000u64),
            ("slow-boot", 90_000),
            ("reindexer", 120_000),
            ("checker", 120_000),
        ] {
            let entered = card(name).state_entered_at.expect("a seeded anchor");
            assert!(
                entered >= back(before, ms, 5_000) && entered <= back(after, ms, 0),
                "{name} anchors ~{ms}ms back, not at the attach instant"
            );
        }
        let legacy = card("legacy").state_entered_at.expect("the seed fills it");
        assert!(legacy >= before && legacy <= after, "the attach instant");
        let legacy = card("legacy-busy")
            .in_flight_since
            .expect("busy is in flight");
        assert!(
            legacy >= before && legacy <= after,
            "in flight from the attach instant"
        );
        assert!(
            card("builder").in_flight_since.expect("busy is in flight") >= back(before, 4_200, 0),
            "the run clock stays anchored at `busy_ms`, not at the state age"
        );
        let reindexer = card("reindexer");
        assert_eq!(
            (
                reindexer.badge,
                reindexer.queue.as_str(),
                reindexer.queue_priority.as_str(),
                reindexer.in_flight_since,
            ),
            (Badge::Queued, "ops.heavy", "low", None)
        );
        assert_eq!(
            (card("checker").badge, card("checker").in_flight_since),
            (Badge::Checking, None)
        );

        let builder_at = card("builder").last_activity_at.expect("busy is seeded");
        let watcher_at = card("watcher").last_activity_at.expect("idle is seeded");
        assert!(builder_at >= back(before, 3_000, 0) && builder_at <= after);
        assert!(builder_at > watcher_at, "the busy member is the fresher");
        assert_eq!(
            model.group_rollup("afkd.conf").latest_activity,
            Some(builder_at),
            "the rollup reads the busy member, not the stale idle one"
        );

        let poll = card("poll");
        assert!(poll.is_poller, "the poller bit crosses the wire");
        let remaining = poll
            .next_run_at
            .expect("an armed poller carries a deadline")
            .saturating_duration_since(model.started);
        assert!(
            remaining >= Duration::from_secs(39) && remaining <= Duration::from_secs(41),
            "{remaining:?}"
        );
        assert_eq!(
            (card("tick").is_poller, card("tick").next_run_at),
            (false, None)
        );

        // A daemon draining at attach seeds `Quitting`, and the header counts the **drain's**
        // age, not this connection's, nor the 12h uptime — two anchors the bug collapsed
        // into one.
        let afkd_tui::RunState::Quitting { since } = model.run_state else {
            panic!("expected Quitting, got {:?}", model.run_state);
        };
        assert!(since >= before - DRAIN && since <= after - DRAIN);
        assert!(model.up_since >= before - UPTIME && model.up_since <= after - UPTIME);
        let keymap = afkd_lang::Keymap::default();
        let view = afkd_tui::list_view(
            &model,
            since + Duration::from_secs(5),
            afkd_tui::Keys::from(&keymap),
        );
        assert_eq!(
            (view.header.elapsed.as_str(), view.header.state_word),
            ("5s", "Quitting")
        );
        assert!(
            !format!("{:?}", view.header).contains("12h"),
            "the daemon uptime must not leak into the drain's elapsed: {:?}",
            view.header
        );

        // An older daemon omits `uptime_ms`: it decodes `0`, so `up` falls back to the attach
        // instant — degraded, not broken.
        let model = seed_from_snapshot(
            &services,
            "9.9.9",
            &Target::Uds("/tmp/s".into()),
            None,
            0,
            None,
        );
        assert!(Instant::now().saturating_duration_since(model.up_since) < Duration::from_secs(1));
    }

    #[test]
    fn a_reseed_restamps_the_daemons_totals_and_live_runs_stack_on_them() {
        // `seed_from_snapshot` IS the reconnect reseed path: a reconnect re-stamps the uptime,
        // the usage and the run history to the daemon's now-larger totals — not back to 0 (the
        // reported reset-on-reconnect bug) and not summed with the first seed (a double
        // count). A post-attach run then stacks *on top of* the seed rather than replacing it,
        // which is what makes the count exactly-once across the attach instant.
        let target = Target::Uds("/tmp/sock".into());
        let first = ServiceState {
            tokens: 100,
            cost: 0.10,
            runs_total: 5,
            run_failures_total: 1,
            run_time_total_ms: 300_000,
            ok_run_time_total_ms: 240_000,
            ..seed_service()
        };
        let model = seed_from_snapshot(&[first], "9.9.9", &target, None, 3_600_000, None);
        assert_eq!((model.total_tokens(), model.cards[0].runs), (100, 5));

        let second = ServiceState {
            tokens: 500,
            cost: 0.50,
            runs_total: 9,
            run_failures_total: 2,
            run_time_total_ms: 600_000,
            ok_run_time_total_ms: 480_000,
            ..seed_service()
        };
        let mut model = seed_from_snapshot(&[second], "9.9.9", &target, None, 3_720_000, None);
        assert!(
            Instant::now().saturating_duration_since(model.up_since) >= Duration::from_secs(3720),
            "the header jumps to the larger uptime"
        );
        assert_eq!(model.total_tokens(), 500);
        assert!((model.total_cost() - 0.50).abs() < 1e-9);
        let history = |model: &DashboardModel| {
            let c = &model.cards[0];
            (c.runs, c.fail, c.busy_total, c.ok_busy_total)
        };
        assert_eq!(
            history(&model),
            (9, 2, Duration::from_secs(600), Duration::from_secs(480))
        );

        let at = Instant::now();
        model.apply(
            ServiceEvent::RunStarted {
                service: "web".into(),
            },
            at,
        );
        model.apply(
            ServiceEvent::RunOk {
                service: "web".into(),
                elapsed: Duration::from_secs(60),
            },
            at,
        );
        assert_eq!(
            history(&model),
            (10, 2, Duration::from_secs(660), Duration::from_secs(540)),
            "the live fold stacks on the seed rather than replacing it",
        );
    }

    #[test]
    fn command_for_card_per_badge() {
        // A single-service selection is the 1-member case of the fan-out: one command when
        // the badge takes the verb, none when it does not. The optimistic edge is minted only
        // where the client can honestly predict it — `t` and the force confirm fold nothing,
        // so the `Meta::ControlNoOp` they earn has no edge of their own to revert.
        let stopping = |service: &str| {
            Some(ServiceEvent::Stopping {
                service: service.into(),
            })
        };
        let starting = Some(ServiceEvent::Starting {
            service: "a".into(),
        });
        let a = || "a".to_string();
        let rows: Vec<(Badge, Control, Vec<Dispatch>)> = vec![
            (
                Badge::Idle,
                Control::StopSelected,
                vec![(Command::Stop { service: a() }, stopping("a"))],
            ),
            (
                Badge::Idle,
                Control::RunSelected,
                vec![(Command::Run { service: a() }, None)],
            ),
            (Badge::Idle, Control::StartSelected, vec![]),
            // A running card restarts through the stop edge…
            (
                Badge::Idle,
                Control::RestartSelected,
                vec![(Command::Restart { service: a() }, stopping("a"))],
            ),
            (
                Badge::Stopped,
                Control::StartSelected,
                vec![(Command::Start { service: a() }, starting.clone())],
            ),
            // …a terminal one re-arms with no local edge.
            (
                Badge::Stopped,
                Control::RestartSelected,
                vec![(Command::Restart { service: a() }, None)],
            ),
            (Badge::Stopped, Control::StopSelected, vec![]),
            (Badge::Stopped, Control::RunSelected, vec![]),
            (
                Badge::Stopping,
                Control::ForceConfirmed,
                vec![(Command::Abandon { service: a() }, None)],
            ),
            (
                Badge::Crashed,
                Control::StartSelected,
                vec![(Command::Start { service: a() }, starting)],
            ),
            (
                Badge::Crashed,
                Control::RestartSelected,
                vec![(Command::Restart { service: a() }, None)],
            ),
        ];
        for (badge, control, want) in rows {
            let model = model_with(vec![card("a", badge)]);
            assert_eq!(
                top_command(&control, &model).sent(),
                want,
                "{control:?} on {badge:?}"
            );
        }
        // Reload is global — it runs regardless of selection, even with no cards.
        assert_eq!(
            top_command(&Control::Reload, &model_with(vec![])).sent(),
            vec![(Command::Reload, None)]
        );
    }

    /// A grouped model: `cards`, each stamped into group `grp`, with the selection moved onto the
    /// group header (`SelectFirst` lands on row 0, the group's header row).
    ///
    /// Parked **grouped and collapsed** deliberately. The board boots flat (ADR-0066 amendment)
    /// and the group is stamped *before* `seed`, so `seed_expanded_groups` already opened `grp` —
    /// hence the explicit `GroupCollapseAll` after the toggle. This suite is about command
    /// fan-out and push dedupe, not about which view boots, and every caller's sequence (a fold
    /// toggle from a collapsed start, a `SelectDown` onto the member it reveals) is written
    /// against that state. `GroupCollapseAll` writes only the group set — never the cursor, never
    /// per-service state — so the parked model is exactly what these tests have always read.
    fn grouped_model(cards: Vec<CardModel>) -> DashboardModel {
        let mut cards = cards;
        for c in &mut cards {
            c.group = "grp".to_string();
        }
        let mut m = model_with(cards);
        m.apply_intent(UiIntent::ViewToggle);
        m.apply_intent(UiIntent::GroupCollapseAll);
        m.apply_intent(UiIntent::SelectFirst);
        m
    }

    /// The six operator cells of `model`'s list footer, as `(keys, label, live)` in painted
    /// order — everything up to the first category seam, keys only (a poisoned card's `✕`
    /// recovery line rides there too, but it is a `Note`, not a cell).
    fn footer_action_cells(model: &DashboardModel) -> Vec<(String, String, bool)> {
        let keymap = afkd_lang::Keymap::default();
        afkd_tui::list_view(model, model.started, afkd_tui::Keys::from(&keymap))
            .footer
            .into_iter()
            .take_while(|h| !matches!(h, afkd_tui::legend::Hint::Break))
            .filter_map(|h| match h {
                afkd_tui::legend::Hint::Key { keys, label, live } => Some((keys, label, live)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_footer_weight_matches_the_dispatch_gate() {
        // The advertised weight and the acted-on key cannot drift: for every state a card can
        // be in, a footer cell is **live** exactly when pressing it would do something — write
        // a command, or open a confirm modal. Nothing here re-spells a gate predicate; it
        // folds the *real* dispatch (`dispatch_top_control` through `dispatch_at`) on a fresh
        // clone per key, which is the property `control_hints`' doc has always claimed for
        // presence and now has to hold for weight.
        //
        // It also pins the `x` cell's label to the same fact: it reads `force-stop` exactly
        // when pressing `x` opens the force-confirm modal — one cell, one gesture, where a
        // mixed group used to advertise two.
        let verbs = [
            Control::StartSelected,
            Control::StopSelected,
            Control::RunSelected,
            Control::RestartSelected,
            Control::QueueWiden,
            Control::QueueNarrow,
        ];
        let states: Vec<(String, DashboardModel)> = [
            Badge::Starting,
            Badge::Idle,
            Badge::Queued,
            Badge::Checking,
            Badge::Busy,
            Badge::Stopping,
            Badge::Stopped,
            Badge::Crashed,
        ]
        .into_iter()
        .map(|badge| (format!("{badge:?}"), selected_row(badge)))
        .chain(std::iter::once(("poisoned".to_string(), {
            let mut m = selected_row(Badge::Crashed);
            m.cards[0].poisoned = true;
            m
        })))
        // …and the same card **on a lane**, in the two states that bracket the lane gate's
        // one axis: it is not badge-gated, so an `Idle` and a wedged `Stopping` card both
        // advertise the two lane keys live and both dispatch them. Without these rows every
        // state above names no lane and the `+`/`-` legs would only ever prove the dim half.
        .chain([Badge::Idle, Badge::Stopping].map(|badge| {
            let mut m = selected_row(badge);
            m.cards[0].queue = "ops.媒体-gpu".to_string();
            m.cards[0].queue_capacity = Some(2);
            (format!("on a lane {badge:?}"), m)
        }))
        // The group arm, over the three shapes the `x` cell has to tell apart: no wedged
        // member, one among running ones, and all of them.
        .chain(
            [
                ("group running", vec![Badge::Idle, Badge::Stopped]),
                ("group mixed", vec![Badge::Stopping, Badge::Idle]),
                ("group all wedged", vec![Badge::Stopping, Badge::Stopping]),
            ]
            .into_iter()
            .map(|(name, badges)| {
                let cards = badges
                    .into_iter()
                    .enumerate()
                    .map(|(i, b)| card(&format!("lunchbox.デプロイ{i}"), b))
                    .collect();
                (name.to_string(), grouped_model(cards))
            }),
        )
        .collect();

        for (name, model) in states {
            let cells = footer_action_cells(&model);
            assert_eq!(cells.len(), 6, "{name}: six operator cells: {cells:?}");
            for ((keys, label, live), control) in cells.iter().zip(verbs.iter()) {
                let mut probe = model.clone();
                let now = Instant::now();
                let (_, recorded) = dispatch_at(control.clone(), &mut probe, now);
                let modal = probe.pending_confirm().cloned();
                let acted = !recorded.is_empty() || modal.is_some();
                assert_eq!(
                    *live,
                    acted,
                    "{name}: `{keys} {label}` reads live={live} but pressing it {}",
                    if acted { "acted" } else { "did nothing" }
                );
                // A dim key is inert, and says so: no wire command, no modal, and the only line
                // it may post is a refusal — never an ack.
                if !live {
                    assert!(
                        recorded.is_empty(),
                        "{name}: `{keys} {label}` wrote a command"
                    );
                    assert!(modal.is_none(), "{name}: `{keys} {label}` opened a modal");
                    let flash = probe.flash_message(now);
                    assert!(
                        flash.as_deref().is_some_and(|f| f.starts_with("✕ ")),
                        "{name}: `{keys} {label}` must post a refusal, got {flash:?}"
                    );
                }
                // The one `x` cell's label is the same fact as the force modal.
                if matches!(control, Control::StopSelected) {
                    assert_eq!(
                        label == "force-stop",
                        matches!(
                            modal,
                            Some(PendingConfirm {
                                verb: ConfirmVerb::Force,
                                ..
                            })
                        ),
                        "{name}: the `x` label and the force gesture agree (label {label:?}, \
                         modal {modal:?})"
                    );
                }
            }
            // The cells themselves never move: same keys, same order, only the `x` label
            // flips with the gesture it names.
            let spelled: Vec<(&str, &str)> = cells
                .iter()
                .map(|(k, l, _)| (k.as_str(), l.as_str()))
                .collect();
            let wedged = spelled[1].1 == "force-stop";
            assert_eq!(
                spelled,
                [
                    ("s", "start"),
                    ("x", if wedged { "force-stop" } else { "stop" }),
                    ("t", "run now"),
                    ("r", "restart"),
                    ("+", "widen"),
                    ("-", "narrow"),
                ],
                "{name}"
            );
        }
    }

    /// A dispatch writer that records the [`Command`]s a keystroke put on the wire, ignoring
    /// every other frame kind (the fold-state push, which these tests are not about — the
    /// tests that *are* record whole frames instead).
    fn record_commands(
        into: &mut Vec<proto::Command>,
    ) -> impl FnMut(&Frame) -> io::Result<()> + '_ {
        move |frame: &Frame| {
            if let Frame::Command(command) = frame {
                into.push(command.clone());
            }
            Ok(())
        }
    }

    /// Dispatch `control` against `model` at a **bound** `now` with a recording writer,
    /// handing back the loop outcome and what reached the wire — the ack tests read
    /// `model.flash_message(now)` at the very instant the keystroke was handled.
    fn dispatch_at(
        control: Control,
        model: &mut DashboardModel,
        now: Instant,
    ) -> (Dispatched, Vec<proto::Command>) {
        let mut recorded: Vec<proto::Command> = Vec::new();
        let dispatched = {
            let mut writer = record_commands(&mut recorded);
            dispatch_top_control(
                Ok(control),
                model,
                &mut writer,
                now,
                &mut ViewState::default(),
            )
        };
        (dispatched, recorded)
    }

    /// [`dispatch_at`] now, keeping only what reached the wire.
    fn dispatch_recording(control: Control, model: &mut DashboardModel) -> Vec<proto::Command> {
        dispatch_at(control, model, Instant::now()).1
    }

    /// A selected single-row model over one card, for the ack tests. The name is a real
    /// namespaced service with a wide-glyph leaf: the flash names it verbatim, so a
    /// placeholder `a` would only re-encode the blind spot.
    fn selected_row(badge: Badge) -> DashboardModel {
        let mut model = model_with(vec![card("lunchbox.デプロイ", badge)]);
        model.apply_intent(UiIntent::SelectFirst);
        model
    }

    /// The verb and service each command names, in order.
    fn named(commands: &[proto::Command]) -> Vec<(&'static str, String)> {
        commands
            .iter()
            .map(|c| match c {
                Command::Start { service } => ("start", service.clone()),
                Command::Stop { service } => ("stop", service.clone()),
                Command::Run { service } => ("run", service.clone()),
                Command::Restart { service } => ("restart", service.clone()),
                Command::Abandon { service } => ("abandon", service.clone()),
                other => ("other", format!("{other:?}")),
            })
            .collect()
    }

    /// `verb` over each of `services`, in [`named`]'s shape.
    fn each(verb: &'static str, services: &[&str]) -> Vec<(&'static str, String)> {
        services.iter().map(|s| (verb, s.to_string())).collect()
    }

    #[test]
    fn a_group_verb_over_two_eligible_members_confirms_then_fans_out() {
        // A group header fans one per-service command out to every *eligible* member, in
        // `visible_cards` (config) order (ADR-0064). Over more than one, the first press
        // writes nothing and raises the verb's own confirm, capturing the post-gate names
        // and the ineligible count — the confirmed set is the dispatched set, read off the
        // same gate `top_command` uses; `y` writes one command per listed member, folds each
        // optimistic edge, and closes the modal.
        for (control, badges, verb, listed, after) in [
            (
                Control::StopSelected,
                vec![Badge::Idle, Badge::Busy, Badge::Stopped, Badge::Crashed],
                ConfirmVerb::Stop { skipped: 2 },
                ["a", "b"],
                Some(Badge::Stopping),
            ),
            (
                Control::StartSelected,
                vec![Badge::Stopped, Badge::Crashed, Badge::Idle],
                ConfirmVerb::Start { skipped: 1 },
                ["a", "b"],
                Some(Badge::Starting),
            ),
            (
                Control::RestartSelected,
                vec![Badge::Idle, Badge::Stopped, Badge::Stopping],
                ConfirmVerb::Restart { skipped: 1 },
                ["a", "b"],
                None,
            ),
            (
                Control::RunSelected,
                vec![Badge::Idle, Badge::Stopped, Badge::Idle, Badge::Busy],
                ConfirmVerb::Run { skipped: 2 },
                ["a", "c"],
                None,
            ),
        ] {
            let cards = ["a", "b", "c", "d"]
                .into_iter()
                .zip(badges)
                .map(|(name, badge)| card(name, badge))
                .collect();
            let mut model = grouped_model(cards);
            let dispatched = named(
                &top_command(&control, &model)
                    .sent()
                    .into_iter()
                    .map(|(command, _)| command)
                    .collect::<Vec<_>>(),
            );
            let (d, recorded) = dispatch_at(control.clone(), &mut model, Instant::now());
            assert!(
                recorded.is_empty(),
                "{control:?}: the first press writes nothing"
            );
            assert!(d.redraw, "{control:?}: opening the modal repaints");
            let pending = model.pending_confirm().expect("the modal is up").clone();
            assert_eq!(pending.verb, verb, "{control:?}");
            assert_eq!(pending.targets, listed, "{control:?}");
            assert_eq!(
                dispatched
                    .iter()
                    .map(|(_, s)| s.as_str())
                    .collect::<Vec<_>>(),
                listed,
                "{control:?}: the modal lists exactly the dispatched set"
            );
            let recorded = dispatch_recording(Control::ConfirmAccepted, &mut model);
            assert_eq!(named(&recorded), dispatched, "{control:?}: y fans out");
            assert!(!model.is_confirming(), "{control:?}: y closes the modal");
            if let Some(after) = after {
                for name in listed {
                    let c = model.cards.iter().find(|c| c.name == name).unwrap();
                    assert_eq!(c.badge, after, "{control:?}: {name} went transitional");
                }
            }
        }

        // `n` dismisses the confirm, and nothing reaches the wire.
        let mut model = grouped_model(vec![card("a", Badge::Idle), card("b", Badge::Busy)]);
        dispatch_recording(Control::StopSelected, &mut model);
        assert!(model.is_confirming(), "the modal is up before n");
        assert!(dispatch_recording(Control::ConfirmCancelled, &mut model).is_empty());
        assert!(!model.is_confirming(), "n closes the modal");
    }

    #[test]
    fn a_single_eligible_member_and_a_service_row_apply_directly() {
        // The instant path is untouched. A group whose only eligible member is one
        // service, and an individual service row inside a multi-member group, both write on
        // the first press with no modal — for every verb. `eligible`/`ineligible` are the
        // badges that verb's gate does and does not take — the `x` row avoiding `Stopping`,
        // which would divert that press to the force arm. `r` refuses only a draining card,
        // so `Stopping` is its ineligible badge (nothing diverts a restart).
        for (control, eligible, ineligible) in [
            (Control::StopSelected, Badge::Idle, Badge::Stopped),
            (Control::StartSelected, Badge::Stopped, Badge::Idle),
            (Control::RestartSelected, Badge::Stopped, Badge::Stopping),
            (Control::RunSelected, Badge::Idle, Badge::Busy),
        ] {
            // (a) a group header whose only eligible member is `a`.
            let mut group = grouped_model(vec![
                card("a", eligible),
                card("b", ineligible),
                card("c", ineligible),
            ]);
            let recorded = dispatch_recording(control.clone(), &mut group);
            assert_eq!(
                recorded
                    .iter()
                    .filter_map(command_service)
                    .collect::<Vec<_>>(),
                vec!["a"],
                "{control:?}: one eligible member acts at once"
            );
            assert!(
                !group.is_confirming(),
                "{control:?}: one eligible member opens no modal"
            );

            // (b) an individual service row of a group whose members are *all* eligible: the
            // header would fan out to three, but `selected_targets` on a row yields that one
            // card, so the fan-out can never reach 2.
            let mut row = grouped_model(vec![
                card("a", eligible),
                card("b", eligible),
                card("c", eligible),
            ]);
            row.apply_intent(UiIntent::GroupExpandAll); // groups boot collapsed (ADR-0066)
            row.apply_intent(UiIntent::SelectDown);
            let selected: Vec<String> = row
                .selected_targets()
                .iter()
                .map(|c| c.name.clone())
                .collect();
            assert_eq!(selected.len(), 1, "{control:?}: the selection is one row");
            let recorded = dispatch_recording(control.clone(), &mut row);
            assert_eq!(
                recorded
                    .iter()
                    .filter_map(command_service)
                    .collect::<Vec<_>>(),
                vec![selected[0].as_str()],
                "{control:?}: only the selected row is acted on"
            );
            assert!(
                !row.is_confirming(),
                "{control:?}: a service row opens no modal"
            );
        }
    }

    #[test]
    fn a_group_x_on_a_header_fans_out_over_every_member() {
        // A group operator key on a header acts on every member of its package — the
        // confirm lists them all, and `y` writes one command per listed member. A package
        // whose name merely starts with this one's (`afkdx` vs. `afkd`) is untouched.
        let mut cards = vec![
            card("afkd.builder", Badge::Idle),
            card("afkd.critic", Badge::Busy),
            card("afkd.top", Badge::Idle),
            card("afkdx.solo", Badge::Idle),
        ];
        for (c, group) in cards.iter_mut().zip(["afkd", "afkd", "afkd", "afkdx"]) {
            c.group = group.to_string();
        }
        let mut model = model_with(cards);
        // The board boots flat (ADR-0066 amendment), where there are no headers to fan out from;
        // flip into the grouped tree this test is about.
        model.apply_intent(UiIntent::ViewToggle);
        model.apply_intent(UiIntent::SelectFirst); // the `afkd` header
        let recorded = dispatch_recording(Control::StopSelected, &mut model);
        assert!(recorded.is_empty(), "the first x writes no stop");
        let pending = model.pending_confirm().expect("the stop modal is up");
        assert_eq!(
            pending.verb,
            ConfirmVerb::Stop { skipped: 0 },
            "every member is stoppable"
        );
        assert_eq!(
            pending.targets,
            [
                "afkd.builder".to_string(),
                "afkd.critic".to_string(),
                "afkd.top".to_string(),
            ],
            "every member of the package — and nothing from `afkdx`"
        );
        let recorded = dispatch_recording(Control::ConfirmAccepted, &mut model);
        assert_eq!(recorded.iter().filter_map(command_service).count(), 3);
    }

    #[test]
    fn an_active_filter_narrows_the_run_confirm_set() {
        // The filter narrows the fan-out (both read `visible_cards`): a `/` filter hiding one
        // eligible member means the opened set == the filtered `top_command` set, proving the
        // dialog does not run a member the filter hid.
        let mut model = grouped_model(vec![
            card("keep_a", Badge::Idle),
            card("keep_b", Badge::Idle),
            card("drop_c", Badge::Idle),
        ]);
        model.apply_intent(UiIntent::FilterBegin);
        for ch in "keep".chars() {
            model.apply_intent(UiIntent::FilterPush(ch));
        }
        model.apply_intent(UiIntent::FilterConfirm);
        model.apply_intent(UiIntent::SelectFirst);
        let dispatched: Vec<String> = top_command(&Control::RunSelected, &model)
            .sent()
            .into_iter()
            .filter_map(|(command, _)| match command {
                Command::Run { service } => Some(service),
                _ => None,
            })
            .collect();
        assert_eq!(
            dispatched,
            vec!["keep_a".to_string(), "keep_b".to_string()],
            "the filter hides drop_c from the fan-out"
        );
        dispatch_recording(Control::RunSelected, &mut model);
        let pending = model.pending_confirm().expect("modal is up");
        assert_eq!(
            pending.targets, dispatched,
            "the confirm lists only the filtered members"
        );
        assert_eq!(pending.verb, ConfirmVerb::Run { skipped: 0 });
    }

    #[test]
    fn a_group_run_acks_the_dispatched_count_not_the_selected_one() {
        // A group `[t]` reaches the wire only through the confirm modal's `y`, which
        // re-gates — so the ack must count what was *dispatched*. Four selected, three
        // displayed in the modal (one is `Starting`), and a daemon event flips a fourth to
        // `Busy` while the modal is up: only the post-gate count can produce "Running 2".
        let mut model = grouped_model(vec![
            card("lunchbox.デプロイ", Badge::Idle),
            card("lunchbox.reindex", Badge::Idle),
            card("lunchbox.kanban", Badge::Idle),
            card("lunchbox.warm", Badge::Starting),
        ]);
        let recorded = dispatch_recording(Control::RunSelected, &mut model);
        assert!(recorded.is_empty(), "the first t writes nothing");
        let pending = model.pending_confirm().expect("the run modal is up");
        assert_eq!(pending.targets.len(), 3, "the Starting member is skipped");

        // A run starts on one of the listed members while the operator reads the modal.
        model.apply(
            ServiceEvent::RunStarted {
                service: "lunchbox.kanban".into(),
            },
            Instant::now(),
        );

        let now = Instant::now();
        let (_, recorded) = dispatch_at(Control::ConfirmAccepted, &mut model, now);
        assert_eq!(
            recorded,
            vec![
                Command::Run {
                    service: "lunchbox.デプロイ".into()
                },
                Command::Run {
                    service: "lunchbox.reindex".into()
                },
            ],
            "the busy member fell out of the re-gate"
        );
        assert_eq!(
            model.flash_message(now).as_deref(),
            Some("Running 2 services"),
            "selected 4, displayed 3, dispatched 2"
        );
    }

    #[test]
    fn x_on_a_wedged_selection_raises_the_force_confirm() {
        // The `x x` gesture (ADR-0026): a `StopSelected` whose selection holds a `Stopping`
        // card opens the force-stop confirm instead of writing another `Stop`. The force gate
        // is matched *before* the fan-out gate, so a mixed group stays the force confirm,
        // capturing only the wedged members; `y` writes one `Abandon` per captured target
        // (no optimistic edge — the poisoned Crashed settles from the event), `n` nothing.
        let mut model = model_with(vec![card("a", Badge::Stopping)]);
        let (d, recorded) = dispatch_at(Control::StopSelected, &mut model, Instant::now());
        assert!(recorded.is_empty(), "the second x writes no wire command");
        assert!(d.redraw, "opening the modal repaints");
        let pending = model.pending_confirm().expect("the modal is up");
        assert_eq!(pending.verb, ConfirmVerb::Force);
        assert_eq!(pending.targets, ["a"]);
        assert!(dispatch_recording(Control::ConfirmCancelled, &mut model).is_empty());
        assert!(!model.is_confirming(), "cancel closes the modal");
        dispatch_recording(Control::StopSelected, &mut model);
        assert_eq!(
            named(&dispatch_recording(Control::ConfirmAccepted, &mut model)),
            each("abandon", &["a"])
        );
        assert!(!model.is_confirming(), "confirming closes the modal");

        let mut group = grouped_model(vec![
            card("a", Badge::Stopping),
            card("b", Badge::Idle),
            card("c", Badge::Busy),
            card("d", Badge::Stopping),
        ]);
        assert!(dispatch_recording(Control::StopSelected, &mut group).is_empty());
        let pending = group.pending_confirm().expect("the modal is up");
        assert_eq!(pending.verb, ConfirmVerb::Force, "the force gate wins");
        assert_eq!(pending.targets, ["a", "d"]);
        assert_eq!(
            named(&dispatch_recording(Control::ConfirmAccepted, &mut group)),
            each("abandon", &["a", "d"])
        );
    }

    #[test]
    fn every_dispatched_key_acks_in_the_footer() {
        // Every dispatched batch says it landed, in the confirm modal's `{Verb} {count}
        // {noun}` shape and counting what reached the wire, whether or not a badge moved: a
        // badge flip is a row that flickers, not a sentence. `[t]` folds no **optimistic**
        // edge on purpose — the client cannot know whether the beat it woke will claim
        // anything — so its ack is the footer alone, the row and its countdown untouched; a
        // terminal card's `[r]` re-arms with no local edge either. `Ctrl+R` acks the press,
        // and the daemon's own verdict takes the line over when it lands.
        const X: &str = "lunchbox.デプロイ";
        let group = |members: &[(&str, Badge)]| {
            grouped_model(members.iter().map(|(n, b)| card(n, *b)).collect())
        };
        let rows = vec![
            (
                selected_row(Badge::Idle),
                vec![Control::RunSelected],
                each("run", &[X]),
                "Running lunchbox.デプロイ",
                vec![Badge::Idle],
            ),
            (
                selected_row(Badge::Stopped),
                vec![Control::RestartSelected],
                each("restart", &[X]),
                "Restarting lunchbox.デプロイ",
                vec![Badge::Stopped],
            ),
            (
                selected_row(Badge::Crashed),
                vec![Control::RestartSelected],
                each("restart", &[X]),
                "Restarting lunchbox.デプロイ",
                vec![Badge::Crashed],
            ),
            (
                selected_row(Badge::Idle),
                vec![Control::RestartSelected],
                each("restart", &[X]),
                "Restarting lunchbox.デプロイ",
                vec![Badge::Stopping],
            ),
            (
                selected_row(Badge::Stopped),
                vec![Control::StartSelected],
                each("start", &[X]),
                "Starting lunchbox.デプロイ",
                vec![Badge::Starting],
            ),
            (
                selected_row(Badge::Idle),
                vec![Control::StopSelected],
                each("stop", &[X]),
                "Stopping lunchbox.デプロイ",
                vec![Badge::Stopping],
            ),
            (
                selected_row(Badge::Idle),
                vec![
                    Control::StopSelected,
                    Control::StopSelected,
                    Control::ConfirmAccepted,
                ],
                [each("stop", &[X]), each("abandon", &[X])].concat(),
                "Force-stopping lunchbox.デプロイ",
                vec![Badge::Stopping],
            ),
            (
                group(&[
                    (X, Badge::Stopping),
                    ("lunchbox.café_wörker", Badge::Stopping),
                    ("lunchbox.reindex", Badge::Idle),
                ]),
                vec![Control::StopSelected, Control::ConfirmAccepted],
                each("abandon", &[X, "lunchbox.café_wörker"]),
                "Force-stopping 2 stuck services",
                vec![Badge::Stopping, Badge::Stopping, Badge::Idle],
            ),
            (
                group(&[
                    (X, Badge::Stopped),
                    ("lunchbox.reindex", Badge::Crashed),
                    ("lunchbox.kanban", Badge::Stopped),
                ]),
                vec![Control::RestartSelected, Control::ConfirmAccepted],
                each("restart", &[X, "lunchbox.reindex", "lunchbox.kanban"]),
                "Restarting 3 services",
                vec![Badge::Stopped, Badge::Crashed, Badge::Stopped],
            ),
            (
                group(&[
                    (X, Badge::Stopped),
                    ("lunchbox.reindex", Badge::Crashed),
                    ("lunchbox.kanban", Badge::Idle),
                ]),
                vec![Control::RestartSelected, Control::ConfirmAccepted],
                each("restart", &[X, "lunchbox.reindex", "lunchbox.kanban"]),
                "Restarting 3 services",
                vec![Badge::Stopped, Badge::Crashed, Badge::Stopping],
            ),
        ];
        for (mut model, presses, commands, flash, badges) in rows {
            let countdown = Some(Instant::now());
            model.stamp_next_run(X, countdown);
            let now = Instant::now();
            let mut sent = Vec::new();
            let mut redraw = false;
            for control in &presses {
                let (d, recorded) = dispatch_at(control.clone(), &mut model, now);
                sent.extend(recorded);
                redraw = d.redraw;
            }
            assert_eq!(named(&sent), commands, "{presses:?} → {flash}");
            assert_eq!(
                model.flash_message(now).as_deref(),
                Some(flash),
                "{presses:?}"
            );
            assert!(redraw, "{flash}: the ack is something to paint");
            assert_eq!(
                model.cards.iter().map(|c| c.badge).collect::<Vec<_>>(),
                badges,
                "{flash}"
            );
            if presses == [Control::RunSelected] {
                assert_eq!(
                    model.cards[0].next_run_at, countdown,
                    "no countdown moved locally — the daemon's clear owns that"
                );
            }
        }

        let mut live = selected_row(Badge::Idle);
        let now = Instant::now();
        let (_, recorded) = dispatch_at(Control::Reload, &mut live, now);
        assert_eq!(recorded, vec![Command::Reload]);
        assert_eq!(live.flash_message(now).as_deref(), Some("Reloading config"));
    }

    #[test]
    fn every_gate_that_swallows_a_key_says_why() {
        // One row per gate in the card's refusal table, each read
        // off the footer the dispatch actually posted — the refusal comes from the gate that
        // swallowed the key, never from a second predicate. A refused key writes nothing,
        // mints no optimistic edge and opens no confirm modal.
        let now = Instant::now();
        let refused = |model: &mut DashboardModel, control: Control| {
            let (dispatched, recorded) = dispatch_at(control.clone(), model, now);
            assert!(recorded.is_empty(), "{control:?} wrote {recorded:?}");
            assert!(dispatched.redraw, "{control:?}: a refusal repaints");
            assert!(model.pending_confirm().is_none(), "{control:?}: no modal");
            model.flash_message(now).unwrap_or_default()
        };

        for (badge, control, want) in [
            (
                Badge::Idle,
                Control::StartSelected,
                "✕ lunchbox.デプロイ is idle",
            ),
            (
                Badge::Stopped,
                Control::StopSelected,
                "✕ lunchbox.デプロイ is stopped",
            ),
            (
                Badge::Stopped,
                Control::RunSelected,
                "✕ lunchbox.デプロイ is stopped",
            ),
            (
                Badge::Busy,
                Control::RunSelected,
                "✕ lunchbox.デプロイ is busy",
            ),
            (
                Badge::Starting,
                Control::RunSelected,
                "✕ lunchbox.デプロイ is starting",
            ),
            (
                Badge::Stopping,
                Control::RestartSelected,
                "✕ lunchbox.デプロイ is stopping",
            ),
        ] {
            let mut model = selected_row(badge);
            assert_eq!(
                refused(&mut model, control.clone()),
                want,
                "{control:?} on {badge:?}"
            );
        }

        // The poison gate names the flag on both of its keys, not the `Crashed` badge — the
        // footer used to ack a `Restarting <name>` the daemon then no-oped.
        for control in [Control::StartSelected, Control::RestartSelected] {
            let mut model = selected_row(Badge::Crashed);
            model.cards[0].poisoned = true;
            assert_eq!(
                refused(&mut model, control),
                "✕ lunchbox.デプロイ was force-abandoned"
            );
            assert_eq!(
                model.cards[0].badge,
                Badge::Crashed,
                "the card is untouched"
            );
        }

        // `Ctrl+R` while the daemon drains is the one verb a drain refuses client-side — the
        // restart reads the config anyway. A service verb is the daemon's to refuse
        // (ADR-0026, 2026-10-07): `x` on the same draining card still reaches the wire.
        let mut draining = selected_row(Badge::Idle);
        draining.begin_quitting(now);
        assert_eq!(
            refused(&mut draining, Control::Reload),
            "✕ The daemon is shutting down"
        );
        assert_eq!(
            dispatch_at(Control::StopSelected, &mut draining, now)
                .1
                .len(),
            1
        );
        // …and the footer and `?` legend read the refusal off the same predicate, so the key
        // they stop advertising during a drain is exactly this one — not two lists that drift.
        assert!(afkd_tui::quitting_refuses(&Control::Reload));
        for control in [
            Control::StartSelected,
            Control::StopSelected,
            Control::RunSelected,
            Control::RestartSelected,
            Control::ForceConfirmed,
            Control::QueueWiden,
            Control::QueueNarrow,
            Control::Quit,
            Control::ConfirmAccepted,
            Control::ConfirmCancelled,
            Control::Intent(UiIntent::SelectDown),
            Control::Redraw,
            Control::Continue,
        ] {
            assert!(
                !afkd_tui::quitting_refuses(&control),
                "{control:?} stays live through a drain"
            );
        }

        // A group with no eligible member refuses as the group, with the verb it found
        // nothing to do for.
        let mut group = model_with(
            ["lunchbox.デプロイ", "lunchbox.reindex"]
                .map(|n| {
                    let mut c = card(n, Badge::Idle);
                    c.group = "lunchbox".to_string();
                    c
                })
                .to_vec(),
        );
        group.apply_intent(UiIntent::ViewToggle);
        group.apply_intent(UiIntent::GroupCollapseAll);
        group.apply_intent(UiIntent::SelectFirst);
        // Collapsed, the cursor rests on the header, whose members are the target.
        assert_eq!(group.selected_group(), Some("lunchbox"));
        assert_eq!(
            refused(&mut group, Control::StartSelected),
            "✕ Nothing in lunchbox to start"
        );

        // A multi-copy family refuses as its row (ADR-0047 #8): its copies are one service.
        let mut family = family_row([Badge::Stopped; 3]);
        assert_eq!(
            refused(&mut family, Control::StopSelected),
            "✕ selfdev.develop is stopped"
        );
        let mut family = family_row([Badge::Crashed; 3]);
        for c in &mut family.cards[..3] {
            c.poisoned = true;
        }
        family.regroup_families();
        assert_eq!(
            refused(&mut family, Control::StartSelected),
            "✕ selfdev.develop was force-abandoned"
        );

        // The lane verbs on a card with no lane name the card; on a group header — which is
        // not a card at all, and whose members the lane keys deliberately never fan out over
        // — they say a group is not a queue.
        let mut solo = lane_board(Some(2));
        select_row(&mut solo, "solo");
        assert_eq!(
            refused(&mut solo, Control::QueueWiden),
            "✕ solo is not on a queue"
        );
        let mut grouped = grouped_model(
            ["媒体.encode", "媒体.thumbs"]
                .map(|n| {
                    let mut c = card(n, Badge::Idle);
                    c.queue = "ops.媒体-gpu".to_string();
                    c.queue_capacity = Some(2);
                    c
                })
                .to_vec(),
        );
        for control in [Control::QueueWiden, Control::QueueNarrow] {
            assert_eq!(refused(&mut grouped, control), "✕ A group is not a queue");
        }

        // A lane row names no card and no set of services, so every operator verb is
        // refused by name — the fan-out confirm included, the one way a key on a non-card row
        // could otherwise still act.
        let mut lane = lane_board(Some(2));
        select_lane(&mut lane, "ops.媒体-gpu");
        for control in [
            Control::StartSelected,
            Control::StopSelected,
            Control::RunSelected,
            Control::RestartSelected,
        ] {
            assert_eq!(fanout_confirm(&control, &lane), None, "{control:?}");
            assert_eq!(
                refused(&mut lane, control),
                "✕ ops.媒体-gpu is a queue, not a service"
            );
        }

        // Any verb with nothing selected at all.
        for control in [
            Control::StartSelected,
            Control::StopSelected,
            Control::RunSelected,
            Control::RestartSelected,
            Control::QueueWiden,
            Control::QueueNarrow,
        ] {
            let mut empty = model_with(Vec::new());
            assert_eq!(
                refused(&mut empty, control.clone()),
                "✕ Nothing is selected",
                "{control:?}"
            );
        }
    }

    #[test]
    fn a_daemon_no_op_or_refusal_takes_the_optimistic_edge_back() {
        // The daemon answers a verb it did not act on — emitting no event of its own — with
        // `Meta::ControlNoOp`, or with `Meta::ControlRefused` during a quit (ADR-0026,
        // 2026-10-07: a quit still dispatches `s`, and the daemon decides per service). That
        // frame is the only thing that can take the card back out of its optimistic edge, so
        // it repaints now and names what the daemon left: the badge the revert restored, or,
        // for a verb that minted no edge, that there was nothing to do.
        let mut sinks: HashMap<String, Arc<dyn LogSink>> = HashMap::new();
        let service = || "lunchbox.デプロイ".to_string();
        for (badge, quitting, control, frame, flash) in [
            (
                Badge::Stopped,
                false,
                Control::StartSelected,
                Meta::ControlNoOp { service: service() },
                "✕ lunchbox.デプロイ is already stopped",
            ),
            (
                Badge::Crashed,
                false,
                Control::StartSelected,
                Meta::ControlNoOp { service: service() },
                "✕ lunchbox.デプロイ is already crashed",
            ),
            (
                Badge::Idle,
                false,
                Control::RunSelected,
                Meta::ControlNoOp { service: service() },
                "✕ lunchbox.デプロイ has nothing to do",
            ),
            (
                Badge::Stopped,
                true,
                Control::StartSelected,
                Meta::ControlRefused {
                    service: service(),
                    message: "The daemon is shutting down".into(),
                },
                "✕ The daemon is shutting down",
            ),
        ] {
            let mut model = selected_row(badge);
            if quitting {
                model.begin_quitting(Instant::now());
            }
            assert_eq!(
                dispatch_recording(control.clone(), &mut model).len(),
                1,
                "{control:?} on {badge:?} reached the wire"
            );
            let repaint = apply_frame(Frame::Meta(frame), &mut model, &no_sink, &mut sinks);
            assert_eq!(repaint, Repaint::Now, "{flash}");
            assert_eq!(
                model.cards[0].badge, badge,
                "{flash}: the edge was taken back"
            );
            assert_eq!(model.flash_message(Instant::now()).as_deref(), Some(flash));
        }

        // The daemon's own error sentence passes through: only the class glyph is the client's.
        let mut model = lane_board(Some(1));
        apply_frame(
            Frame::Meta(Meta::Error {
                message: "Queue ops.ghost does not exist".into(),
            }),
            &mut model,
            &no_sink,
            &mut sinks,
        );
        assert_eq!(
            model.flash_message(Instant::now()).as_deref(),
            Some("✕ Queue ops.ghost does not exist")
        );
    }

    fn lane_board(capacity: Option<u32>) -> DashboardModel {
        let mut model = model_with(
            ["媒体.encode", "媒体.thumbs", "媒体.render", "solo"]
                .map(|n| card(n, Badge::Idle))
                .to_vec(),
        );
        for c in model.cards.iter_mut().filter(|c| c.name != "solo") {
            c.queue = "ops.媒体-gpu".to_string();
            c.queue_priority = "normal".to_string();
            c.queue_capacity = capacity;
        }
        model.apply_intent(UiIntent::SelectFirst);
        model
    }

    /// Move the selection onto the row named `name`.
    fn select_row(model: &mut DashboardModel, name: &str) {
        model.apply_intent(UiIntent::SelectFirst);
        while model.selected_card().is_some_and(|c| c.name != name) {
            model.apply_intent(UiIntent::SelectDown);
        }
        assert_eq!(
            model.selected_card().map(|c| c.name.as_str()),
            Some(name),
            "the fixture holds a row named `{name}`"
        );
    }

    /// Put the cursor on the `Queues` row for `lane` — the section is the board's tail, so
    /// `G` lands in it and `k` walks up to the lane wanted.
    fn select_lane(model: &mut DashboardModel, lane: &str) {
        model.apply_intent(UiIntent::SelectLast);
        while model.selected_queue().is_some_and(|(l, _)| l != lane) {
            model.apply_intent(UiIntent::SelectUp);
        }
        assert_eq!(
            model.selected_queue().map(|(l, _)| l),
            Some(lane),
            "the fixture holds a `{lane}` lane row"
        );
    }

    #[test]
    fn the_lane_keys_send_an_absolute_target_off_the_selected_lane() {
        // The capacity is the **lane's**, so the same absolute target comes off any of its
        // members, off the `Queues` row itself (where no card names it), and off a family row
        // — the key does not care which row the cursor is on, only which lane it names. The
        // target is absolute, not a delta: two dashboards pressing `+` in the same second
        // converge on one value instead of stacking. And the client owns **no** bound: a lane
        // at 1 still writes a `-` of 0, one showing nothing (`None`: skew, or a husk) is read
        // as the default lane of one, and one at `Some(0)` steps off the zero; the daemon
        // clamps and answers.
        enum Row {
            Member(&'static str),
            Lane,
            Family,
        }
        let mut rows = Vec::new();
        for member in ["媒体.encode", "媒体.thumbs", "媒体.render"] {
            rows.push((Row::Member(member), Some(2), 3u32, 1u32));
        }
        for (showing, widen, narrow) in [(Some(1), 2, 0), (Some(0), 1, 0), (None, 2, 0)] {
            rows.push((Row::Member("媒体.encode"), showing, widen, narrow));
        }
        for (showing, widen, narrow) in [
            (Some(2), 3, 1),
            (Some(1), 2, 0),
            (Some(0), 1, 0),
            (None, 2, 0),
        ] {
            rows.push((Row::Lane, showing, widen, narrow));
        }
        rows.push((Row::Family, Some(2), 3, 1));
        for (row, showing, widen, narrow) in rows {
            let (model, queue, what) = match row {
                Row::Member(name) => {
                    let mut model = lane_board(showing);
                    select_row(&mut model, name);
                    (model, "ops.媒体-gpu", name.to_string())
                }
                Row::Lane => {
                    let mut model = lane_board(showing);
                    select_lane(&mut model, "ops.媒体-gpu");
                    (model, "ops.媒体-gpu", "the lane row".to_string())
                }
                Row::Family => (
                    family_row([Badge::Busy, Badge::Idle, Badge::Idle]),
                    "selfdev.gpu",
                    "the family row".to_string(),
                ),
            };
            for (control, capacity) in
                [(Control::QueueWiden, widen), (Control::QueueNarrow, narrow)]
            {
                assert_eq!(
                    top_command(&control, &model).sent(),
                    vec![(
                        Command::QueueCapacity {
                            queue: queue.into(),
                            capacity,
                        },
                        None
                    )],
                    "{control:?} on {what} showing {showing:?}"
                );
            }
        }
    }

    #[test]
    fn a_lane_key_waits_for_the_broadcast_to_move_every_member() {
        // "The number on screen is the daemon's": the dispatch that writes the frame folds
        // **no** local edge and raises **no** flash of its own — a client that guessed would
        // disagree with a second dashboard the instant the daemon clamped. The footer line
        // and the move come from the daemon's broadcast instead, so a bound no-op still
        // flashes and the operator who did not press is told; the one fold moves the row the
        // cursor is on **and** every service on the lane (the row is derived from those
        // cards), so the next press starts from the new value.
        let mut model = lane_board(Some(2));
        select_lane(&mut model, "ops.媒体-gpu");
        let now = Instant::now();
        let (d, recorded) = dispatch_at(Control::QueueWiden, &mut model, now);
        assert!(d.redraw, "the write is worth a repaint");
        assert_eq!(
            recorded,
            vec![Command::QueueCapacity {
                queue: "ops.媒体-gpu".into(),
                capacity: 3,
            }]
        );
        assert_eq!(
            model.flash_message(now),
            None,
            "the send acknowledges nothing"
        );
        assert_eq!(model.selected_queue(), Some(("ops.媒体-gpu", Some(2))));
        let capacities = |model: &DashboardModel| {
            model
                .cards
                .iter()
                .map(|c| c.queue_capacity)
                .collect::<Vec<_>>()
        };
        assert_eq!(capacities(&model), [Some(2), Some(2), Some(2), None]);

        let mut sinks: HashMap<String, Arc<dyn LogSink>> = HashMap::new();
        let mut broadcast = |model: &mut DashboardModel, capacity| {
            apply_frame(
                Frame::Meta(Meta::QueueCapacity {
                    queue: "ops.媒体-gpu".into(),
                    capacity,
                }),
                model,
                &no_sink,
                &mut sinks,
            )
        };
        assert_eq!(broadcast(&mut model, 3), Repaint::Now);
        assert_eq!(
            model.flash_message(now).as_deref(),
            Some("Queue ops.媒体-gpu · capacity set to 3")
        );
        assert_eq!(model.selected_queue(), Some(("ops.媒体-gpu", Some(3))));
        assert_eq!(capacities(&model), [Some(3), Some(3), Some(3), None]);
        select_row(&mut model, "媒体.render");
        assert_eq!(
            dispatch_recording(Control::QueueWiden, &mut model),
            [Command::QueueCapacity {
                queue: "ops.媒体-gpu".into(),
                capacity: 4,
            }]
        );
        // The keypress path (`-` to zero) and a reload's re-assert both land on this arm:
        // `0` is a declared pause, not a capacity of nothing.
        broadcast(&mut model, 0);
        assert_eq!(
            model.flash_message(Instant::now()).as_deref(),
            Some("Queue ops.媒体-gpu paused")
        );
        // A drain sends a lane key all the same: a lane whose services' stop band has not
        // been reached still runs work (ADR-0026, 2026-10-07).
        model.begin_quitting(now);
        assert_eq!(
            dispatch_recording(Control::QueueWiden, &mut model),
            [Command::QueueCapacity {
                queue: "ops.媒体-gpu".into(),
                capacity: 1,
            }]
        );
    }

    // ---- ADR-0047 #8 (amended 2026-10-20): a multi-copy family's keys reach every copy ----

    /// A board of `selfdev.develop ×3` (copies wearing `badges`) beside `selfdev.review`,
    /// both in the `selfdev` package, the cursor on the family row.
    fn family_row(badges: [Badge; 3]) -> DashboardModel {
        let mut cards: Vec<CardModel> = badges
            .iter()
            .enumerate()
            .map(|(n, b)| {
                let mut c = card(&format!("selfdev.develop.{n}"), *b);
                c.group = "selfdev".into();
                c.queue = "selfdev.gpu".into();
                c.queue_capacity = Some(2);
                c
            })
            .collect();
        let mut review = card("selfdev.review", Badge::Idle);
        review.group = "selfdev".into();
        cards.push(review);
        let mut model = model_with(cards);
        model.apply_intent(UiIntent::SelectFirst);
        assert_eq!(model.selected_card().unwrap().name, "selfdev.develop");
        model
    }

    fn copies(verb: &'static str, ns: &[usize]) -> Vec<(&'static str, String)> {
        ns.iter()
            .map(|n| (verb, format!("selfdev.develop.{n}")))
            .collect()
    }

    #[test]
    fn a_family_row_key_reaches_every_eligible_copy() {
        // A key on the family row reaches every copy that can take it, as `afkd stop develop`
        // does: one family is one service, so there is no fan-out modal and the ack names the
        // row. A second `x` forces only the wedged copies, listing the family once.
        for (badges, presses, commands, flash, force) in [
            (
                [Badge::Busy, Badge::Idle, Badge::Busy],
                vec![Control::StopSelected],
                copies("stop", &[0, 1, 2]),
                Some("Stopping selfdev.develop"),
                false,
            ),
            (
                [Badge::Idle; 3],
                vec![Control::RestartSelected],
                copies("restart", &[0, 1, 2]),
                Some("Restarting selfdev.develop"),
                false,
            ),
            (
                [Badge::Idle; 3],
                vec![Control::RunSelected],
                copies("run", &[0, 1, 2]),
                Some("Running selfdev.develop"),
                false,
            ),
            (
                [Badge::Idle, Badge::Busy, Badge::Idle],
                vec![Control::RunSelected],
                copies("run", &[0, 2]),
                Some("Running selfdev.develop"),
                false,
            ),
            (
                [Badge::Stopping, Badge::Stopping, Badge::Busy],
                vec![Control::StopSelected, Control::ConfirmAccepted],
                copies("abandon", &[0, 1]),
                None,
                true,
            ),
        ] {
            let mut model = family_row(badges);
            let now = Instant::now();
            let (_, first) = dispatch_at(presses[0].clone(), &mut model, now);
            if force {
                assert!(first.is_empty(), "the second x only raises the modal");
                let pending = model.pending_confirm().expect("the force modal is up");
                assert_eq!(pending.verb, ConfirmVerb::Force);
                assert_eq!(
                    pending.targets,
                    ["selfdev.develop"],
                    "the family is listed once"
                );
            }
            let mut sent = first;
            for control in &presses[1..] {
                sent.extend(dispatch_at(control.clone(), &mut model, now).1);
            }
            assert_eq!(named(&sent), commands, "{presses:?} on {badges:?}");
            assert!(!model.is_confirming(), "{presses:?} on {badges:?}");
            if let Some(flash) = flash {
                assert_eq!(model.flash_message(now).as_deref(), Some(flash));
            }
            if presses == [Control::StopSelected] {
                assert!(model.cards[..3].iter().all(|c| c.badge == Badge::Stopping));
                assert_eq!(model.selected_card().unwrap().badge, Badge::Stopping);
            }
        }
    }

    #[test]
    fn a_group_confirm_counts_a_family_once() {
        // `x` on the `selfdev` header reaches the family's three copies and `review`: the
        // modal lists two services, and `y` writes four stops.
        let mut model = family_row([Badge::Idle; 3]);
        model.apply_intent(UiIntent::ViewToggle);
        model.apply_intent(UiIntent::SelectFirst);
        assert_eq!(model.selected_group(), Some("selfdev"));
        assert!(dispatch_recording(Control::StopSelected, &mut model).is_empty());
        let pending = model.pending_confirm().expect("the modal is up");
        assert_eq!(pending.verb, ConfirmVerb::Stop { skipped: 0 });
        assert_eq!(pending.targets, ["selfdev.develop", "selfdev.review"]);
        let now = Instant::now();
        let (_, sent) = dispatch_at(Control::ConfirmAccepted, &mut model, now);
        let mut expected = copies("stop", &[0, 1, 2]);
        expected.push(("stop", "selfdev.review".into()));
        assert_eq!(named(&sent), expected);
        assert_eq!(
            model.flash_message(now).as_deref(),
            Some("Stopping 2 services")
        );
        // A run-now over the group skips the busy family whole, counting it once.
        let mut model = family_row([Badge::Busy; 3]);
        model.apply_intent(UiIntent::ViewToggle);
        model.apply_intent(UiIntent::SelectFirst);
        let mut idle = card("selfdev.discuss", Badge::Idle);
        idle.group = "selfdev".into();
        model.cards.push(idle);
        model.regroup_families();
        assert!(dispatch_recording(Control::RunSelected, &mut model).is_empty());
        let pending = model.pending_confirm().expect("the modal is up");
        assert_eq!(pending.verb, ConfirmVerb::Run { skipped: 1 });
        assert_eq!(pending.targets, ["selfdev.review", "selfdev.discuss"]);
    }

    #[test]
    fn classify_handshake_per_reply() {
        // A compatible `Welcome` attaches and keeps the daemon's version for the header, an
        // unauthenticated (`auth: open`) one included. A proto skew, an explicit reject and a
        // newer daemon's unrecognised reply are **fatal** — a redial cannot fix them, and an
        // old client must not spin in the reconnect loop. A `Challenge` is fatal to the
        // attach but flagged `challenged`, which `run_top` answers with a prompt and one
        // redial; nothing else trips that flag. A read fault mid-handshake is retryable —
        // the daemon is simply mid-restart.
        let welcome = |proto, auth| {
            Ok(Handshake::Welcome {
                proto,
                daemon: "9.9.9".into(),
                auth,
            })
        };
        for auth in [proto::Auth::None, proto::Auth::Open] {
            assert_eq!(
                classify_handshake(welcome(PROTO_VERSION, auth)).expect("attaches"),
                "9.9.9"
            );
        }
        for (reply, retryable, challenged, message) in [
            (
                welcome(PROTO_VERSION + 9, proto::Auth::None),
                false,
                false,
                "",
            ),
            (
                Ok(Handshake::Reject {
                    proto: PROTO_VERSION,
                    message: "auth required".into(),
                }),
                false,
                false,
                "refused",
            ),
            (
                Ok(Handshake::Challenge {
                    proto: PROTO_VERSION,
                }),
                false,
                true,
                "the daemon requires a password",
            ),
            (
                Ok(Handshake::Unknown),
                false,
                false,
                "unexpected handshake reply from the daemon",
            ),
            (
                Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof")),
                true,
                false,
                "",
            ),
        ] {
            let err = classify_handshake(reply).expect_err("not an attach");
            assert_eq!(
                (err.retryable, err.challenged),
                (retryable, challenged),
                "{err:?}"
            );
            assert!(err.message.contains(message), "{err:?}");
        }
    }

    #[test]
    fn classify_snapshot_accepts_snapshot_and_rejects_others() {
        let services = vec![seed_service()];
        let seed = classify_snapshot(Ok(Frame::Meta(Meta::Snapshot {
            services: services.clone(),
            quitting_ms: None,
            uptime_ms: 3_600_000,
            view: None,
        })))
        .expect("a snapshot yields its services");
        assert_eq!(seed.services, services);
        assert_eq!(
            seed.quitting_ms, None,
            "a non-draining snapshot classifies no drain age"
        );
        assert_eq!(
            seed.uptime_ms, 3_600_000,
            "the daemon uptime is carried off the frame"
        );
        assert_eq!(
            seed.view, None,
            "a daemon holding no fold state seeds none — the board boots collapsed"
        );

        // A draining snapshot carries the drain's age through the classifier.
        let draining = classify_snapshot(Ok(Frame::Meta(Meta::Snapshot {
            services: services.clone(),
            quitting_ms: Some(11_045),
            uptime_ms: 0,
            view: None,
        })))
        .expect("a snapshot yields its services");
        assert_eq!(
            draining.quitting_ms,
            Some(11_045),
            "a draining snapshot classifies the drain's age"
        );

        // A non-snapshot frame is a protocol breach (fatal).
        let wrong = classify_snapshot(Ok(Frame::Unknown)).expect_err("a non-snapshot is rejected");
        assert!(!wrong.retryable);

        // A read fault is retryable (the daemon dropped mid-attach).
        let dropped = classify_snapshot(Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof")))
            .expect_err("an EOF is an error");
        assert!(dropped.retryable);
    }

    // --- Endpoint / password resolution + the TCP wire path (ADR-0060 §6/§7) --------

    /// A `Config` carrying a `top { endpoint … password … }` block, for the resolution
    /// tests. Either scalar may be omitted (`None`).
    fn config_with_top(endpoint: Option<&str>, password: Option<&str>) -> Config {
        use afkd_lang::{SettingsEntry, SettingsTree, SettingsValue, TopSetting};
        let mut entries = Vec::new();
        if let Some(endpoint) = endpoint {
            entries.push(SettingsEntry {
                key: "endpoint".into(),
                line: 2,
                value: Some(SettingsValue::Scalar(endpoint.into())),
                block: None,
            });
        }
        if let Some(password) = password {
            entries.push(SettingsEntry {
                key: "password".into(),
                line: 3,
                value: Some(SettingsValue::Scalar(password.into())),
                block: None,
            });
        }
        Config {
            top: Some(TopSetting {
                settings: SettingsTree::from_entries(entries),
                line: 1,
            }),
            ..Config::default()
        }
    }

    #[test]
    fn resolve_target_precedence() {
        // The `<ip:port>` arg wins over `top { endpoint }`; the stored password comes from
        // `top { password }` regardless of the address source; no address ⇒ UDS. The table
        // over `with_default_port` is `endpoint.rs`'s; what is proven here is that
        // `resolve_target` routes through it.
        let port = DEFAULT_TOP_PORT;
        let rows = vec![
            (
                Some("arg-host:2"),
                Some((Some("cfg-host:1"), Some("s3cret"))),
                Some("arg-host:2".into()),
                Some("s3cret"),
            ),
            (
                None,
                Some((Some("cfg-host:1"), Some("s3cret"))),
                Some("cfg-host:1".into()),
                Some("s3cret"),
            ),
            (
                Some("arg-host:2"),
                Some((None, Some("s3cret"))),
                Some("arg-host:2".into()),
                Some("s3cret"),
            ),
            (None, None, None, None),
            // An endpoint and no stored password: the client will prompt.
            (
                None,
                Some((Some("cfg-host:1"), None)),
                Some("cfg-host:1".into()),
                None,
            ),
            (
                Some("198.51.100.39"),
                None,
                Some(format!("198.51.100.39:{port}")),
                None,
            ),
            (
                Some("198.51.100.39:9000"),
                None,
                Some("198.51.100.39:9000".into()),
                None,
            ),
            (Some("::1"), None, Some(format!("[::1]:{port}")), None),
            (Some("orion"), None, Some(format!("orion:{port}")), None),
            (
                None,
                Some((Some("198.51.100.39"), Some("s3cret"))),
                Some(format!("198.51.100.39:{port}")),
                Some("s3cret"),
            ),
            (
                None,
                Some((Some("orion"), Some("s3cret"))),
                Some(format!("orion:{port}")),
                Some("s3cret"),
            ),
            (
                Some("::1"),
                Some((Some("198.51.100.39"), Some("s3cret"))),
                Some(format!("[::1]:{port}")),
                Some("s3cret"),
            ),
        ];
        for (arg, top, addr, stored_password) in rows {
            let config = top.map(|(endpoint, password)| config_with_top(endpoint, password));
            assert_eq!(
                resolve_target(arg.map(str::to_string), config.as_ref()),
                TargetSpec {
                    addr,
                    stored_password: stored_password.map(str::to_string),
                },
                "arg {arg:?}, top {top:?}"
            );
        }
    }

    /// A `top { }` block carrying `entries` as `(key, value, line)` scalars — the shape
    /// [`parse_palette`] reads. The block's own keyword sits on line 1, so a key given
    /// line 0 (the "no line recorded" case) exercises the stamp's fallback.
    fn top_block(entries: &[(&str, &str, usize)]) -> TopSetting {
        use afkd_lang::{SettingsEntry, SettingsTree, SettingsValue};
        let entries = entries
            .iter()
            .map(|(key, value, line)| SettingsEntry {
                key: (*key).to_string(),
                line: *line,
                value: Some(SettingsValue::Scalar((*value).to_string())),
                block: None,
            })
            .collect();
        TopSetting {
            settings: SettingsTree::from_entries(entries),
            line: 1,
        }
    }

    /// The config path every stamp assertion below is written against.
    const CONF: &str = "/tmp/afkd.conf";

    #[test]
    fn parse_palette_per_color_setting() {
        // No block at all, an empty block, and a `top { }` that configures the endpoint but
        // says nothing about colour: all three are today's 16-colour render, silently.
        let empty = top_block(&[]);
        let endpoint_only = top_block(&[("endpoint", "198.51.100.39", 2)]);
        for top in [None, Some(&empty), Some(&endpoint_only)] {
            assert_eq!(
                parse_palette(top, Some(OsStr::new("truecolor")), Path::new(CONF)),
                (Palette::Ansi, None),
                "{top:?}"
            );
        }

        // The two explicit depths ignore `COLORTERM`; `auto` is the only word that reads it.
        for (word, colorterm, want) in [
            ("ansi", None, Palette::Ansi),
            ("ansi", Some("truecolor"), Palette::Ansi),
            ("truecolor", None, Palette::Rgb),
            ("truecolor", Some("256color"), Palette::Rgb),
            ("auto", Some("truecolor"), Palette::Rgb),
            ("auto", Some("24bit"), Palette::Rgb),
            ("auto", Some("xterm-256color"), Palette::Ansi),
            ("auto", Some(""), Palette::Ansi),
            ("auto", None, Palette::Ansi),
        ] {
            let top = top_block(&[("color", word, 4)]);
            assert_eq!(
                parse_palette(Some(&top), colorterm.map(OsStr::new), Path::new(CONF)),
                (want, None),
                "`color {word}` with COLORTERM={colorterm:?}"
            );
        }

        // A misspelling is one stamped line at the key's own line, quoting the word and
        // naming the three legal ones — and a fall back to today's render, not a refusal to
        // start: `top`'s config read is best-effort.
        let top = top_block(&[("endpoint", "198.51.100.39", 2), ("color", "truecolour", 4)]);
        let (depth, message) = parse_palette(Some(&top), None, Path::new(CONF));
        assert_eq!(depth, Palette::Ansi);
        let message = message.expect("a bad value is reported");
        assert!(message.starts_with("/tmp/afkd.conf:4: "), "{message}");
        for needle in ["`truecolour`", "`ansi`", "`truecolor`", "`auto`"] {
            assert!(message.contains(needle), "{needle}: {message}");
        }
        assert_eq!(message.lines().count(), 1, "exactly one line: {message}");
        // The near-misses the exact-match grammar refuses on purpose (afkd's own value
        // words are never case-folded).
        for word in ["Truecolor", "rgb"] {
            let top = top_block(&[("color", word, 4)]);
            let (depth, message) =
                parse_palette(Some(&top), Some(OsStr::new("truecolor")), Path::new(CONF));
            assert_eq!(depth, Palette::Ansi, "`color {word}` is not a depth");
            assert!(message.is_some_and(|m| m.contains(&format!("`{word}`"))));
        }

        // A bare `color` is a *different* fault from a misspelling, and keeps the words
        // `SettingsTree::scalar` already uses for it.
        let valueless = TopSetting {
            settings: afkd_lang::SettingsTree::from_entries(vec![afkd_lang::SettingsEntry {
                key: "color".into(),
                line: 7,
                value: None,
                block: None,
            }]),
            line: 1,
        };
        assert_eq!(
            parse_palette(Some(&valueless), None, Path::new(CONF)),
            (
                Palette::Ansi,
                Some("/tmp/afkd.conf:7: setting `color` expects a single value".into())
            )
        );

        // A key with no recorded line stamps the `top` keyword itself, so it always names
        // somewhere real (the `bind` rule).
        let lineless = top_block(&[("color", "truecolour", 0)]);
        let (_, message) = parse_palette(Some(&lineless), None, Path::new(CONF));
        assert!(message.is_some_and(|m| m.starts_with("/tmp/afkd.conf:1: ")));
    }

    /// The resolved address for a CLI arg, with no config in play.
    fn resolved(arg: &str) -> String {
        resolve_target(Some(arg.into()), None)
            .addr
            .expect("an arg is a TCP address")
    }

    #[test]
    fn the_bind_and_the_client_resolve_one_address_the_same_way() {
        // The daemon's `bind { listen … }` and the client's address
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
            let bound =
                crate::host::parse_tcp_endpoint(&bind, std::path::Path::new("/tmp/afkd.conf"))
                    .unwrap_or_else(|e| panic!("the bind side should accept `{addr}`: {e}"));
            assert_eq!(
                bound.listen.to_string(),
                resolved(addr),
                "the bind and the client disagree about `{addr}`"
            );
        }
    }

    #[test]
    fn attach_over_tcp_arms_keepalive_on_the_streaming_socket() {
        // The never-reconnecting side: the client blocks on `read` with no timeout after the
        // handshake, so a vanished daemon must be surfaced by keepalive. Prove the connection
        // it will block on carries SO_KEEPALIVE — over a real password-gated endpoint, so the
        // attach itself is the client↔server password path end to end.
        let dir = tempfile::tempdir().unwrap();
        let (sender, _rx) = afkd_engine::control::control_channel();
        let tcp = crate::host::TcpEndpoint {
            listen: "127.0.0.1:0".parse().unwrap(),
            auth: crate::host::AuthPolicy::Password(Arc::from("hunter2")),
        };
        let host = crate::host::SocketHost::start(
            &dir.path().join("sock"),
            sender,
            Arc::new(|| {}),
            &[seed_service()],
            Some(tcp),
            None,
            None,
        )
        .unwrap();
        let target = Target::Tcp {
            addr: host.tcp_addr().expect("the TCP endpoint bound").to_string(),
            password: Some("hunter2".into()),
        };
        let attached = attach(&target).expect("the right password attaches");
        let names: Vec<&str> = attached.services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["web"], "the seed came over TCP");
        let ControlStream::Tcp(stream) = attached.reader.get_ref() else {
            panic!("a TCP target yields a TCP stream");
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
            "the client armed SO_KEEPALIVE on the streaming TCP socket"
        );
        drop(host);
    }
}
