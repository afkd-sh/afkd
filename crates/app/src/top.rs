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
    Ack, Badge, CardModel, ConfirmVerb, Control, DashboardModel, HostLoad, LogLine, Notice,
    PendingConfirm, Refusal, ServiceEvent, Shell, Verb, ViewState,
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
                false,
                model.is_help_open(),
                model.is_filter_typing(),
                model.is_log_view(),
                model.is_info_view(),
                model.is_tree_view(),
                model.selected_queue().is_some(),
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
            .poll_control(
                TICK,
                model.is_confirming(),
                model.is_help_open(),
                model.is_filter_typing(),
                model.is_log_view(),
                model.is_info_view(),
                model.is_tree_view(),
                model.selected_queue().is_some(),
            )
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
/// `Changed`). The two variants carry the same fields, so the copy is written once for the
/// three folds that cross a whole card: a pool's `Spawned`, and a reload's `added` and
/// `changed`.
macro_rules! card_event {
    ($variant:ident, $svc:expr) => {{
        let svc: ServiceState = $svc;
        ServiceEvent::$variant {
            service: svc.name,
            trigger_label: svc.trigger_label,
            trigger_detail: svc.trigger_detail,
            trigger_fields: svc.trigger_fields,
            confined: svc.confined,
            group: svc.group,
            icon: svc.icon,
            description: svc.description,
            queue: svc.queue,
            queue_priority: svc.queue_priority,
            queue_parallelism: svc.queue_parallelism,
            is_poller: svc.is_poller,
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
        // A lane's parallelism moved — this dashboard's own `+`/`-`, another dashboard's, or
        // a reload putting the declared width back. The flash comes from *here* rather than
        // from the send (`ack_for` has no arm for the verb) for three reasons that are one
        // reason: the daemon's answer is the effective value, so a press at either bound still
        // flashes the number the lane actually holds — `0` reading as the pause it is — two
        // dashboards' footers agree, and the operator who did not press is told the lane
        // moved under them.
        Frame::Meta(Meta::QueueParallelism { queue, parallelism }) => {
            let now = Instant::now();
            model.flash(
                Notice::Lane {
                    queue: queue.clone(),
                    parallelism,
                },
                now,
            );
            model.apply(ServiceEvent::QueueParallelism { queue, parallelism }, now);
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
    // widths go through — a quit serves them per service, by its stop band, and answers one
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
    // The target is **absolute** — `current ± 1` off the parallelism the selected row is
    // showing — so two dashboards pressing `+` in the same second
    // converge instead of stacking two deltas. No bound is applied here and none is checked:
    // the daemon clamps into `0..=MAX_QUEUE_PARALLELISM` and broadcasts the width the lane
    // ends up holding, which is what flashes and what re-stamps every card on the lane. A row
    // whose daemon sent **no** parallelism at all (`None` — wire skew, or a husk with no live
    // slot) has no number on screen to step from, so it is read as the default lane of one:
    // `+` asks for 2 and `-` asks for 0, and the broadcast then corrects. No optimistic edge
    // either: the number on screen is the daemon's, always.
    if let Control::QueueWiden | Control::QueueNarrow = control {
        // Two selections name a lane, and the keys are the two spellings of one verb: a
        // **service** row on a lane (`+`/`-`), read first, and a **lane row** in the `Queues`
        // section (`h`/`l`), the fallback. Both read the width the row in front of the
        // operator is showing — a card's own, or the lane's `max` over its members — so the
        // absolute target is computed off the number on screen either way. Neither resolving
        // is refused, naming what the selection is instead.
        let lane = match model.selected_card() {
            Some(card) if !card.queue.is_empty() => {
                Ok((card.queue.clone(), card.queue_parallelism))
            }
            Some(card) => Err(Refusal::NotOnAQueue {
                service: card.name.clone(),
            }),
            None => match (model.selected_queue(), model.selected_group()) {
                (Some((lane, parallelism)), _) => Ok((lane.to_string(), parallelism)),
                (None, Some(_)) => Err(Refusal::GroupNotQueue),
                (None, None) => Err(Refusal::NothingSelected),
            },
        };
        let (queue, parallelism) = match lane {
            Ok(lane) => lane,
            Err(refusal) => return TopCommand::Refused(refusal),
        };
        let base = parallelism.unwrap_or(1);
        let parallelism = match control {
            Control::QueueWiden => base.saturating_add(1),
            _ => base.saturating_sub(1),
        };
        return TopCommand::Send(vec![(
            Command::QueueParallelism { queue, parallelism },
            None,
        )]);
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
        | Command::QueueParallelism { .. }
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
/// - the two lane verbs — `None`: their report is the daemon's `Meta::QueueParallelism`,
///   which carries the width the lane really holds after the clamp.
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
            // …and so does the lane's **live** width, which the daemon reads off its registry
            // at snapshot time: a client attaching after somebody's `+` seeds the runtime
            // number, and its own first `+` moves from that rather than from the declared one.
            card.queue_parallelism = svc.queue_parallelism;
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
    let civil = SystemWallClock::new().civil_now("");
    let started_tod =
        u32::from(civil.hour) * 3600 + u32::from(civil.minute) * 60 + u32::from(civil.second);
    model.set_started_tod(started_tod);
    // Back-date the header `up` anchor to the watched daemon's boot, reconstructed on the
    // client's OWN monotonic clock: `up_since = now − daemon_uptime`. The wire carried a
    // duration measured entirely on the daemon's clock, so the two machines' wall clocks are
    // never subtracted — a clock-skewed remote daemon still reads the true uptime. Re-derived
    // on every re-attach, so a reconnect jumps to the daemon's now-larger uptime, not 0. An
    // older daemon omits the field (`daemon_uptime_ms == 0`) → `up_since = now`, the header
    // falling back to the attach instant (today's degraded-but-not-broken behaviour).
    model.set_up_since(
        now.checked_sub(Duration::from_millis(daemon_uptime_ms))
            .unwrap_or(now),
    );
    // Stamp the daemon's wire version so the header names the daemon it watches, not the
    // client build rendering it — re-read on every re-attach (a self-updated daemon).
    model.set_version(daemon);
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

/// Map a wire [`Event`] to the afkd-tui [`ServiceEvent`] the model folds — the inverse
/// of [`afkd_tui::ChannelReporter`] (host side). The three timed variants convert ms →
/// [`Duration`]; usage passes through on `AgentFinished`. An unknown event decodes to
/// nothing (§3 skew rule) so a newer daemon's event never faults an older client.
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

    #[test]
    fn a_host_load_frame_folds_coalesced_and_never_forces_a_paint() {
        // The strip advances on the heartbeat and never buys a paint of its own. The
        // frame folds `Coalesced`, which is the one verdict that adds nothing to
        // `should_draw` outside the run view — and the run view does not draw the strip.
        // `log_visible = false` is load-bearing, not filler: a visible log pane paints every
        // iteration on its own strength, so the no-extra-paint claim is only observable with
        // that arm off.
        let mut model = model_with(vec![card("web", Badge::Idle)]);
        let sink_for = |_: &str| -> Arc<dyn LogSink> { unreachable!("a meta frame mints no sink") };
        let mut sinks: HashMap<String, Arc<dyn LogSink>> = HashMap::new();
        let repaint = apply_frame(
            Frame::Meta(Meta::HostLoad {
                cpu_pct: 38,
                mem_used: 10_415_140_044,
                mem_total: 16 * 1024 * 1024 * 1024,
                rx_bps: 1_258_291,
                tx_bps: 90_112,
            }),
            &mut model,
            &sink_for,
            &mut sinks,
        );
        assert_eq!(
            repaint,
            Repaint::Coalesced,
            "telemetry rides the heartbeat rather than forcing a paint"
        );
        assert!(
            !should_draw(false, repaint, false, false, false),
            "a load frame paints nothing between heartbeats"
        );
        assert!(
            should_draw(false, repaint, false, false, true),
            "…and the heartbeat one second later carries it onto the board"
        );
    }

    #[test]
    fn a_host_load_frame_folds_the_daemons_numbers_verbatim() {
        // The strip describes the **daemon's** host. The client samples nothing — it
        // folds the five numbers off the wire and renders those — so a frame carrying values
        // no machine running this test could produce (a 7.6 TB working set on an 8 TiB box
        // moving 3 GiB/s) must land on the model exactly as sent. A client that read its own
        // `/proc` could not pass this. `layout::tests::the_strip_renders_only_the_reading_it_was_given`
        // is the other half: those same numbers on the drawn strip.
        let mut model = model_with(vec![card("web", Badge::Idle)]);
        assert_eq!(model.host_load(), None, "nothing before the first frame");
        let sink_for = |_: &str| -> Arc<dyn LogSink> { unreachable!("a meta frame mints no sink") };
        let mut sinks: HashMap<String, Arc<dyn LogSink>> = HashMap::new();
        apply_frame(
            Frame::Meta(Meta::HostLoad {
                cpu_pct: 97,
                mem_used: 7_600_000_000_000,
                mem_total: 8 * 1024 * 1024 * 1024 * 1024,
                rx_bps: 3 * 1024 * 1024 * 1024,
                tx_bps: 0,
            }),
            &mut model,
            &sink_for,
            &mut sinks,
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
        // Stamped on the *client's* own monotonic clock at fold time — the layout ages the
        // reading against the render instant, and no wall clock crosses the wire.
        assert!(
            at.elapsed() < Duration::from_secs(5),
            "the reading is stamped when it lands"
        );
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
    fn badge_from_state_maps_every_label_and_defaults() {
        assert_eq!(badge_from_state("starting"), Badge::Starting);
        assert_eq!(badge_from_state("armed"), Badge::Idle);
        assert_eq!(badge_from_state("busy"), Badge::Busy);
        assert_eq!(badge_from_state("queued"), Badge::Queued);
        assert_eq!(badge_from_state("stopping"), Badge::Stopping);
        assert_eq!(badge_from_state("stopped"), Badge::Stopped);
        assert_eq!(badge_from_state("crashed"), Badge::Crashed);
        // An unknown label degrades to a live, waiting service.
        assert_eq!(badge_from_state("who-knows"), Badge::Idle);
    }

    #[test]
    fn event_to_service_event_is_the_inverse_of_the_reporter() {
        // Each wire event maps to the right `ServiceEvent`; the three timed variants
        // convert ms → Duration, and usage passes through on `AgentFinished`.
        assert_eq!(
            event_to_service_event(Event::ServiceArmed {
                service: "a".into()
            }),
            Some(ServiceEvent::Armed {
                service: "a".into()
            })
        );
        assert_eq!(
            event_to_service_event(Event::ServicePaused {
                service: "a".into(),
                paused: true
            }),
            Some(ServiceEvent::Paused {
                service: "a".into(),
                paused: true
            })
        );
        assert_eq!(
            event_to_service_event(Event::ServiceStopping {
                service: "a".into()
            }),
            Some(ServiceEvent::Draining {
                service: "a".into()
            })
        );
        assert_eq!(
            event_to_service_event(Event::ServiceQueued {
                service: "a".into(),
                queue: "ops::heavy".into()
            }),
            Some(ServiceEvent::Queued {
                service: "a".into(),
                queue: "ops::heavy".into()
            })
        );
        assert_eq!(
            event_to_service_event(Event::ServiceChecking {
                service: "a".into()
            }),
            Some(ServiceEvent::Checking {
                service: "a".into()
            })
        );
        assert_eq!(
            event_to_service_event(Event::ServiceCheckDone {
                service: "a".into()
            }),
            Some(ServiceEvent::CheckDone {
                service: "a".into()
            })
        );
        assert_eq!(
            event_to_service_event(Event::RunStarted {
                service: "a".into()
            }),
            Some(ServiceEvent::RunStarted {
                service: "a".into()
            })
        );
        assert_eq!(
            event_to_service_event(Event::StepEntered {
                service: "a".into(),
                breadcrumb: "in_worktree".into()
            }),
            Some(ServiceEvent::StepEntered {
                service: "a".into(),
                breadcrumb: "in_worktree".into()
            })
        );
        assert_eq!(
            event_to_service_event(Event::RunOk {
                service: "a".into(),
                elapsed_ms: 29
            }),
            Some(ServiceEvent::RunOk {
                service: "a".into(),
                elapsed: Duration::from_millis(29)
            })
        );
        assert_eq!(
            event_to_service_event(Event::RunFailed {
                service: "a".into(),
                reason: "boom".into(),
                elapsed_ms: 7
            }),
            Some(ServiceEvent::RunFailed {
                service: "a".into(),
                reason: "boom".into(),
                elapsed: Duration::from_millis(7)
            })
        );
        assert_eq!(
            event_to_service_event(Event::AgentFinished {
                service: "a".into(),
                turns: Some(3),
                tokens: Some(20_078),
                cost: Some(0.05)
            }),
            Some(ServiceEvent::AgentFinished {
                service: "a".into(),
                turns: Some(3),
                tokens: Some(20_078),
                cost: Some(0.05)
            })
        );
        assert_eq!(
            event_to_service_event(Event::ServiceError {
                service: "a".into(),
                reason: "board unreachable".into()
            }),
            Some(ServiceEvent::Errored {
                service: "a".into(),
                reason: "board unreachable".into()
            })
        );
        assert_eq!(
            event_to_service_event(Event::ServiceCrashed {
                service: "a".into(),
                reason: "on_start faulted".into(),
                poisoned: false,
            }),
            Some(ServiceEvent::Crashed {
                service: "a".into(),
                reason: "on_start faulted".into(),
                poisoned: false,
            })
        );
        // A poisoned force-abandon crosses the same event with `poisoned: true`, folding to a
        // poisoned `Crashed` (Decision 1).
        assert_eq!(
            event_to_service_event(Event::ServiceCrashed {
                service: "a".into(),
                reason: "force-stopped".into(),
                poisoned: true,
            }),
            Some(ServiceEvent::Crashed {
                service: "a".into(),
                reason: "force-stopped".into(),
                poisoned: true,
            })
        );
        // The live next-run re-anchor folds to nothing here — it is handled upstream in
        // `apply_frame` as a direct card-field stamp, not a state transition.
        assert_eq!(
            event_to_service_event(Event::ServiceNextRun {
                service: "a".into(),
                next_ms: Some(22_000),
            }),
            None
        );
        // An unknown event folds to nothing (the §3 skew rule).
        assert_eq!(event_to_service_event(Event::Unknown), None);
    }

    #[test]
    fn a_reload_meta_frame_flashes_in_the_footer() {
        // A bare `Meta::Reloaded` frame (no verdicts) lands in the flash with the daemon's
        // prose verbatim — the client is message-agnostic, so this covers every reload
        // outcome (no-op, change count, malformed fault) uniformly. The outcome picks only
        // the line's class: a `Failed` reload kept the previous config, so it is a refusal
        // behind the `✕`; an applied one, and an older daemon's `Unknown`, are plain reports.
        let mut model = model_with(vec![card("web", Badge::Idle)]);
        let sink_for = |_: &str| -> Arc<dyn LogSink> { unreachable!("a meta frame mints no sink") };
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
                &sink_for,
                &mut sinks,
            );
            assert_eq!(model.flash_message(now), Some(line), "{outcome:?}");
        }
    }

    #[test]
    fn a_pool_mint_carries_the_lane_and_its_level() {
        // The third metadata seam (ADR-0047): an `instances auto` pool mints a copy the
        // config never named, and `Meta::Spawned` gives it the same **full** seed a reload-added
        // service gets. The lane and the level ride it together — a minted copy contends on
        // its base's lane at its base's level, so an operator asking "why is .1 waiting?" reads
        // the same pair the base's card shows. A namespaced base, so the `::` and the `.1`
        // suffix both survive the fold.
        let mut model = model_with(vec![card("媒体::ingest", Badge::Idle)]);
        let sink_for = |_: &str| -> Arc<dyn LogSink> { unreachable!("a meta frame mints no sink") };
        let mut sinks: HashMap<String, Arc<dyn LogSink>> = HashMap::new();
        apply_frame(
            Frame::Meta(Meta::Spawned {
                service: Box::new(ServiceState {
                    name: "媒体::ingest.1".into(),
                    group: "媒体".into(),
                    icon: "🈶".into(),
                    queue: "媒体::重いキュー".into(),
                    queue_priority: "low".into(),
                    queue_parallelism: Some(2),
                    ..uptime_seed_service()
                }),
                order: vec!["媒体::ingest".into(), "媒体::ingest.1".into()],
            }),
            &mut model,
            &sink_for,
            &mut sinks,
        );
        let minted = model
            .cards
            .iter()
            .find(|c| c.name == "媒体::ingest.1")
            .expect("the mint became a card");
        assert_eq!(
            minted.queue, "媒体::重いキュー",
            "the minted copy's lane crossed the Spawned seam verbatim"
        );
        assert_eq!(
            minted.queue_priority, "low",
            "…and the level it waits at on that lane, so the info view names the pair"
        );
        assert_eq!(
            minted.queue_parallelism,
            Some(2),
            "…and the lane's live width, so the copy's `+` moves from the same number its \
             base is showing rather than from a bare lane"
        );
    }

    fn lane_board(parallelism: Option<u32>) -> DashboardModel {
        let mut model = model_with(
            ["媒体::encode", "媒体::thumbs", "媒体::render", "solo"]
                .map(|n| card(n, Badge::Idle))
                .to_vec(),
        );
        for c in model.cards.iter_mut().filter(|c| c.name != "solo") {
            c.queue = "ops::媒体-gpu".to_string();
            c.queue_priority = "normal".to_string();
            c.queue_parallelism = parallelism;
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

    #[test]
    fn the_lane_keys_send_an_absolute_target_off_whichever_member_is_selected() {
        // The parallelism is the **lane's**, so the same absolute target
        // comes off any of its members — the key does not care which card the cursor is on,
        // only which lane it names. And the target is absolute, not a delta: two dashboards
        // pressing `+` in the same second converge on one value instead of stacking.
        let mut model = lane_board(Some(2));
        for member in ["媒体::encode", "媒体::thumbs", "媒体::render"] {
            select_row(&mut model, member);
            assert_eq!(
                top_command(&Control::QueueWiden, &model).sent(),
                vec![(
                    Command::QueueParallelism {
                        queue: "ops::媒体-gpu".into(),
                        parallelism: 3,
                    },
                    None
                )],
                "`+` on {member}"
            );
            assert_eq!(
                top_command(&Control::QueueNarrow, &model).sent(),
                vec![(
                    Command::QueueParallelism {
                        queue: "ops::媒体-gpu".into(),
                        parallelism: 1,
                    },
                    None
                )],
                "`-` on {member}"
            );
        }

        // The client owns **no** bound. A card already at 1 still writes a
        // `-` — it does not self-gate on a floor it might be wrong about — and the daemon
        // clamps and answers. A card showing nothing (`None`: skew, or a husk) has no number
        // to step from and is read as the default lane of one, so `+` asks for 2 and `-` for
        // 0; a card showing `Some(0)` **does** have a number, so it steps off the zero.
        for (showing, widen, narrow) in [(Some(1), 2u32, 0u32), (Some(0), 1, 0), (None, 2, 0)] {
            let mut model = lane_board(showing);
            select_row(&mut model, "媒体::encode");
            for (control, want) in [(Control::QueueWiden, widen), (Control::QueueNarrow, narrow)] {
                let sent = top_command(&control, &model).sent();
                assert_eq!(
                    sent,
                    vec![(
                        Command::QueueParallelism {
                            queue: "ops::媒体-gpu".into(),
                            parallelism: want,
                        },
                        None
                    )],
                    "showing {showing:?}, {control:?} still writes a frame"
                );
            }
        }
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
    fn the_lane_verbs_resolve_the_lane_row_under_the_cursor_when_no_card_names_one() {
        // The `Queues` row's half of the two lane verbs: with the cursor on a lane row —
        // where `selected_card()` is `None`, so the card path cannot resolve — `h`/`l` (the
        // same two controls `+`/`-` emit) compute their **absolute** target from the width the
        // lane row itself shows, exactly as the card path computes its own from the card's.
        let mut model = lane_board(Some(2));
        select_lane(&mut model, "ops::媒体-gpu");
        assert!(
            model.selected_card().is_none(),
            "a lane row is not a card, so only the fallback can resolve it"
        );
        for (control, want) in [(Control::QueueWiden, 3), (Control::QueueNarrow, 1)] {
            assert_eq!(
                top_command(&control, &model).sent(),
                vec![(
                    Command::QueueParallelism {
                        queue: "ops::媒体-gpu".into(),
                        parallelism: want,
                    },
                    None
                )],
                "{control:?} on the lane row"
            );
        }

        // No client-side bound here either: a lane showing 1 still writes a `-` of 0, a lane
        // showing nothing (`None`, the daemon sent none) is read as the default lane of one,
        // and a lane showing `0` steps off that zero. The daemon clamps into `0..=32` and
        // broadcasts the width the lane ends up holding.
        for (showing, widen, narrow) in [(Some(1), 2u32, 0u32), (Some(0), 1, 0), (None, 2, 0)] {
            let mut model = lane_board(showing);
            select_lane(&mut model, "ops::媒体-gpu");
            for (control, want) in [(Control::QueueWiden, widen), (Control::QueueNarrow, narrow)] {
                assert_eq!(
                    top_command(&control, &model).sent(),
                    vec![(
                        Command::QueueParallelism {
                            queue: "ops::媒体-gpu".into(),
                            parallelism: want,
                        },
                        None
                    )],
                    "showing {showing:?}, {control:?} on the lane row"
                );
            }
        }

        // The card path is untouched: on a **service** row the same two controls resolve the
        // selected card's lane, and the fallback is not consulted.
        let mut model = lane_board(Some(2));
        select_row(&mut model, "媒体::thumbs");
        assert!(model.selected_queue().is_none(), "not on a lane row");
        assert_eq!(
            top_command(&Control::QueueWiden, &model).sent(),
            vec![(
                Command::QueueParallelism {
                    queue: "ops::媒体-gpu".into(),
                    parallelism: 3,
                },
                None
            )]
        );
    }

    #[test]
    fn no_operator_verb_reaches_the_wire_from_a_lane_row() {
        // A lane row names no card and no set of services, so every
        // operator verb is refused — nothing on the wire, no optimistic edge, no fan-out
        // confirm modal (the sharp one: it would otherwise be the one way a key on a non-card
        // row could still act) — and the footer says the row is a queue, by name.
        let mut model = lane_board(Some(2));
        select_lane(&mut model, "ops::媒体-gpu");
        for control in [
            Control::StartSelected,
            Control::StopSelected,
            Control::RunSelected,
            Control::RestartSelected,
        ] {
            assert_eq!(
                top_command(&control, &model),
                TopCommand::Refused(Refusal::LaneNotService {
                    lane: "ops::媒体-gpu".into()
                }),
                "{control:?} resolves to nothing on a lane row"
            );
            assert_eq!(
                fanout_confirm(&control, &model),
                None,
                "{control:?} opens no confirm modal on a lane row"
            );
            let now = Instant::now();
            let (_, recorded) = dispatch_at(control.clone(), &mut model, now);
            assert!(recorded.is_empty(), "{control:?} wrote nothing");
            assert!(model.pending_confirm().is_none(), "{control:?}: no modal");
            assert_eq!(
                model.flash_message(now).as_deref(),
                Some("✕ ops::媒体-gpu is a queue, not a service"),
                "{control:?}: the refusal names the lane"
            );
        }
    }

    #[test]
    fn a_lane_row_press_moves_the_lane_row_and_every_member_on_the_broadcast() {
        // End-to-end through the dispatch seam, as the operator sees it: press on the lane
        // row, the daemon answers with its effective value, and the one fold moves the row the
        // cursor is on **and** every service on the lane — the row is derived from those
        // cards, so the two can never disagree. The next press then starts from the new value.
        let mut model = lane_board(Some(2));
        select_lane(&mut model, "ops::媒体-gpu");
        let now = Instant::now();
        let (_, recorded) = dispatch_at(Control::QueueWiden, &mut model, now);
        assert_eq!(
            recorded,
            vec![Command::QueueParallelism {
                queue: "ops::媒体-gpu".into(),
                parallelism: 3,
            }]
        );
        // Nothing moved yet — the number on screen is the daemon's, always.
        assert_eq!(model.selected_queue(), Some(("ops::媒体-gpu", Some(2))));
        model.apply(
            ServiceEvent::QueueParallelism {
                queue: "ops::媒体-gpu".into(),
                parallelism: 3,
            },
            now,
        );
        assert_eq!(model.selected_queue(), Some(("ops::媒体-gpu", Some(3))));
        for card in model.cards.iter().filter(|c| !c.queue.is_empty()) {
            assert_eq!(card.queue_parallelism, Some(3), "{} moved too", card.name);
        }
        // …and the next press computes from it.
        assert_eq!(
            top_command(&Control::QueueWiden, &model).sent(),
            vec![(
                Command::QueueParallelism {
                    queue: "ops::媒体-gpu".into(),
                    parallelism: 4,
                },
                None
            )]
        );
    }

    #[test]
    fn a_selection_that_names_no_lane_sends_nothing() {
        // The footer dims both cells for a lane-less selection, and the
        // dispatch agrees — a refused key writes nothing, mints no optimistic edge and opens
        // no confirm modal (the lane keys never fan out over a group's members, so a header
        // has no blast radius to state); the footer says what the selection is instead.
        let mut model = lane_board(Some(2));
        for (what, name) in [("a lane-less service", "solo")] {
            select_row(&mut model, name);
            for control in [Control::QueueWiden, Control::QueueNarrow] {
                assert_eq!(
                    top_command(&control, &model),
                    TopCommand::Refused(Refusal::NotOnAQueue {
                        service: name.into()
                    }),
                    "{what}: {control:?} resolves to nothing"
                );
            }
        }

        // …and on a **group header**, which is not a card at all: `selected_targets` would
        // fan out over its members, but the lane keys deliberately read `selected_card()`.
        let mut grouped = grouped_model(
            ["媒体::encode", "媒体::thumbs"]
                .map(|n| {
                    let mut c = card(n, Badge::Idle);
                    c.queue = "ops::媒体-gpu".to_string();
                    c.queue_parallelism = Some(2);
                    c
                })
                .to_vec(),
        );
        assert!(
            grouped.selected_card().is_none(),
            "the fixture's cursor is on the group header"
        );
        for control in [Control::QueueWiden, Control::QueueNarrow] {
            assert_eq!(
                top_command(&control, &grouped),
                TopCommand::Refused(Refusal::GroupNotQueue)
            );
            let now = Instant::now();
            let (_, recorded) = dispatch_at(control.clone(), &mut grouped, now);
            assert!(recorded.is_empty(), "{control:?} wrote nothing");
            assert!(
                grouped.pending_confirm().is_none(),
                "{control:?} raised no confirm modal"
            );
            assert_eq!(
                grouped.flash_message(now).as_deref(),
                Some("✕ A group is not a queue"),
                "{control:?} says why"
            );
        }
    }

    #[test]
    fn the_lane_frame_flashes_and_moves_every_card_and_the_next_press_starts_from_it() {
        // The footer line comes from the **daemon's**
        // broadcast, never from the send — so a bound no-op still flashes, two dashboards
        // agree, and the operator who did not press is told the lane moved. The same frame
        // re-stamps every card on the lane, so the receiving dashboard's next `+` moves from
        // the new value rather than from the stale one it was showing.
        let mut model = lane_board(Some(1));
        let sink_for = |_: &str| -> Arc<dyn LogSink> { unreachable!("a meta frame mints no sink") };
        let mut sinks: HashMap<String, Arc<dyn LogSink>> = HashMap::new();
        let now = Instant::now();

        let repaint = apply_frame(
            Frame::Meta(Meta::QueueParallelism {
                queue: "ops::媒体-gpu".into(),
                parallelism: 3,
            }),
            &mut model,
            &sink_for,
            &mut sinks,
        );
        assert_eq!(repaint, Repaint::Now);
        assert_eq!(
            model.flash_message(now).as_deref(),
            Some("Queue ops::媒体-gpu · parallelism set to 3"),
            "the footer names the lane and the width it now holds"
        );
        for member in ["媒体::encode", "媒体::thumbs", "媒体::render"] {
            assert_eq!(
                model
                    .cards
                    .iter()
                    .find(|c| c.name == member)
                    .map(|c| c.queue_parallelism),
                Some(Some(3)),
                "{member} moved with its lane"
            );
        }
        assert_eq!(
            model
                .cards
                .iter()
                .find(|c| c.name == "solo")
                .map(|c| c.queue_parallelism),
            Some(None),
            "the lane-less card is untouched"
        );

        // The receiving dashboard's next press starts from 3, not from the 1 it was showing.
        select_row(&mut model, "媒体::render");
        assert_eq!(
            top_command(&Control::QueueWiden, &model).sent(),
            vec![(
                Command::QueueParallelism {
                    queue: "ops::媒体-gpu".into(),
                    parallelism: 4,
                },
                None
            )],
        );
    }

    #[test]
    fn pressing_a_lane_key_mints_no_optimistic_edge_and_acks_only_on_the_broadcast() {
        // The other half of "the number on screen is the daemon's": the dispatch that writes
        // the frame folds **no** local edge and raises **no** flash of its own. A client that
        // guessed would disagree with a second dashboard the instant the daemon clamped, and
        // a bound no-op would then flash a value the lane never took.
        let mut model = lane_board(Some(2));
        select_row(&mut model, "媒体::encode");
        let now = Instant::now();
        let (dispatched, recorded) = dispatch_at(Control::QueueWiden, &mut model, now);
        assert!(dispatched.redraw, "the write is worth a repaint");
        assert_eq!(
            recorded,
            vec![Command::QueueParallelism {
                queue: "ops::媒体-gpu".into(),
                parallelism: 3,
            }]
        );
        assert_eq!(
            model.flash_message(now),
            None,
            "the send acknowledges nothing — the daemon's broadcast does"
        );
        assert!(
            model
                .cards
                .iter()
                .all(|c| c.queue_parallelism == Some(2) || c.queue_parallelism.is_none()),
            "no card guessed the new width: {:?}",
            model
                .cards
                .iter()
                .map(|c| (c.name.clone(), c.queue_parallelism))
                .collect::<Vec<_>>()
        );

        // …and a drain sends it all the same: a quit serves a lane width, since a lane whose
        // services' stop band has not been reached still runs work (ADR-0026, 2026-10-07).
        model.begin_quitting(now);
        assert_eq!(
            top_command(&Control::QueueWiden, &model).sent(),
            vec![(
                Command::QueueParallelism {
                    queue: "ops::媒体-gpu".into(),
                    parallelism: 3,
                },
                None
            )],
        );
    }

    #[test]
    fn a_reload_result_renders_added_changed_orphaned_and_adopted_verdicts() {
        // An applied `Meta::Reloaded` folds its per-service verdicts (ADR-0028 across the
        // ADR-0060 split): an added service becomes a card carrying its full trigger label +
        // sandbox flag (not a husk), a changed service has its existing card's metadata
        // overwritten in place (a regroup moves the row), an orphaned name lights `!`, a
        // re-adopted name clears it.
        let mut web = card("web", Badge::Idle);
        web.group = "old".into();
        // A stale boot-seed lane, so the `Changed` fold has something to overwrite: a lane
        // edit must repaint an already-attached client's `Queue` row, not freeze it. Its
        // **level** is stale for the same reason — a priority-only edit moves nothing else,
        // so the row's parenthetical is the whole visible change.
        web.queue = "old::lane".into();
        web.queue_priority = "low".into();
        let mut model = model_with(vec![
            web,
            card("gone", Badge::Idle),
            card("ghost", Badge::Idle),
        ]);
        let sink_for = |_: &str| -> Arc<dyn LogSink> { unreachable!("a meta frame mints no sink") };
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
                    trigger_fields: Vec::new(),
                    confined: true,
                    busy_ms: 0,
                    group: "fresh.conf".into(),
                    icon: "📁".into(),
                    description: String::new(),
                    queue: "fresh::lane".into(),
                    queue_priority: "normal".into(),
                    queue_parallelism: None,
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
                    name: "web".into(),
                    state: "armed".into(),
                    trigger_label: "interval 45m".into(),
                    trigger_detail: "interval · every 45m".into(),
                    trigger_fields: Vec::new(),
                    confined: true,
                    busy_ms: 0,
                    group: "new".into(),
                    icon: "🎯".into(),
                    description: String::new(),
                    queue: "ops::heavy".into(),
                    queue_priority: "high".into(),
                    queue_parallelism: None,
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
                orphaned: vec!["gone".into()],
                adopted: Vec::new(),
                dropped: vec!["ghost".into()],
                stale: Vec::new(),
                order: Vec::new(),
                warnings: Vec::new(),
            }),
            &mut model,
            &sink_for,
            &mut sinks,
        );
        assert_eq!(
            model.flash_message(now).as_deref(),
            Some("Config reloaded · 2 changed")
        );
        // The added service is a full card, not a blank husk.
        let fresh = model
            .cards
            .iter()
            .find(|c| c.name == "fresh")
            .expect("added card");
        assert_eq!(fresh.trigger_label, "interval 1h");
        assert_eq!(fresh.trigger_detail, "interval · every 1h");
        assert!(fresh.confined, "the sandbox flag crossed");
        // The added service's group/icon crossed the `Added` seam — it renders under
        // its declared group (never hoisted to the top level, ADR-0066 amendment) without a
        // client restart, and its icon paints in place.
        assert_eq!(
            fresh.group, "fresh.conf",
            "the added service lands under its declared group"
        );
        assert_eq!(fresh.icon, "📁", "the added service's icon crossed");
        // …as did its `queue` lane — a *distinct* one from the changed service's below, so a
        // copy-paste between the two `Meta::Reloaded` loops fails here rather than passing.
        assert_eq!(
            fresh.queue, "fresh::lane",
            "the added service's queue lane crossed the Added seam"
        );
        assert_eq!(
            fresh.queue_priority, "normal",
            "…with the level it waits at — also distinct from the changed service's below"
        );
        // The changed service's card metadata was overwritten in place: the regroup moved
        // it to `new` and its fresh trigger label/detail + sandbox flag landed.
        let web = model
            .cards
            .iter()
            .find(|c| c.name == "web")
            .expect("changed card survives");
        assert_eq!(
            web.group, "new",
            "the changed service moved to its new group"
        );
        assert_eq!(
            web.icon, "🎯",
            "the recoloured icon crossed the Changed seam"
        );
        assert_eq!(
            web.queue, "ops::heavy",
            "the lane move crossed the Changed seam, overwriting the stale boot-seed lane"
        );
        assert_eq!(
            web.queue_priority, "high",
            "the new level overwrote the stale boot-seed one in place — an already-attached \
             client re-renders the `Queue` row without a reconnect"
        );
        assert_eq!(web.trigger_label, "interval 45m");
        assert_eq!(web.trigger_detail, "interval · every 45m");
        assert!(web.confined, "the fresh sandbox flag crossed");
        // The removed-but-running service lit the orphan sigil.
        let gone = model
            .cards
            .iter()
            .find(|c| c.name == "gone")
            .expect("orphan card");
        assert!(gone.orphan, "the orphaned service is flagged");
        // The removed-and-not-running service had its card pulled entirely.
        assert!(
            !model.cards.iter().any(|c| c.name == "ghost"),
            "the dropped service's card is gone from the dashboard"
        );

        // A later reload re-adopts it: the orphan flag clears.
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
            &sink_for,
            &mut sinks,
        );
        let gone = model
            .cards
            .iter()
            .find(|c| c.name == "gone")
            .expect("re-adopted card");
        assert!(
            !gone.orphan,
            "the re-adopted service clears the orphan flag"
        );
    }

    #[test]
    fn a_dropped_meta_frame_pulls_the_card() {
        // The client half of the stop-edge drop: an orphan that stopped is neither configured
        // nor running, so the daemon pulls its card out of band from any reload. One name at a
        // time, the same fold a reload's `dropped` verdict takes. The fixture is the shape the
        // report was filed against — namespaced names, one of them sharing the target's leaf
        // segment and one its prefix — so a fold that matched on anything but the whole name
        // would take a neighbour with it.
        let mut model = model_with(vec![
            card("older::chore", Badge::Stopped),
            card("older::chore_backup", Badge::Idle),
            card("gamlaste::rutin", Badge::Idle),
        ]);
        let sink_for = |_: &str| -> Arc<dyn LogSink> { unreachable!("a meta frame mints no sink") };
        let mut sinks: HashMap<String, Arc<dyn LogSink>> = HashMap::new();
        assert_eq!(
            apply_frame(
                Frame::Meta(Meta::Dropped {
                    service: "older::chore".into(),
                }),
                &mut model,
                &sink_for,
                &mut sinks,
            ),
            Repaint::Now,
            "a card leaving the dashboard is a lifecycle edge, not telemetry"
        );
        assert_eq!(
            model
                .cards
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            vec!["older::chore_backup", "gamlaste::rutin"],
            "exactly the named card is pulled"
        );
        assert_eq!(
            model.flash_message(Instant::now()),
            None,
            "the operator pressed the key; their own stop needs no footer message"
        );

        // A name the client does not know is inert — the §8 unknown-service rule, and what
        // makes a drop racing a reconnect harmless.
        assert_eq!(
            apply_frame(
                Frame::Meta(Meta::Dropped {
                    service: "older::chore".into(),
                }),
                &mut model,
                &sink_for,
                &mut sinks,
            ),
            Repaint::Now,
        );
        assert_eq!(model.cards.len(), 2, "a repeated drop removes nothing more");
    }

    #[test]
    fn a_reload_result_lights_the_stale_sigil_and_a_rearm_clears_it() {
        // ADR-0028 restored: a changed-but-running service rides the `Meta::Reloaded { stale }`
        // verdict → the 🕸️ marker, without its badge being disturbed (a cold reload never
        // bounces it). The operator's `r` re-arms and adopts the staged recipe, whose `armed`
        // event clears the sigil.
        let mut model = model_with(vec![card("web", Badge::Idle)]);
        let sink_for = |_: &str| -> Arc<dyn LogSink> { unreachable!("a meta frame mints no sink") };
        let mut sinks: HashMap<String, Arc<dyn LogSink>> = HashMap::new();
        apply_frame(
            Frame::Meta(Meta::Reloaded {
                message: "config reloaded: 1 changed".into(),
                outcome: ReloadOutcome::Applied,
                added: Vec::new(),
                changed: Vec::new(),
                orphaned: Vec::new(),
                adopted: Vec::new(),
                dropped: Vec::new(),
                stale: vec!["web".into()],
                order: Vec::new(),
                warnings: Vec::new(),
            }),
            &mut model,
            &sink_for,
            &mut sinks,
        );
        let web = model.cards.iter().find(|c| c.name == "web").expect("card");
        assert!(web.stale, "the stale verdict lit the 🕸️ marker");
        assert_eq!(web.badge, Badge::Idle, "the running badge is untouched");

        // The re-arm (Event::ServiceArmed → ServiceEvent::Armed) adopts the staged recipe and
        // clears the sigil.
        apply_frame(
            Frame::Event(Event::ServiceArmed {
                service: "web".into(),
            }),
            &mut model,
            &sink_for,
            &mut sinks,
        );
        let web = model.cards.iter().find(|c| c.name == "web").expect("card");
        assert!(!web.stale, "the re-arm cleared the stale sigil");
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
            // `Meta::QueueParallelism` arm, which is the only thing that can move a lane's
            // width on this client.
            | ServiceEvent::QueueParallelism { .. } => {}
        }
    }

    #[test]
    fn an_unknown_meta_frame_is_ignored() {
        // A future daemon's `Meta::Unknown` (the §3 skew catch-all) folds to nothing —
        // no flash, no panic.
        let mut model = model_with(vec![card("web", Badge::Idle)]);
        let sink_for = |_: &str| -> Arc<dyn LogSink> { unreachable!("a meta frame mints no sink") };
        let mut sinks: HashMap<String, Arc<dyn LogSink>> = HashMap::new();
        apply_frame(
            Frame::Meta(Meta::Unknown),
            &mut model,
            &sink_for,
            &mut sinks,
        );
        assert_eq!(model.flash_message(Instant::now()), None);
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

    #[test]
    fn trace_to_engine_maps_the_wire_event() {
        // The proto→engine map (the inverse of `host::trace_event_to_wire`): the service is
        // peeled off, the event's fields carry across, and `OutSize`'s struct variant becomes
        // the engine newtype.
        let (service, event) = trace_to_engine(Trace {
            service: "web".into(),
            event: TraceEvent::Closed {
                id: 2,
                status: NodeStatus::Failed,
                elapsed_ms: 9,
                out: Some(OutSize::Lines { n: 3 }),
                cost: Some(0.1),
                turns: Some(1),
                tokens: Some(50),
            },
        });
        assert_eq!(service, "web");
        assert_eq!(
            event,
            EngineTraceEvent::Closed {
                id: 2,
                status: EngineNodeStatus::Failed,
                elapsed_ms: 9,
                out: Some(EngineOutSize::Lines(3)),
                cost: Some(0.1),
                turns: Some(1),
                tokens: Some(50),
            }
        );
        // An unknown op (a newer daemon) degrades to a no-op close of id 0, which the fold
        // ignores (its ids start at 1) — never a fault.
        let (_, unknown) = trace_to_engine(Trace {
            service: "web".into(),
            event: TraceEvent::Unknown,
        });
        assert!(matches!(unknown, EngineTraceEvent::Closed { id: 0, .. }));
        // A `Relabeled` (a running `times` loop's pass counter) carries across intact.
        let (_, relabeled) = trace_to_engine(Trace {
            service: "web".into(),
            event: TraceEvent::Relabeled {
                id: 2,
                label: "times 2/3".into(),
            },
        });
        assert_eq!(
            relabeled,
            EngineTraceEvent::Relabeled {
                id: 2,
                label: "times 2/3".into(),
            }
        );
    }

    #[test]
    fn apply_frame_folds_a_trace_into_the_service_tree() {
        // A `Frame::Trace` routes into `apply_trace`, growing the named service's run tree;
        // an unknown service is ignored (no panic, no card), mirroring the log fold.
        let mut model = model_with(vec![card("web", Badge::Idle)]);
        let sink_for =
            |_: &str| -> Arc<dyn LogSink> { unreachable!("a trace frame mints no sink") };
        let mut sinks: HashMap<String, Arc<dyn LogSink>> = HashMap::new();
        let open_root = |service: &str| {
            Frame::Trace(Trace {
                service: service.into(),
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
            })
        };
        apply_frame(open_root("web"), &mut model, &sink_for, &mut sinks);
        let web = model
            .cards
            .iter()
            .find(|c| c.name == "web")
            .expect("web card");
        assert_eq!(web.trace.roots(), &[1]);
        assert_eq!(web.trace.len(), 1);
        // A trace for a service we were not seeded with is dropped silently.
        apply_frame(open_root("ghost"), &mut model, &sink_for, &mut sinks);
        assert_eq!(
            model.cards.len(),
            1,
            "an unknown-service trace mints no card"
        );
    }

    #[test]
    fn service_next_run_frame_re_stamps_the_countdown() {
        // A live `service_next_run` frame re-anchors the card's
        // `next_run_at` to `now + next_ms` — the between-snapshots twin of the snapshot seed.
        // Start from an Idle card whose deadline has decayed to a frozen near-`now` value (the
        // bug: a one-time snapshot stamp stuck at `~0s`), then fold a fresh ~22s frame and
        // assert the countdown re-armed. A `None` frame clears it; a transition off Idle
        // (a run begins) drops it too, so a busy card shows no `Next`.
        let mut model = model_with(vec![card("web", Badge::Idle)]);
        let sink_for =
            |_: &str| -> Arc<dyn LogSink> { unreachable!("a next-run frame mints no sink") };
        let mut sinks: HashMap<String, Arc<dyn LogSink>> = HashMap::new();
        let web = |m: &DashboardModel| m.cards.iter().find(|c| c.name == "web").unwrap().clone();

        // Prime the frozen residual, then push a fresh ~22s re-anchor.
        model.stamp_next_run("web", Some(Instant::now()));
        let before = Instant::now();
        apply_frame(
            Frame::Event(Event::ServiceNextRun {
                service: "web".into(),
                next_ms: Some(22_000),
            }),
            &mut model,
            &sink_for,
            &mut sinks,
        );
        let after = Instant::now();
        let deadline = web(&model)
            .next_run_at
            .expect("the frame re-armed the deadline");
        assert!(
            deadline >= before + Duration::from_secs(22)
                && deadline <= after + Duration::from_secs(22),
            "the deadline re-anchored to ~now + 22s"
        );

        // A `None` frame clears the deadline (the service disarmed).
        apply_frame(
            Frame::Event(Event::ServiceNextRun {
                service: "web".into(),
                next_ms: None,
            }),
            &mut model,
            &sink_for,
            &mut sinks,
        );
        assert_eq!(
            web(&model).next_run_at,
            None,
            "a None frame clears the deadline"
        );

        // A re-stamp followed by a transition off Idle drops the deadline again — the
        // busy card paints no `Next` (the `enter()` clear + the `next_cell` Idle gate hold).
        apply_frame(
            Frame::Event(Event::ServiceNextRun {
                service: "web".into(),
                next_ms: Some(22_000),
            }),
            &mut model,
            &sink_for,
            &mut sinks,
        );
        assert!(web(&model).next_run_at.is_some());
        apply_frame(
            Frame::Event(Event::RunStarted {
                service: "web".into(),
            }),
            &mut model,
            &sink_for,
            &mut sinks,
        );
        assert_eq!(web(&model).badge, Badge::Busy);
        assert_eq!(
            web(&model).next_run_at,
            None,
            "a run (Idle→Busy) clears the re-stamped deadline"
        );
    }

    /// One 100 ms window of a *busy* service's wire traffic: the frames a long-running run
    /// actually streams — a deep trace node with a wide-glyph label, a unicode breadcrumb, a
    /// long captured log line, and the countdown re-anchor a poller re-reports each beat.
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
        let mut model = model_with(vec![card("デプロイ", Badge::Busy)]);
        let logged: Arc<RecordingSink> = RecordingSink::shared();
        let recorder = Arc::clone(&logged);
        let sink_for =
            move |_: &str| -> Arc<dyn LogSink> { Arc::clone(&recorder) as Arc<dyn LogSink> };
        let mut sinks: HashMap<String, Arc<dyn LogSink>> = HashMap::new();
        let mut fold = |frame: Frame, model: &mut DashboardModel| {
            apply_frame(frame, model, &sink_for, &mut sinks)
        };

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
        let svc = |m: &DashboardModel| {
            m.cards
                .iter()
                .find(|c| c.name == "デプロイ")
                .unwrap()
                .clone()
        };
        assert_eq!(svc(&model).trace.len(), 1, "the trace still folded");
        assert_eq!(
            svc(&model).breadcrumb,
            "build › test › 単体テスト › cargo test --workspace",
            "the breadcrumb still folded"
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
    }

    #[test]
    fn a_clearing_next_run_paints_the_overview_now() {
        // The woken poll loop blanks the countdown before it polls, and that clear is the
        // visible half of an operator `[t]` on a poller — so `apply_frame` must call it `Now`,
        // not hold it to the 1 Hz heartbeat the way it holds a live re-anchor. Asserted on
        // both polarities over the same seeded card, then carried through `should_draw` with
        // the overview focused (not the run view, no log pane, no keypress, no heartbeat) —
        // the exact combination that produced the ≈1 s the card was filed for.
        let mut model = model_with(vec![card("デプロイ", Badge::Idle)]);
        let sink_for =
            |_: &str| -> Arc<dyn LogSink> { unreachable!("a next-run frame mints no sink") };
        let mut sinks: HashMap<String, Arc<dyn LogSink>> = HashMap::new();
        let mut fold = |next_ms| {
            apply_frame(
                Frame::Event(Event::ServiceNextRun {
                    service: "デプロイ".into(),
                    next_ms,
                }),
                &mut model,
                &sink_for,
                &mut sinks,
            )
        };

        assert_eq!(
            fold(Some(22_000)),
            Repaint::Coalesced,
            "a live re-anchor is the per-beat stamp the coalescing throttles"
        );
        assert!(
            !should_draw(false, Repaint::Coalesced, false, false, false),
            "…so the overview leaves it to the heartbeat"
        );
        assert_eq!(
            fold(None),
            Repaint::Now,
            "the clear is a state change the operator must see"
        );
        assert!(
            should_draw(false, Repaint::Now, false, false, false),
            "…so the blanked `Next` paints on the frame that cleared it"
        );
    }

    #[test]
    fn overview_coalesces_streamed_frames_to_the_heartbeat() {
        // With the overview focused and a service streaming, ten consecutive 100 ms
        // windows that each caught a full burst draw **zero** times — the repaint waits for
        // the heartbeat, which then draws once. ~1 Hz, not ~10 Hz.
        let mut model = model_with(vec![card("デプロイ", Badge::Busy)]);
        let mut draws = 0;
        for _ in 0..10 {
            let repaint = verdicts(&mut model, busy_service_burst())
                .into_iter()
                .fold(Repaint::None, Repaint::max);
            assert_eq!(repaint, Repaint::Coalesced, "the burst folded as telemetry");
            // The overview: not the run view, no log pane on screen, no key pressed.
            if should_draw(false, repaint, false, false, false) {
                draws += 1;
            }
        }
        assert_eq!(draws, 0, "a streamed burst does not repaint the overview");
        // The next heartbeat carries the accumulated state onto the board.
        assert!(should_draw(false, Repaint::Coalesced, false, false, true));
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

    #[test]
    fn backfill_burst_coalesces_to_a_single_overview_paint() {
        // An on-attach backfill burst paints the overview promptly (unlike the live
        // `Frame::Trace` stream, which coalesces to the heartbeat) yet still only **once** for
        // the whole tree — the fix restores the peek without a paint per node.
        let mut model = model_with(vec![card("デプロイ", Badge::Busy)]);
        let verdicts = verdicts(&mut model, backfill_burst());
        assert!(
            verdicts.iter().all(|&v| v == Repaint::Now),
            "every replayed backfill frame asks to paint now, not at the heartbeat: {verdicts:?}"
        );
        assert!(
            verdicts.len() >= 8,
            "a deep tree: many nodes, not a token pair"
        );
        // The whole tree folded, so the seed is really on the board (not a verdict bought
        // without the fold): the four opened nodes (root, step, two commands) all landed.
        assert_eq!(
            model
                .cards
                .iter()
                .find(|c| c.name == "デプロイ")
                .unwrap()
                .trace
                .len(),
            4,
            "the backfilled run tree grew its four nodes"
        );
        // The drive-loop drain folds the burst with `.max()` and draws once afterward: a dozen
        // `Now` verdicts collapse to a single overview paint, however deep the tree.
        let folded = verdicts.into_iter().fold(Repaint::None, Repaint::max);
        assert_eq!(folded, Repaint::Now);
        // The overview: not the run view, no log pane, no key pressed, no heartbeat — the one
        // condition the bug left dark. The fix paints it here, before any heartbeat could.
        assert!(
            should_draw(false, folded, false, false, false),
            "the backfill seed paints the overview before the heartbeat"
        );
    }

    #[test]
    fn run_view_draws_on_each_streamed_line_and_trace() {
        // The run view's live tail stays responsive — a new log line paints under either
        // focus (`log_visible`), and the tree pane beside it paints on the very `Trace`
        // frames the overview coalesces (they are what feeds it).
        assert!(
            should_draw(false, Repaint::None, true, true, false),
            "a streamed log line repaints the run view"
        );
        assert!(
            should_draw(false, Repaint::Coalesced, true, false, false),
            "a streamed trace repaints the run view's tree pane"
        );
    }

    #[test]
    fn state_changes_draw_without_waiting_for_the_heartbeat() {
        let mut model = model_with(vec![card("デプロイ", Badge::Busy)]);
        let appeared = ServiceState {
            name: "新しい".into(),
            state: "starting".into(),
            trigger_label: "interval 1h".into(),
            trigger_detail: "interval · every 1h".into(),
            trigger_fields: Vec::new(),
            confined: true,
            busy_ms: 0,
            group: "fresh.conf".into(),
            icon: "🔹".into(),
            description: String::new(),
            queue: String::new(),
            queue_priority: String::new(),
            queue_parallelism: None,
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
        let frames = vec![
            Frame::Event(Event::ServiceCrashed {
                service: "デプロイ".into(),
                reason: "step `deploy` exited 137".into(),
                poisoned: false,
            }),
            Frame::Meta(Meta::Reloaded {
                message: "Config reloaded · 1 changed".into(),
                outcome: ReloadOutcome::Applied,
                added: vec![appeared],
                changed: Vec::new(),
                orphaned: Vec::new(),
                adopted: Vec::new(),
                dropped: Vec::new(),
                stale: Vec::new(),
                order: Vec::new(),
                warnings: Vec::new(),
            }),
            Frame::Meta(Meta::Quitting),
        ];
        for (i, verdict) in verdicts(&mut model, frames).into_iter().enumerate() {
            assert_eq!(verdict, Repaint::Now, "frame {i} is a state change");
            assert!(
                should_draw(false, verdict, false, false, false),
                "frame {i} paints without a heartbeat"
            );
        }
        assert!(
            model.cards.iter().any(|c| c.name == "新しい"),
            "the added service landed on the board"
        );
    }

    #[test]
    fn a_keypress_paints_but_an_idle_spin_and_the_run_view_alone_do_not() {
        // A key that mutated visible state paints on the next spin; a spin that folded
        // nothing paintable paints nothing (no spurious draw); and being in the run view is
        // not itself a paint trigger.
        assert!(should_draw(true, Repaint::None, false, false, false));
        assert!(!should_draw(false, Repaint::None, false, false, false));
        assert!(
            !should_draw(false, Repaint::None, true, false, false),
            "the run view alone is not a paint trigger"
        );
    }

    #[test]
    fn a_drain_keeps_the_most_urgent_verdict_of_the_burst() {
        // The fold rule: one lifecycle edge buried in a burst of telemetry is not swallowed by
        // the frames after it, and telemetry still outranks an ignored frame.
        let mut model = model_with(vec![card("デプロイ", Badge::Busy)]);
        let mut burst = busy_service_burst();
        burst.insert(
            2,
            Frame::Event(Event::RunFailed {
                service: "デプロイ".into(),
                reason: "step `test` exited 1".into(),
                elapsed_ms: 4_200,
            }),
        );
        let folded = verdicts(&mut model, burst)
            .into_iter()
            .fold(Repaint::None, Repaint::max);
        assert_eq!(
            folded,
            Repaint::Now,
            "the failure survives the later telemetry"
        );
        assert!(should_draw(false, folded, false, false, false));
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
            trigger_fields: Vec::new(),
            confined: true,
            busy_ms: 0,
            group: group.into(),
            icon: String::new(),
            description: String::new(),
            queue: String::new(),
            queue_priority: String::new(),
            queue_parallelism: None,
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

    /// The post-reload config, in **config order**: two namespaced groups with the second
    /// written *between* the first and a bare top-level service (a shape a reorder pass can
    /// get wrong), including a wide/emoji member name and a long one.
    fn reloaded_config() -> Vec<ServiceState> {
        vec![
            state("afkd::selfdev", "afkd"),
            state("afkd::prune_runs", "afkd"),
            state("lunchbox::develop", "lunchbox"),
            state("lunchbox::reports_📈_début", "lunchbox"),
            state(
                "lunchbox::print_weekly_résumé_for_every_subscribers",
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
        let sink_for = |_: &str| -> Arc<dyn LogSink> { unreachable!("a meta frame mints no sink") };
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
            &sink_for,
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
                "lunchbox::reports_📈_début".into(),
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
                "lunchbox::develop",
                "lunchbox::reports_📈_début",
                "<peek>",
                "lunchbox::print_weekly_résumé_for_every_subscribers",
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
                "afkd::selfdev",
                "afkd::prune_runs",
                "[lunchbox]",
                "lunchbox::develop",
                "lunchbox::reports_📈_début",
                "lunchbox::print_weekly_résumé_for_every_subscribers",
                "printouts",
            ],
            "the boot seed opens every group the cards imply",
        );
    }

    #[test]
    fn a_fold_toggle_pushes_it_and_a_selection_move_does_not() {
        // A keystroke that moved the fold writes exactly one
        // `Frame::View` naming the new state; every other keystroke writes nothing (the
        // dedupe against the last pushed value). A *close* is carried too — the daemon holds
        // the whole state, not a growing set of opens.
        let mut model = grouped_model(vec![card("a", Badge::Idle), card("b", Badge::Idle)]);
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
            let mut press = |control: Control, model: &mut DashboardModel| {
                dispatch_top_control(
                    Ok(control),
                    model,
                    &mut writer,
                    Instant::now(),
                    &mut last_view,
                )
            };
            // Expand the group (the selection boots on its header), then step onto a member
            // and open its peek; a plain selection move in between writes nothing.
            press(Control::Intent(UiIntent::ToggleCollapse), &mut model);
            press(Control::Intent(UiIntent::SelectDown), &mut model);
            press(Control::Intent(UiIntent::ToggleCollapse), &mut model);
            press(Control::Intent(UiIntent::SelectUp), &mut model);
            // …and collapse it again: the push carries the now-empty expanded set.
            press(Control::Intent(UiIntent::ToggleCollapse), &mut model);
        }
        assert_eq!(
            recorded,
            vec![
                Frame::View(proto::ViewState {
                    expanded: vec!["grp".into()],
                    peeked: Vec::new(),
                    grouped: true,
                    busy_only: false,
                }),
                Frame::View(proto::ViewState {
                    expanded: vec!["grp".into()],
                    peeked: vec!["a".into()],
                    grouped: true,
                    busy_only: false,
                }),
                Frame::View(proto::ViewState {
                    expanded: Vec::new(),
                    peeked: vec!["a".into()],
                    grouped: true,
                    busy_only: false,
                }),
            ],
            "one push per real fold change, none for a selection move",
        );
    }

    #[test]
    fn a_view_toggle_pushes_the_view_state() {
        // The 2026-07-22 amendment's push half: `v` is a pure `UiIntent`, not a dispatched
        // *control*, so this pins that it still reaches the change-detected push — in both
        // directions, and without dropping the fold it flipped away from. Over a realistic
        // group whose members are the wide/emoji and long names a flat board has to spell out
        // in full.
        let mut model = grouped_model(vec![
            card("lunchbox::reports_📈_début", Badge::Idle),
            card(
                "lunchbox::print_weekly_résumé_for_every_subscribers",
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
            let mut press = |control: Control, model: &mut DashboardModel| {
                dispatch_top_control(
                    Ok(control),
                    model,
                    &mut writer,
                    Instant::now(),
                    &mut last_view,
                )
            };
            // Build a fold worth carrying (the group open, a member peeked), then flip out to
            // flat and back — a selection move in between still writes nothing.
            press(Control::Intent(UiIntent::ToggleCollapse), &mut model);
            press(Control::Intent(UiIntent::SelectDown), &mut model);
            press(Control::Intent(UiIntent::ToggleCollapse), &mut model);
            press(Control::Intent(UiIntent::ViewToggle), &mut model);
            press(Control::Intent(UiIntent::SelectDown), &mut model);
            press(Control::Intent(UiIntent::ViewToggle), &mut model);
        }
        let fold = |grouped: bool| {
            Frame::View(proto::ViewState {
                expanded: vec!["grp".into()],
                peeked: vec!["lunchbox::reports_📈_début".into()],
                grouped,
                busy_only: false,
            })
        };
        assert_eq!(
            recorded,
            vec![
                Frame::View(proto::ViewState {
                    expanded: vec!["grp".into()],
                    peeked: Vec::new(),
                    grouped: true,
                    busy_only: false,
                }),
                fold(true),
                fold(false),
                fold(true),
            ],
            "each `v` pushes the flag it flipped to, fold intact and no push for the move",
        );
    }

    #[test]
    fn the_busy_lens_pushes_itself_and_round_trips_the_wire_both_ways() {
        // `b` is a pure `UiIntent`, not a dispatched *control*, so it
        // reaches the change-detected push exactly as `v` does — one `Frame::View` per real
        // flip, none for a selection move — and `view_to_wire`/`view_from_wire` carry the flag
        // in both directions beside the fold. Over the wide/emoji and long names a real board
        // has to spell out, one of them `Busy` so the lens is not a no-op over the fixture.
        let mut model = grouped_model(vec![
            card("lunchbox::reports_📈_début", Badge::Idle),
            card(
                "lunchbox::print_weekly_résumé_for_every_subscribers",
                Badge::Busy,
            ),
        ]);
        // As production does (`session`'s `last_view = model.view_state()`): the dedupe starts
        // from the state the model is already in.
        let mut last_view = model.view_state();
        let mut recorded: Vec<Frame> = Vec::new();
        {
            let mut writer = |frame: &Frame| -> io::Result<()> {
                recorded.push(frame.clone());
                Ok(())
            };
            let mut press = |control: Control, model: &mut DashboardModel| {
                dispatch_top_control(
                    Ok(control),
                    model,
                    &mut writer,
                    Instant::now(),
                    &mut last_view,
                )
            };
            // Build a fold worth carrying (the group open, a member peeked), then lens the
            // board and clear it again — a selection move in between still writes nothing.
            press(Control::Intent(UiIntent::ToggleCollapse), &mut model);
            press(Control::Intent(UiIntent::SelectDown), &mut model);
            press(Control::Intent(UiIntent::ToggleCollapse), &mut model);
            press(Control::Intent(UiIntent::FilterBusyToggle), &mut model);
            press(Control::Intent(UiIntent::SelectDown), &mut model);
            press(Control::Intent(UiIntent::FilterBusyToggle), &mut model);
        }
        let lens = |busy_only: bool| {
            Frame::View(proto::ViewState {
                expanded: vec!["grp".into()],
                peeked: vec!["lunchbox::reports_📈_début".into()],
                grouped: true,
                busy_only,
            })
        };
        assert_eq!(
            recorded,
            vec![
                Frame::View(proto::ViewState {
                    expanded: vec!["grp".into()],
                    peeked: Vec::new(),
                    grouped: true,
                    busy_only: false,
                }),
                lens(false),
                lens(true),
                lens(false),
            ],
            "each `b` pushes the lens it flipped to, fold intact and no push for the move",
        );

        // The seam itself, both directions, over the same realistic blob.
        let lensed = ViewState {
            expanded: vec!["lunchbox".into(), "研究 · агенты 🧪".into()],
            peeked: vec!["lunchbox::reports_📈_début".into()],
            grouped: true,
            busy_only: true,
        };
        let wire = view_to_wire(&lensed);
        assert!(wire.busy_only, "the lens reaches the wire: {wire:?}");
        assert_eq!(
            view_from_wire(&wire),
            lensed,
            "and comes back whole, beside the fold and the view flag",
        );
        let unlensed = ViewState {
            busy_only: false,
            ..lensed
        };
        assert!(!view_to_wire(&unlensed).busy_only);
        assert_eq!(view_from_wire(&view_to_wire(&unlensed)), unlensed);
    }

    #[test]
    fn a_resize_redraws_without_touching_the_model_or_the_wire() {
        // A terminal resize asks for a repaint and *only* a repaint: the frame on screen was
        // laid out for the old geometry, but nothing about the session moved. So dispatch
        // reports `redraw: true` — the next iteration's `should_draw` gate runs before the next
        // poll, which is what takes the reflow off the 1 Hz heartbeat — while the wire stays
        // silent and the model is left exactly as it was.
        //
        // The fixture carries a *real* fold (the group expanded, a member peeked) over the
        // wide/emoji and long names a board actually has to lay out, so a stray `Frame::View`
        // push would differ from `last_view` instead of hiding behind an empty default.
        let mut model = grouped_model(vec![
            card("lunchbox::reports_📈_début", Badge::Idle),
            card(
                "lunchbox::print_weekly_résumé_for_every_subscribers",
                Badge::Busy,
            ),
        ]);
        model.apply_intent(UiIntent::ToggleCollapse);
        model.apply_intent(UiIntent::SelectDown);
        model.apply_intent(UiIntent::ToggleCollapse);
        // As production does (`session`'s `last_view = model.view_state()`).
        let mut last_view = model.view_state();
        let before_view = model.view_state();
        let before_rows = row_labels(&model);
        let before_selected = model.selected_card().map(|c| c.name.clone());

        // The whole-frame recorder, not `record_commands`: `record_commands` drops
        // `Frame::View`, and the view push is exactly what must not happen here.
        let mut recorded: Vec<Frame> = Vec::new();
        let dispatched = {
            let mut writer = |frame: &Frame| -> io::Result<()> {
                recorded.push(frame.clone());
                Ok(())
            };
            dispatch_top_control(
                Ok(Control::Redraw),
                &mut model,
                &mut writer,
                Instant::now(),
                &mut last_view,
            )
        };

        assert_eq!(dispatched.step, Step::Continue, "a resize is not a detach");
        assert!(
            dispatched.redraw,
            "a resize repaints — otherwise the reflow waits for the next heartbeat"
        );
        assert_eq!(
            recorded,
            vec![],
            "nothing reaches the wire on a resize: no command frame and no view push"
        );
        assert_eq!(
            last_view, before_view,
            "the pushed-view dedupe is untouched"
        );
        assert_eq!(
            model.view_state(),
            before_view,
            "the fold state did not move"
        );
        assert_eq!(row_labels(&model), before_rows, "the board did not move");
        assert_eq!(
            model.selected_card().map(|c| c.name.clone()),
            before_selected,
            "the selection did not move"
        );
    }

    #[test]
    fn seed_from_snapshot_cards_start_with_an_empty_tree() {
        // The reconnect decision (ADR-0068 live-only attach): the run tree does NOT survive a
        // reconnect. `run_session` reseeds the model from the fresh snapshot on re-attach, and
        // `seed_from_snapshot` builds each card with an EMPTY `TraceTree` — so a reconnect
        // starts the tree fresh and fills forward, like the per-card log ring (never
        // transplanted). This pins the "does not survive / fills forward" choice.
        let services = vec![ServiceState {
            name: "web".into(),
            state: "busy".into(),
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
            queue_parallelism: None,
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
        }];
        let model = seed_from_snapshot(
            &services,
            "9.9.9",
            &Target::Uds("/tmp/x.sock".into()),
            None,
            0,
            None,
        );
        assert!(
            model.cards[0].trace.is_empty(),
            "a seeded card starts with an empty run tree (no cross-reconnect transplant)"
        );
    }

    #[test]
    fn seed_from_snapshot_builds_one_card_per_service() {
        let services = vec![
            ServiceState {
                name: "web".into(),
                state: "stopped".into(),
                trigger_label: "interval 30s".into(),
                trigger_detail: "interval · every 30s".into(),
                trigger_fields: Vec::new(),
                confined: true,
                busy_ms: 0,
                group: "web.conf".into(),
                icon: "🚀".into(),
                description: String::new(),
                queue: "ops::heavy".into(),
                queue_priority: "high".into(),
                queue_parallelism: None,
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
                trigger_label: "fswatch".into(),
                trigger_detail: "fswatch · paths src".into(),
                trigger_fields: Vec::new(),
                confined: false,
                busy_ms: 5_000,
                group: "workers.conf".into(),
                icon: String::new(),
                description: String::new(),
                queue: String::new(),
                queue_priority: String::new(),
                queue_parallelism: None,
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
        ];
        let model = seed_from_snapshot(
            &services,
            "9.9.9",
            &Target::Uds("/tmp/sock".into()),
            None,
            0,
            None,
        );
        assert_eq!(model.cards.len(), 2);
        // A non-draining daemon seeds `Running`, not `Quitting`.
        assert!(!model.is_quitting());
        assert_eq!(
            model.target, None,
            "the default local socket is hidden from the header"
        );
        // The daemon's wire version lands on the model (distinct from the client build), so
        // the header names the daemon — including the re-attach path, which calls this fn.
        assert_eq!(model.version, "9.9.9");
        assert_ne!(
            model.version,
            env!("CARGO_PKG_VERSION"),
            "the daemon version, not the client's, is on the model"
        );
        let web = &model.cards[0];
        assert_eq!(web.name, "web");
        assert_eq!(web.trigger_label, "interval 30s");
        assert_eq!(web.trigger_detail, "interval · every 30s");
        assert!(web.confined);
        // Each card lands stamped with its snapshot group (ADR-0066) and icon.
        assert_eq!(web.group, "web.conf");
        assert_eq!(web.icon, "🚀", "the snapshot icon is seeded onto the card");
        // …and with its `queue` lane, so a **cold attach** names the lane on the info view
        // rather than an empty row-less Overview.
        assert_eq!(
            web.queue, "ops::heavy",
            "the snapshot queue lane is seeded onto the card"
        );
        assert_eq!(
            web.queue_priority, "high",
            "…with the level it waits at, so a cold attach reads the pair the `Queue` row \
             renders and not just the bucket"
        );
        assert_eq!(web.badge, Badge::Stopped);
        // A non-running card carries no in-flight marker.
        assert_eq!(web.in_flight_since, None);
        let worker = &model.cards[1];
        assert_eq!(worker.name, "worker");
        assert_eq!(worker.trigger_detail, "fswatch · paths src");
        assert_eq!(worker.group, "workers.conf");
        assert_eq!(
            worker.queue, "",
            "a lane-less service seeds an empty lane — the info view's no-row key"
        );
        assert_eq!(
            worker.queue_priority, "",
            "…and no level on it: a service off every lane has no standing to seed"
        );
        assert!(!worker.confined);
        assert_eq!(worker.badge, Badge::Busy);
        // The busy card's run is back-dated ~5s so the graph shows it from attach — the
        // marker sits at least `busy_ms` before the model's launch instant.
        let elapsed = model
            .started
            .saturating_duration_since(worker.in_flight_since.expect("a busy card is in flight"));
        assert!(
            elapsed >= Duration::from_millis(5_000),
            "the in-flight marker is back-dated by busy_ms, got {elapsed:?}"
        );
        // A freshly-seeded model is connected: re-attach reseeds the model wholesale, so
        // the disconnected overlay clears with no explicit teardown (ADR-0060). This is the
        // fail-on-revert guard for AC "clear it on re-attach".
        assert!(
            !model.is_disconnected(),
            "a reseeded model is born connected, clearing the disconnected overlay"
        );
    }

    #[test]
    fn seed_from_snapshot_seeds_last_activity_so_the_busy_member_isnt_missing_from_the_rollup() {
        // The wire's idle-since re-anchors `last_activity_at` for EVERY service —
        // busy and idle alike — so a group with a busy member reads the correct rollup age
        // immediately on attach (no `21m → 3s` jump once the first live frame lands), and a
        // TCP attach (no local backfill) seeds all services rather than none. The two members
        // share a group; the busy one (which the local mtime backfill skips) is the freshest.
        let services = vec![
            ServiceState {
                name: "builder".into(),
                state: "busy".into(),
                group: "afkd.conf".into(),
                busy_ms: 3_000,
                last_activity_ms: Some(3_000),
                state_ms: None,
                ..uptime_seed_service()
            },
            ServiceState {
                name: "watcher".into(),
                state: "armed".into(),
                group: "afkd.conf".into(),
                busy_ms: 0,
                last_activity_ms: Some(120_000),
                state_ms: None,
                ..uptime_seed_service()
            },
        ];
        let before = Instant::now();
        let model = seed_from_snapshot(
            &services,
            "9.9.9",
            &Target::Uds("/tmp/s".into()),
            None,
            0,
            None,
        );
        let after = Instant::now();

        let builder = &model.cards[0];
        let watcher = &model.cards[1];
        // Both members carry a seeded last-activity (today the busy one is `None` and blank).
        let builder_at = builder
            .last_activity_at
            .expect("the busy member is seeded from the wire, not left None");
        let watcher_at = watcher
            .last_activity_at
            .expect("the idle member is seeded from the wire");
        // The busy member re-anchors to ~now−3s on the client's own monotonic clock.
        let floor = before
            .checked_sub(Duration::from_millis(3_000))
            .expect("a monotonic clock at least 3s past boot");
        assert!(
            builder_at >= floor && builder_at <= after,
            "the busy member anchors ~3s ago, skew-free on the client clock"
        );
        // The idle member is far staler, so the busy one is the freshest of the group.
        assert!(
            builder_at > watcher_at,
            "the busy member (~3s) is fresher than the idle member (~2m)"
        );
        // The group rollup now reads the busy (freshest) member's time — the busy member is
        // no longer excluded, so there is no under-report to jump away from. Before the fix
        // its `None` dropped it from the fold, leaving the stale ~21m idle member.
        let rollup = model.group_rollup("afkd.conf");
        assert_eq!(
            rollup.latest_activity,
            Some(builder_at),
            "the rollup reads the busy member's fresh time, not the stale idle one"
        );
    }

    #[test]
    fn a_reconnects_seeded_age_survives_the_boot_narration() {
        // A dashboard held **open across a daemon restart**. It reconnects,
        // `seed_from_snapshot` re-seeds the correct disk-based age the restarted daemon now
        // sends — and then the boot lifecycle's own narration arrives *live*, on the very
        // folds that stamp the anchor. `init`/`cleanup` and the boot sandbox narration run
        // with no run in flight, which is the client's gate.
        use afkd_engine::trace::{NodeKind, NodeStatus, TraceEvent, TraceNode};

        // ~8h28m. Comfortably under any runner's monotonic uptime.
        let idle_ms = 8 * 3_600_000 + 28 * 60_000;
        let services = vec![ServiceState {
            name: "develop".into(),
            state: "armed".into(),
            busy_ms: 0,
            last_activity_ms: Some(idle_ms),
            state_ms: None,
            ..uptime_seed_service()
        }];
        let mut model = seed_from_snapshot(
            &services,
            "9.9.9",
            &Target::Uds("/tmp/s".into()),
            None,
            0,
            None,
        );
        let seeded = model.cards[0]
            .last_activity_at
            .expect("the restarted daemon's disk-seeded age crosses the wire");

        // The restart's boot lifecycle, live: the `[sbox]` narration line and the `Sandbox`
        // node the init run opens and closes. The card is **not** busy — no run is in flight.
        model.apply_log(LogLine {
            service: "develop".into(),
            stream: afkd_engine::log::LogStream::Stdout,
            stamp: StampTime {
                year: 2026,
                month: 7,
                day: 23,
                hour: 2,
                minute: 46,
                second: 14,
                millis: 288,
            },
            line: "[sbox] enter lunchbox::sandbox".into(),
            node: None,
        });
        model.apply_trace(
            "develop",
            TraceEvent::Opened {
                node: TraceNode {
                    id: 1,
                    parent: None,
                    kind: NodeKind::Sandbox,
                    label: "sbox".into(),
                    detail: String::new(),
                },
                at: StampTime {
                    year: 2026,
                    month: 7,
                    day: 23,
                    hour: 2,
                    minute: 46,
                    second: 14,
                    millis: 288,
                },
            },
        );
        model.apply_trace(
            "develop",
            TraceEvent::Closed {
                id: 1,
                status: NodeStatus::Ok,
                elapsed_ms: 41,
                out: None,
                cost: None,
                turns: None,
                tokens: None,
            },
        );

        assert_eq!(
            model.cards[0].last_activity_at,
            Some(seeded),
            "the boot narration leaves the reseeded ~8h age exactly where it was",
        );
        // And the narration really did land — this is a gate on the anchor, not a dropped fold.
        assert!(
            !model.cards[0].trace.is_empty() && !model.cards[0].log.is_empty(),
            "the narration still folds into the tree and the ring",
        );
    }

    #[test]
    fn seed_from_snapshot_back_dates_the_state_dwell() {
        // The wire's state age re-anchors `state_entered_at` on the client's own
        // monotonic clock, so a service that has been `Stopping` (or `Starting`) since long
        // before the attach reads its true dwell rather than counting up from the attach
        // instant. Three cases in one fixture: a long drain, a long arm, and a service the
        // daemon has no stamp for (an older daemon — the field is absent), which must fall
        // back to the attach instant, i.e. today's behaviour. `Busy` keeps taking its elapsed
        // from `busy_ms` even with a much larger `state_ms`.
        //
        // The dwells stay minutes-scale on purpose: production does the subtraction against
        // `Instant::now()`, which cannot name a moment before the machine booted.
        let services = vec![
            ServiceState {
                name: "noodles_dev".into(),
                state: "stopping".into(),
                state_ms: Some(120_000),
                ..uptime_seed_service()
            },
            ServiceState {
                name: "slow-boot".into(),
                state: "starting".into(),
                state_ms: Some(90_000),
                ..uptime_seed_service()
            },
            ServiceState {
                name: "builder".into(),
                state: "busy".into(),
                busy_ms: 4_200,
                state_ms: Some(120_000),
                ..uptime_seed_service()
            },
            ServiceState {
                name: "legacy".into(),
                state: "stopping".into(),
                state_ms: None,
                ..uptime_seed_service()
            },
        ];
        let before = Instant::now();
        let model = seed_from_snapshot(
            &services,
            "9.9.9",
            &Target::Uds("/tmp/s".into()),
            None,
            0,
            None,
        );
        let after = Instant::now();

        // The two long-dwelling services anchor at `now − state_ms`, so their badge elapsed
        // starts at the real age. Before the fix both landed on the attach instant.
        for (idx, ms) in [(0, 120_000u64), (1, 90_000)] {
            let entered = model.cards[idx]
                .state_entered_at
                .expect("a seeded card always carries the anchor");
            let ceiling = after
                .checked_sub(Duration::from_millis(ms))
                .expect("a monotonic clock at least 2m past boot");
            let floor = before
                .checked_sub(Duration::from_millis(ms + 5_000))
                .expect("a monotonic clock at least 2m past boot");
            assert!(
                entered >= floor && entered <= ceiling,
                "{} anchors ~{ms}ms back, not at the attach instant",
                model.cards[idx].name
            );
        }
        // A busy card's run clock still comes from `busy_ms` — the state age does not
        // move it, even though it is far larger.
        let builder = &model.cards[2];
        assert!(
            builder
                .in_flight_since
                .expect("the busy card is seeded from `busy_ms`")
                >= before
                    .checked_sub(Duration::from_millis(4_200))
                    .expect("a monotonic clock at least 5s past boot"),
            "the run clock stays anchored at `busy_ms`, not at the state age"
        );
        // No `state_ms` on the wire (an older daemon) leaves the model's own seed to fill
        // the anchor with the attach instant — exactly today's behaviour, no regression.
        let legacy = model.cards[3]
            .state_entered_at
            .expect("`DashboardModel::seed` fills a missing anchor");
        assert!(
            legacy >= before && legacy <= after,
            "an older daemon's card falls back to the attach instant"
        );
    }

    #[test]
    fn seed_from_snapshot_seeds_a_mid_wait_attach_with_its_true_dwell_and_lane() {
        // Attaching mid-wait: the card comes up `Queued` with the **true** dwell (from the
        // wire's `state_ms`, not the attach instant) and names the lane it is parked on —
        // both off fields already on the snapshot, which is why the wait needed no field of
        // its own. And it seeds **no** run clock: `busy_ms` is 0 through a wait, so the
        // info view's `Total run time` cannot pick the wait up on a reconnect either.
        let services = vec![ServiceState {
            name: "reindexer".into(),
            state: "queued".into(),
            queue: "ops::heavy".into(),
            queue_priority: "low".into(),
            queue_parallelism: None,
            state_ms: Some(120_000),
            busy_ms: 0,
            ..uptime_seed_service()
        }];
        let before = Instant::now();
        let model = seed_from_snapshot(
            &services,
            "9.9.9",
            &Target::Uds("/tmp/s".into()),
            None,
            0,
            None,
        );
        let after = Instant::now();

        let card = &model.cards[0];
        assert_eq!(card.badge, Badge::Queued);
        assert_eq!(card.queue, "ops::heavy", "the lane rides the snapshot");
        assert_eq!(
            card.queue_priority, "low",
            "…and the level with it — the fact that explains why a 2m dwell is expected \
             rather than a stuck lane"
        );
        assert_eq!(
            card.in_flight_since, None,
            "a wait seeds no run clock, so the run time cannot pick it up"
        );
        let entered = card
            .state_entered_at
            .expect("a seeded card carries the anchor");
        let ceiling = after
            .checked_sub(Duration::from_millis(120_000))
            .expect("a monotonic clock at least 2m past boot");
        let floor = before
            .checked_sub(Duration::from_millis(125_000))
            .expect("a monotonic clock at least 2m past boot");
        assert!(
            entered >= floor && entered <= ceiling,
            "the dwell anchors ~2m back, not at the attach instant"
        );
    }

    #[test]
    fn seed_from_snapshot_seeds_a_mid_check_attach_with_its_true_dwell() {
        // The mid-wait pin's twin, for the window after the lane: attaching while a poller
        // is looking at its board comes up `Checking` with the **true** dwell (from the
        // wire's `state_ms`, not the attach instant), so a reconnect during a slow
        // `discuss_with` poll does not reset the number the operator is watching. It seeds
        // **no** run clock either: `busy_ms` is 0 through a check, so the info view's
        // `Total run time` cannot pick the check up on a reconnect. The lane the beat waited
        // on still rides the snapshot — the card keeps it — but the badge is past it.
        let services = vec![ServiceState {
            name: "reindexer".into(),
            state: "checking".into(),
            queue: "ops::heavy".into(),
            state_ms: Some(120_000),
            busy_ms: 0,
            ..uptime_seed_service()
        }];
        let before = Instant::now();
        let model = seed_from_snapshot(
            &services,
            "9.9.9",
            &Target::Uds("/tmp/s".into()),
            None,
            0,
            None,
        );
        let after = Instant::now();

        let card = &model.cards[0];
        assert_eq!(card.badge, Badge::Checking);
        assert_eq!(
            card.in_flight_since, None,
            "a check seeds no run clock, so the run time cannot pick it up"
        );
        let entered = card
            .state_entered_at
            .expect("a seeded card carries the anchor");
        let ceiling = after
            .checked_sub(Duration::from_millis(120_000))
            .expect("a monotonic clock at least 2m past boot");
        let floor = before
            .checked_sub(Duration::from_millis(125_000))
            .expect("a monotonic clock at least 2m past boot");
        assert!(
            entered >= floor && entered <= ceiling,
            "the dwell anchors ~2m back, not at the attach instant"
        );
    }

    #[test]
    fn seed_from_snapshot_names_a_remote_endpoint_but_hides_the_local_socket() {
        // The endpoint labels the header only when it is worth naming: a `Tcp` attach carries
        // the `ip:port` onto `model.target` (so the header names which daemon it watches),
        // while the default local `Uds` resets to `None` (definitionally known → hidden).
        let services: Vec<ServiceState> = vec![];
        let tcp = Target::Tcp {
            addr: "198.51.100.4:7777".into(),
            password: Some("pw".into()),
        };
        let model = seed_from_snapshot(&services, "9.9.9", &tcp, None, 0, None);
        assert_eq!(model.target.as_deref(), Some("198.51.100.4:7777"));

        let uds = Target::Uds("/tmp/sock".into());
        let model = seed_from_snapshot(&services, "9.9.9", &uds, None, 0, None);
        assert_eq!(model.target, None);
    }

    #[test]
    fn seed_from_snapshot_anchors_the_next_run_deadline_and_poller_bit() {
        // ADR-0070: the wire's remaining `next_ms` re-anchors to a **local** deadline
        // (`now + next_ms`) so the `Next` cell counts down skew-free, and the additive
        // `is_poller` bit rides onto the card (render-unused since the `~` sigil was dropped).
        // An armed **poller** with a countdown renders the bare `<token>` end-to-end (short of
        // a PTY), identical to a scheduler; an armed scheduler with no countdown leaves the
        // deadline `None` → a blank `Next`.
        let services = vec![
            ServiceState {
                name: "poll".into(),
                state: "armed".into(),
                trigger_label: "kanban 1m".into(),
                trigger_detail: "kanban · board b".into(),
                trigger_fields: Vec::new(),
                confined: false,
                busy_ms: 0,
                group: String::new(),
                icon: String::new(),
                description: String::new(),
                queue: String::new(),
                queue_priority: String::new(),
                queue_parallelism: None,
                orphan: false,
                stale: false,
                next_ms: Some(40_000),
                last_activity_ms: None,
                state_ms: None,
                is_poller: true,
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
                name: "tick".into(),
                state: "armed".into(),
                trigger_label: "interval 1h".into(),
                trigger_detail: "interval · every 1h".into(),
                trigger_fields: Vec::new(),
                confined: false,
                busy_ms: 0,
                group: String::new(),
                icon: String::new(),
                description: String::new(),
                queue: String::new(),
                queue_priority: String::new(),
                queue_parallelism: None,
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
        ];
        let model = seed_from_snapshot(
            &services,
            "9.9.9",
            &Target::Uds("/tmp/s".into()),
            None,
            0,
            None,
        );
        let poll = &model.cards[0];
        assert!(
            poll.is_poller,
            "the poller bit crosses the wire onto the card"
        );
        // The deadline is anchored ~40s ahead on the client's own clock (a small render-time
        // slack for the seed's `Instant::now`).
        let remaining = poll
            .next_run_at
            .expect("an armed poller carries a next-check deadline")
            .saturating_duration_since(model.started);
        assert!(
            remaining >= Duration::from_secs(39) && remaining <= Duration::from_secs(41),
            "the next-run deadline anchors ~40s ahead, got {remaining:?}"
        );
        let tick = &model.cards[1];
        assert!(!tick.is_poller);
        assert_eq!(tick.next_run_at, None, "no next_ms ⇒ no local deadline");

        // Render both through the pure layout: the poller's `Next` is the bare countdown
        // (same form as a scheduler), the scheduler's is blank — the whole chain
        // (wire → seed → render).
        let keymap = afkd_lang::Keymap::default();
        let view = afkd_tui::list_view(&model, model.started, afkd_tui::Keys::from(&keymap));
        let cell = |name: &str| {
            view.rows
                .iter()
                .find(|r| r.name == name)
                .map(|r| r.next.clone())
                .unwrap_or_default()
        };
        assert_eq!(
            cell("poll"),
            "40s",
            "the poller renders the bare countdown, same as a scheduler"
        );
        assert_eq!(cell("tick"), "", "a scheduler with no countdown is blank");
    }

    #[test]
    fn seed_from_snapshot_lights_the_orphan_sigil() {
        // The orphan bit rides the snapshot, so `seed_from_snapshot` seeds it onto the
        // card. Both the cold attach and the reconnect rebuild flow through this one fn,
        // so this is the durable proof the `!` survives a snapshot (which the live-only
        // broadcast could not give a late client). A healthy sibling stays unmarked.
        let services = vec![
            ServiceState {
                name: "orphan".into(),
                state: "armed".into(),
                trigger_label: "interval 1h".into(),
                trigger_detail: "interval · every 1h".into(),
                trigger_fields: Vec::new(),
                confined: false,
                busy_ms: 0,
                group: "afkd.conf".into(),
                icon: String::new(),
                description: String::new(),
                queue: String::new(),
                queue_priority: String::new(),
                queue_parallelism: None,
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
            ServiceState {
                name: "healthy".into(),
                state: "armed".into(),
                trigger_label: "interval 1h".into(),
                trigger_detail: "interval · every 1h".into(),
                trigger_fields: Vec::new(),
                confined: false,
                busy_ms: 0,
                group: "afkd.conf".into(),
                icon: String::new(),
                description: String::new(),
                queue: String::new(),
                queue_priority: String::new(),
                queue_parallelism: None,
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
            model.cards[0].orphan,
            "the snapshot's orphan bit lights the sigil on a cold attach / reconnect"
        );
        assert!(
            !model.cards[1].orphan,
            "a configured sibling stays unmarked"
        );
    }

    #[test]
    fn seed_from_snapshot_lights_the_stale_sigil() {
        // The stale bit rides the snapshot (ADR-0028), so `seed_from_snapshot` seeds it onto
        // the card — the durable proof the `*` survives a snapshot, so a cold attach / a
        // reconnect that never saw the live `Meta::Reloaded { stale }` broadcast still lights
        // it. A healthy sibling stays unmarked.
        let services = vec![
            ServiceState {
                name: "stale".into(),
                state: "armed".into(),
                trigger_label: "interval 1h".into(),
                trigger_detail: "interval · every 1h".into(),
                trigger_fields: Vec::new(),
                confined: false,
                busy_ms: 0,
                group: "afkd.conf".into(),
                icon: String::new(),
                description: String::new(),
                queue: String::new(),
                queue_priority: String::new(),
                queue_parallelism: None,
                orphan: false,
                stale: true,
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
                name: "healthy".into(),
                state: "armed".into(),
                trigger_label: "interval 1h".into(),
                trigger_detail: "interval · every 1h".into(),
                trigger_fields: Vec::new(),
                confined: false,
                busy_ms: 0,
                group: "afkd.conf".into(),
                icon: String::new(),
                description: String::new(),
                queue: String::new(),
                queue_priority: String::new(),
                queue_parallelism: None,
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
            model.cards[0].stale,
            "the snapshot's stale bit lights the sigil on a cold attach / reconnect"
        );
        assert!(!model.cards[1].stale, "a configured sibling stays unmarked");
    }

    #[test]
    fn seed_from_snapshot_carries_the_drains_true_age_not_the_connections() {
        // The drain's *age* rides along, so the header counts the daemon's drain, not this
        // connection: a client attaching to a 12h-old daemon that has been draining for 3h
        // must read `Quitting 3h …`, never `12h …` and never `0s`. Two very different
        // anchors on one model, which is exactly the pair the bug collapsed into one.
        let services = vec![ServiceState {
            name: "web".into(),
            state: "stopped".into(),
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
            queue_parallelism: None,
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
        }];
        const UPTIME: Duration = Duration::from_secs(12 * 3600);
        const DRAIN: Duration = Duration::from_secs(3 * 3600);

        let before = Instant::now();
        let model = seed_from_snapshot(
            &services,
            "9.9.9",
            &Target::Uds("/tmp/sock".into()),
            Some(DRAIN.as_millis() as u64),
            UPTIME.as_millis() as u64,
            None,
        );
        let after = Instant::now();
        assert!(
            model.is_quitting(),
            "a snapshot carrying a drain age seeds the model into Quitting"
        );

        // The drain stamp is back-dated onto the client's own monotonic clock, so it lands
        // in the window the seed ran in minus the wire age — bounded on both sides rather
        // than compared to a wall clock, so there is no scheduling flake.
        let afkd_tui::RunState::Quitting { since } = model.run_state else {
            panic!("expected Quitting, got {:?}", model.run_state);
        };
        assert!(
            since >= before - DRAIN && since <= after - DRAIN,
            "the drain start is back-dated by the wire age, not stamped at attach"
        );
        // …and it is provably independent of the uptime anchor, which is still ~12h back.
        assert!(
            model.up_since >= before - UPTIME && model.up_since <= after - UPTIME,
            "the uptime anchor still measures the daemon's boot"
        );

        // Rendered, five seconds into this client's life: the header reads the drain's age,
        // and the daemon's 12h uptime appears nowhere on it.
        let keymap = afkd_lang::Keymap::default();
        let view = afkd_tui::list_view(
            &model,
            since + Duration::from_secs(5),
            afkd_tui::Keys::from(&keymap),
        );
        assert_eq!(view.header.elapsed, "5s");
        assert_eq!(view.header.state_word, "Quitting");
        assert!(
            !format!("{:?}", view.header).contains("12h"),
            "the daemon uptime must not leak into the drain's elapsed: {:?}",
            view.header
        );

        // No drain age ⇒ the model stays Running, measuring the same 12h uptime.
        let running = seed_from_snapshot(
            &services,
            "9.9.9",
            &Target::Uds("/tmp/sock".into()),
            None,
            UPTIME.as_millis() as u64,
            None,
        );
        assert!(!running.is_quitting());
        assert_eq!(
            afkd_tui::list_view(&running, Instant::now(), afkd_tui::Keys::from(&keymap))
                .header
                .elapsed,
            "12h"
        );
    }

    /// One minimal seed service — enough to drive `seed_from_snapshot`'s header path.
    fn uptime_seed_service() -> ServiceState {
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
            queue_parallelism: None,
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

    /// The header `up` the layout would render for `model` at `now` — `now − up_since`, the
    /// exact cell the daemon-uptime work targets.
    fn header_up(model: &DashboardModel) -> Duration {
        Instant::now().saturating_duration_since(model.up_since)
    }

    #[test]
    fn seed_from_snapshot_reads_the_daemon_uptime_not_time_since_attach() {
        // A client attaching to a daemon up ~1h reads ~1h, not ~0 — the header `up`
        // anchor is back-dated by the daemon's uptime, so it names the daemon it watches.
        let services = vec![uptime_seed_service()];
        let model = seed_from_snapshot(
            &services,
            "9.9.9",
            &Target::Uds("/tmp/sock".into()),
            None,
            3_600_000,
            None,
        );
        let up = header_up(&model);
        assert!(
            up >= Duration::from_secs(3600) && up < Duration::from_secs(3600 + 60),
            "up reads the daemon's ~1h uptime, not time-since-attach; got {up:?}"
        );
    }

    #[test]
    fn reseeding_on_reconnect_does_not_reset_the_uptime() {
        // `seed_from_snapshot` IS the reconnect reseed path (top.rs:551). Seed once at
        // 1h, then reseed at the daemon's now-larger 1h2m — the header jumps to the larger
        // uptime, emphatically not back to ~0 (the reported reset-on-reconnect bug).
        let services = vec![uptime_seed_service()];
        let target = Target::Uds("/tmp/sock".into());
        let mut model = seed_from_snapshot(&services, "9.9.9", &target, None, 3_600_000, None);
        assert!(
            header_up(&model) >= Duration::from_secs(3600),
            "the initial attach reads the daemon's 1h uptime"
        );
        model = seed_from_snapshot(&services, "9.9.9", &target, None, 3_720_000, None);
        let up = header_up(&model);
        assert!(
            up >= Duration::from_secs(3720),
            "a reconnect re-seeds to the daemon's now-larger uptime; got {up:?}"
        );
        assert!(
            up > Duration::from_secs(60),
            "a reconnect does NOT reset up to ~0; got {up:?}"
        );
    }

    #[test]
    fn seed_from_an_older_daemon_falls_back_to_the_attach_instant() {
        // An older daemon omits `uptime_ms` → it decodes `0` → `up_since = now`, so the
        // header reads ~0 from the attach instant. Degraded (no daemon uptime), not broken.
        let services = vec![uptime_seed_service()];
        let model = seed_from_snapshot(
            &services,
            "9.9.9",
            &Target::Uds("/tmp/sock".into()),
            None,
            0,
            None,
        );
        assert!(
            header_up(&model) < Duration::from_secs(1),
            "with no daemon uptime the header falls back to the attach instant"
        );
    }

    #[test]
    fn uptime_is_offset_immune_a_local_instant_anchored_to_a_daemon_duration() {
        // The wire value is a **duration** applied to the client's OWN monotonic
        // `Instant` (`up_since = Instant::now() − uptime`), never a subtraction of a daemon
        // wall-clock from a client wall-clock. The `up_since` path reads no wall clock at all
        // — only `started_tod` does (a different cell) — so a client-vs-daemon wall offset
        // (NTP drift, a remote `top <ip:port>` host) cannot leak into `up`: the same
        // `uptime_ms` yields the same `up` regardless of the client's wall clock. Proven here
        // by feeding a fixed uptime and reading it straight back off the local anchor; the
        // structural "no wall timestamp on the wire" half is pinned in proto's
        // `snapshot_wire_shape_is_pinned`.
        let services = vec![uptime_seed_service()];
        let model = seed_from_snapshot(
            &services,
            "9.9.9",
            &Target::Uds("/tmp/sock".into()),
            None,
            1_800_000,
            None,
        );
        let up = header_up(&model);
        assert!(
            up >= Duration::from_secs(1800) && up < Duration::from_secs(1800 + 60),
            "up equals the daemon-measured duration, offset-free; got {up:?}"
        );
    }

    /// One seed service carrying cumulative usage — enough to drive the header `tok`/`$`
    /// and the per-service (info-view) usage seed.
    fn usage_seed_service(name: &str, tokens: u64, cost: f64, turns: u64) -> ServiceState {
        ServiceState {
            name: name.into(),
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
            queue_parallelism: None,
            orphan: false,
            stale: false,
            next_ms: None,
            last_activity_ms: None,
            state_ms: None,
            is_poller: false,
            tokens,
            cost,
            turns,
            poisoned: false,
            runs_total: 0,
            run_failures_total: 0,
            run_time_total_ms: 0,
            ok_run_time_total_ms: 0,
        }
    }

    #[test]
    fn seed_from_snapshot_seeds_daemon_usage_per_service_and_in_the_header() {
        // A client attaching to a daemon that has already spent tokens/cost reads
        // the daemon's cumulative usage immediately — before any post-attach run finishes.
        // The header aggregates across cards (`total_tokens`/`total_cost`), AND each card
        // carries its own snapshot usage (the info view is per-service), not just the sum.
        let services = vec![
            usage_seed_service("web", 20_000, 0.05, 3),
            usage_seed_service("worker", 1_000, 0.01, 2),
        ];
        let model = seed_from_snapshot(
            &services,
            "9.9.9",
            &Target::Uds("/tmp/sock".into()),
            None,
            0,
            None,
        );
        // The header sums the daemon's per-service totals.
        assert_eq!(
            model.total_tokens(),
            21_000,
            "header tokens sum the daemon's"
        );
        assert!(
            (model.total_cost() - 0.06).abs() < 1e-9,
            "header cost sums the daemon's; got {}",
            model.total_cost()
        );
        // Per-service: each card is seeded from its own entry, not the aggregate.
        let web = &model.cards[0];
        assert_eq!(web.tokens_total, 20_000);
        assert!((web.cost_total - 0.05).abs() < 1e-9);
        assert_eq!(web.turns_total, 3);
        let worker = &model.cards[1];
        assert_eq!(worker.tokens_total, 1_000);
        assert!((worker.cost_total - 0.01).abs() < 1e-9);
        assert_eq!(worker.turns_total, 2);
    }

    #[test]
    fn reseeding_on_reconnect_does_not_reset_the_usage() {
        // `seed_from_snapshot` IS the reconnect reseed path. Seed once at 100 tokens,
        // then reseed at the daemon's now-larger 500 — the header re-stamps to 500, NOT back
        // to 0 (the reported reset-on-reconnect bug) and NOT summed to 600 (no double-count).
        let target = Target::Uds("/tmp/sock".into());
        let first = vec![usage_seed_service("web", 100, 0.10, 1)];
        let model = seed_from_snapshot(&first, "9.9.9", &target, None, 0, None);
        assert_eq!(model.total_tokens(), 100, "the initial attach reads 100");
        let second = vec![usage_seed_service("web", 500, 0.50, 5)];
        let model = seed_from_snapshot(&second, "9.9.9", &target, None, 0, None);
        assert_eq!(
            model.total_tokens(),
            500,
            "a reconnect re-seeds to the daemon's now-larger total, not 0 and not 600"
        );
        assert!(
            (model.total_cost() - 0.50).abs() < 1e-9,
            "cost likewise re-seeds, not resets; got {}",
            model.total_cost()
        );
    }

    /// One seed service carrying a folded **run history** — the four wire counters the info
    /// view's `Runs`/`Failures`/`Stats`/`Total run time`/`Avg run time` all read.
    fn history_seed_service(
        name: &str,
        runs_total: u64,
        run_failures_total: u64,
        run_time_total_ms: u64,
        ok_run_time_total_ms: u64,
    ) -> ServiceState {
        ServiceState {
            runs_total,
            run_failures_total,
            run_time_total_ms,
            ok_run_time_total_ms,
            ..usage_seed_service(name, 0, 0.0, 0)
        }
    }

    #[test]
    fn seed_from_snapshot_seeds_the_daemons_run_history_per_service() {
        // A client attaching to a daemon that has been running for days reads
        // the whole history immediately — before any post-attach run completes — because the
        // four wire counters land on the card the info view derives every run row from. This is
        // also the *only* seed a TCP attach runs, which is why it carries all four rather than
        // leaving `Total run time` to the local disk backfill.
        let services = vec![
            history_seed_service("web", 659, 36, 4_920_000, 4_380_000),
            history_seed_service("worker", 0, 0, 0, 0),
        ];
        let model = seed_from_snapshot(
            &services,
            "9.9.9",
            &Target::Uds("/tmp/sock".into()),
            None,
            0,
            None,
        );
        let web = &model.cards[0];
        assert_eq!((web.runs, web.fail), (659, 36));
        assert_eq!(web.busy_total, Duration::from_secs(4_920));
        assert_eq!(web.ok_busy_total, Duration::from_secs(4_380));
        // A service with no history on the wire seeds the zeros its placeholders render from.
        let worker = &model.cards[1];
        assert_eq!((worker.runs, worker.fail), (0, 0));
        assert_eq!(worker.busy_total, Duration::ZERO);
        assert_eq!(worker.ok_busy_total, Duration::ZERO);
    }

    #[test]
    fn an_older_daemons_snapshot_seeds_no_history_and_still_accumulates_live() {
        // The four fields are `#[serde(default)]`, so an older daemon's
        // snapshot decodes with none of them and the card degrades to today's client-session
        // numbers — zero at attach, then accumulating from the live fold exactly as before.
        let wire: ServiceState = crate::proto::from_line(
            r#"{"name":"web","state":"armed","busy_ms":0,"tokens":0,"cost":0.0,"turns":0}"#,
        )
        .expect("an older daemon's entry still decodes");
        let mut model = seed_from_snapshot(
            std::slice::from_ref(&wire),
            "9.9.9",
            &Target::Uds("/tmp/sock".into()),
            None,
            0,
            None,
        );
        assert_eq!(
            (
                model.cards[0].runs,
                model.cards[0].fail,
                model.cards[0].busy_total,
                model.cards[0].ok_busy_total,
            ),
            (0, 0, Duration::ZERO, Duration::ZERO),
            "no fields on the wire ⇒ the client-session zero, no fault",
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
                elapsed: Duration::from_secs(45),
            },
            at,
        );
        assert_eq!(model.cards[0].runs, 1, "live runs still count from zero");
        assert_eq!(model.cards[0].ok_busy_total, Duration::from_secs(45));
    }

    #[test]
    fn a_reconnect_restamps_the_run_history_and_live_runs_stack_on_it() {
        // `seed_from_snapshot` IS the reconnect reseed path (the `tokens` argument, applied
        // to the run counters). Seed at 5 runs, reconnect at the daemon's now-larger 9: the card
        // reads 9 — not 5 (a stale seed) and not 14 (a double count). Then a post-attach run
        // stacks *on top of* the seed rather than replacing it, which is what makes the count
        // exactly-once across the attach instant: the daemon only broadcasts a completion after
        // the client registered.
        let target = Target::Uds("/tmp/sock".into());
        let first = vec![history_seed_service("web", 5, 1, 300_000, 240_000)];
        let model = seed_from_snapshot(&first, "9.9.9", &target, None, 0, None);
        assert_eq!(model.cards[0].runs, 5, "the initial attach reads 5");

        let second = vec![history_seed_service("web", 9, 2, 600_000, 480_000)];
        let mut model = seed_from_snapshot(&second, "9.9.9", &target, None, 0, None);
        assert_eq!(
            (
                model.cards[0].runs,
                model.cards[0].fail,
                model.cards[0].busy_total,
                model.cards[0].ok_busy_total,
            ),
            (9, 2, Duration::from_secs(600), Duration::from_secs(480)),
            "a reconnect re-stamps to the daemon's now-larger totals, not 0 and not the sum",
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
            (
                model.cards[0].runs,
                model.cards[0].busy_total,
                model.cards[0].ok_busy_total,
            ),
            (10, Duration::from_secs(660), Duration::from_secs(540)),
            "the live fold stacks on the seed rather than replacing it",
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

    #[test]
    fn top_command_gates_the_operator_subset() {
        // A single-service selection is the 1-member case of the fan-out: `top_command`
        // returns a one-element `Vec` when the op is eligible, else an empty one.
        //
        // An Idle selected card: stop + run now; start is gated out.
        let idle = model_with(vec![card("a", Badge::Idle)]);
        assert_eq!(
            top_command(&Control::StopSelected, &idle).sent(),
            vec![(
                Command::Stop {
                    service: "a".into()
                },
                Some(ServiceEvent::Stopping {
                    service: "a".into()
                })
            )]
        );
        assert_eq!(
            top_command(&Control::RunSelected, &idle).sent(),
            vec![(
                Command::Run {
                    service: "a".into()
                },
                None
            )]
        );
        assert_eq!(top_command(&Control::StartSelected, &idle).sent(), vec![]);
        // A running Idle card restarts through the stop edge.
        assert_eq!(
            top_command(&Control::RestartSelected, &idle).sent(),
            vec![(
                Command::Restart {
                    service: "a".into()
                },
                Some(ServiceEvent::Stopping {
                    service: "a".into()
                })
            )]
        );

        // A Stopped selected card: start runs with a `Starting` edge; restart re-arms
        // with no local edge; stop/run are gated out.
        let stopped = model_with(vec![card("a", Badge::Stopped)]);
        assert_eq!(
            top_command(&Control::StartSelected, &stopped).sent(),
            vec![(
                Command::Start {
                    service: "a".into()
                },
                Some(ServiceEvent::Starting {
                    service: "a".into()
                })
            )]
        );
        assert_eq!(
            top_command(&Control::RestartSelected, &stopped).sent(),
            vec![(
                Command::Restart {
                    service: "a".into()
                },
                None
            )]
        );
        assert_eq!(top_command(&Control::StopSelected, &stopped).sent(), vec![]);
        assert_eq!(top_command(&Control::RunSelected, &stopped).sent(), vec![]);

        // Reload is global — it runs regardless of selection (even with no cards).
        assert_eq!(
            top_command(&Control::Reload, &idle).sent(),
            vec![(Command::Reload, None)]
        );
        let empty = model_with(vec![]);
        assert_eq!(
            top_command(&Control::Reload, &empty).sent(),
            vec![(Command::Reload, None)]
        );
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
            m.cards[0].queue = "ops::媒体-gpu".to_string();
            m.cards[0].queue_parallelism = Some(2);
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
                    .map(|(i, b)| card(&format!("lunchbox::デプロイ{i}"), b))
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

    #[test]
    fn top_command_refuses_only_reload_while_quitting() {
        // Once the daemon is
        // draining, the global Reload resolves to an empty `Vec` — the restart reads the
        // config anyway — while the service verbs follow card eligibility as ever: a quit
        // serves them per service, and the daemon answers the ones it will not serve.
        let mut model = model_with(vec![card("a", Badge::Stopped)]);
        model.begin_quitting(Instant::now());
        assert!(model.is_quitting());
        assert_eq!(top_command(&Control::Reload, &model).sent(), vec![]);
        // …and the *display* side reads the refusal from the same predicate, so the key the
        // footer and `?` legend stop advertising during a drain is exactly this one — one
        // source of truth, not two lists that can drift.
        assert!(afkd_tui::quitting_refuses(&Control::Reload));
        // A `Stopped` card `can_start()`, so `s` reaches the wire with its optimistic edge.
        assert_eq!(
            top_command(&Control::StartSelected, &model).sent(),
            vec![(
                Command::Start {
                    service: "a".into()
                },
                Some(ServiceEvent::Starting {
                    service: "a".into()
                })
            )],
        );
        // The controls a drain leaves alone: every service verb, the force-emit second
        // press, detaching, answering a modal, a pure selection/filter intent, a terminal
        // resize, an idle tick. None may be hidden from the legend.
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
    }

    #[test]
    fn top_command_fans_out_over_a_group_skipping_ineligible_members() {
        // A selected group header fans one per-service command out to every *eligible*
        // member, in `visible_cards` (config) order, dropping the rest (ADR-0064).
        let m = grouped_model(vec![
            card("a", Badge::Idle),
            card("b", Badge::Idle),
            card("c", Badge::Crashed),
        ]);
        assert_eq!(
            top_command(&Control::StopSelected, &m).sent(),
            vec![
                (
                    Command::Stop {
                        service: "a".into()
                    },
                    Some(ServiceEvent::Stopping {
                        service: "a".into()
                    })
                ),
                (
                    Command::Stop {
                        service: "b".into()
                    },
                    Some(ServiceEvent::Stopping {
                        service: "b".into()
                    })
                ),
            ]
        );
        assert_eq!(
            top_command(&Control::RunSelected, &m).sent(),
            vec![
                (
                    Command::Run {
                        service: "a".into()
                    },
                    None
                ),
                (
                    Command::Run {
                        service: "b".into()
                    },
                    None
                ),
            ]
        );

        let m = grouped_model(vec![
            card("a", Badge::Idle),
            card("b", Badge::Stopped),
            card("c", Badge::Crashed),
        ]);
        assert_eq!(
            top_command(&Control::StartSelected, &m).sent(),
            vec![
                (
                    Command::Start {
                        service: "b".into()
                    },
                    Some(ServiceEvent::Starting {
                        service: "b".into()
                    })
                ),
                (
                    Command::Start {
                        service: "c".into()
                    },
                    Some(ServiceEvent::Starting {
                        service: "c".into()
                    })
                ),
            ]
        );

        // `Stopping` is the one badge every verb refuses: a `Starting` card takes `x`/`r`.
        let m = grouped_model(vec![card("a", Badge::Stopping), card("b", Badge::Stopping)]);
        assert_eq!(top_command(&Control::StopSelected, &m).sent(), vec![]);
        assert_eq!(top_command(&Control::StartSelected, &m).sent(), vec![]);
        assert_eq!(top_command(&Control::RunSelected, &m).sent(), vec![]);
        assert_eq!(top_command(&Control::RestartSelected, &m).sent(), vec![]);
    }

    #[test]
    fn dispatch_stop_writes_one_command_and_folds_the_edge() {
        let mut model = model_with(vec![card("a", Badge::Idle)]);
        let mut recorded: Vec<proto::Command> = Vec::new();
        {
            let mut writer = record_commands(&mut recorded);
            let d = dispatch_top_control(
                Ok(Control::StopSelected),
                &mut model,
                &mut writer,
                Instant::now(),
                &mut ViewState::default(),
            );
            assert_eq!(d.step, Step::Continue);
            assert!(d.redraw, "a real transition redraws");
        }
        assert_eq!(
            recorded,
            vec![Command::Stop {
                service: "a".into()
            }]
        );
        // The optimistic `Stopping` edge folded onto the card.
        assert_eq!(model.selected_card().unwrap().badge, Badge::Stopping);
    }

    #[test]
    fn a_second_stop_on_a_stopping_card_opens_the_modal_without_writing() {
        // The `x x` gesture (ADR-0026): a `StopSelected` whose selected card is already
        // `Stopping` opens the force-stop confirm modal instead of writing another `Stop`.
        let mut model = model_with(vec![card("a", Badge::Stopping)]);
        let mut recorded: Vec<proto::Command> = Vec::new();
        {
            let mut writer = record_commands(&mut recorded);
            let d = dispatch_top_control(
                Ok(Control::StopSelected),
                &mut model,
                &mut writer,
                Instant::now(),
                &mut ViewState::default(),
            );
            assert_eq!(d.step, Step::Continue);
            assert!(d.redraw, "opening the modal repaints");
        }
        assert!(recorded.is_empty(), "the second x writes no wire command");
        assert!(model.is_confirming(), "the modal is up");
        let pending = model.pending_confirm().expect("modal is up");
        assert_eq!(pending.verb, ConfirmVerb::Force);
        assert_eq!(pending.targets, ["a".to_string()]);
    }

    #[test]
    fn a_first_stop_on_a_live_card_still_writes_stop_not_the_modal() {
        // The first `x` on a live Idle/Busy card is unchanged — it writes `Stop` and never
        // opens the modal (only a `Stopping` target does).
        let mut model = model_with(vec![card("a", Badge::Idle)]);
        let mut recorded: Vec<proto::Command> = Vec::new();
        {
            let mut writer = record_commands(&mut recorded);
            dispatch_top_control(
                Ok(Control::StopSelected),
                &mut model,
                &mut writer,
                Instant::now(),
                &mut ViewState::default(),
            );
        }
        assert_eq!(
            recorded,
            vec![Command::Stop {
                service: "a".into()
            }]
        );
        assert!(!model.is_confirming(), "a live card opens no modal");
    }

    #[test]
    fn confirming_the_force_fans_out_force_and_closes_the_modal() {
        // The confirm `y` on a force verb: `ConfirmAccepted` synthesizes `ForceConfirmed`, so
        // one `Command::Abandon` per captured `Stopping` target, the modal then closed. No
        // optimistic edge — the poisoned Crashed settles from the event.
        let mut model = model_with(vec![card("a", Badge::Stopping)]);
        model.request_confirm(ConfirmVerb::Force, vec!["a".into()]);
        let mut recorded: Vec<proto::Command> = Vec::new();
        {
            let mut writer = record_commands(&mut recorded);
            let d = dispatch_top_control(
                Ok(Control::ConfirmAccepted),
                &mut model,
                &mut writer,
                Instant::now(),
                &mut ViewState::default(),
            );
            assert_eq!(d.step, Step::Continue);
        }
        assert_eq!(
            recorded,
            vec![Command::Abandon {
                service: "a".into()
            }]
        );
        assert!(!model.is_confirming(), "confirming closes the modal");
    }

    #[test]
    fn cancelling_the_confirm_closes_the_modal_without_writing() {
        // The confirm `n`/`Esc`: dismiss, nothing on the wire.
        let mut model = model_with(vec![card("a", Badge::Stopping)]);
        model.request_confirm(ConfirmVerb::Force, vec!["a".into()]);
        let mut recorded: Vec<proto::Command> = Vec::new();
        {
            let mut writer = record_commands(&mut recorded);
            dispatch_top_control(
                Ok(Control::ConfirmCancelled),
                &mut model,
                &mut writer,
                Instant::now(),
                &mut ViewState::default(),
            );
        }
        assert!(recorded.is_empty(), "cancel writes nothing");
        assert!(!model.is_confirming(), "cancel closes the modal");
    }

    #[test]
    fn a_group_force_confirm_fans_out_only_to_stopping_members() {
        // Decision 5: a group `ForceConfirmed` writes one `Force` per **Stopping** member and
        // skips the rest (a mixed group forces only the stuck ones).
        let model = grouped_model(vec![
            card("a", Badge::Stopping),
            card("b", Badge::Idle),
            card("c", Badge::Stopping),
        ]);
        let commands = top_command(&Control::ForceConfirmed, &model).sent();
        assert_eq!(
            commands.into_iter().map(|(c, _)| c).collect::<Vec<_>>(),
            vec![
                Command::Abandon {
                    service: "a".into()
                },
                Command::Abandon {
                    service: "c".into()
                },
            ],
            "only the Stopping members are forced"
        );
    }

    #[test]
    fn a_group_t_with_one_eligible_member_runs_instantly_no_modal() {
        // The common path stays instant: a group whose only idle member is `a` (the rest
        // running/stopped) runs that one service on the first `t` — no confirm, no extra key.
        let mut model = grouped_model(vec![
            card("a", Badge::Idle),
            card("b", Badge::Busy),
            card("c", Badge::Stopped),
        ]);
        let mut recorded: Vec<proto::Command> = Vec::new();
        {
            let mut writer = record_commands(&mut recorded);
            dispatch_top_control(
                Ok(Control::RunSelected),
                &mut model,
                &mut writer,
                Instant::now(),
                &mut ViewState::default(),
            );
        }
        assert_eq!(
            recorded,
            vec![Command::Run {
                service: "a".into()
            }],
            "the single eligible member runs at once"
        );
        assert!(!model.is_confirming(), "one eligible member opens no modal");
    }

    #[test]
    fn a_group_t_with_two_eligible_members_opens_the_run_confirm_without_writing() {
        // The gate: a group `t` that would run >1 idle member writes nothing and opens the
        // run confirm, capturing the exact post-gate names and the skipped count.
        let mut model = grouped_model(vec![
            card("a", Badge::Idle),
            card("b", Badge::Idle),
            card("c", Badge::Busy),
        ]);
        let mut recorded: Vec<proto::Command> = Vec::new();
        {
            let mut writer = record_commands(&mut recorded);
            let d = dispatch_top_control(
                Ok(Control::RunSelected),
                &mut model,
                &mut writer,
                Instant::now(),
                &mut ViewState::default(),
            );
            assert_eq!(d.step, Step::Continue);
            assert!(d.redraw, "opening the modal repaints");
        }
        assert!(recorded.is_empty(), "the first t writes no run");
        assert!(model.is_confirming(), "the run modal is up");
        let pending = model.pending_confirm().expect("modal is up");
        assert_eq!(pending.verb, ConfirmVerb::Run { skipped: 1 });
        assert_eq!(pending.targets, ["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn confirming_the_run_fans_out_run_to_the_listed_set_and_closes() {
        // The confirm `y` on a run verb: `ConfirmAccepted` synthesizes `RunSelected`, writing
        // one `Command::Run` per eligible member, then closing the modal.
        let mut model = grouped_model(vec![
            card("a", Badge::Idle),
            card("b", Badge::Idle),
            card("c", Badge::Busy),
        ]);
        dispatch_top_control(
            Ok(Control::RunSelected),
            &mut model,
            &mut |_| Ok(()),
            Instant::now(),
            &mut ViewState::default(),
        );
        assert!(model.is_confirming(), "the modal is up before y");
        let mut recorded: Vec<proto::Command> = Vec::new();
        {
            let mut writer = record_commands(&mut recorded);
            dispatch_top_control(
                Ok(Control::ConfirmAccepted),
                &mut model,
                &mut writer,
                Instant::now(),
                &mut ViewState::default(),
            );
        }
        assert_eq!(
            recorded,
            vec![
                Command::Run {
                    service: "a".into()
                },
                Command::Run {
                    service: "b".into()
                },
            ],
            "y runs exactly the listed set"
        );
        assert!(!model.is_confirming(), "y closes the modal");
    }

    #[test]
    fn the_run_confirm_lists_exactly_the_dispatched_set_with_skipped() {
        // The confirmed set == the dispatched set: the captured names equal the service names
        // `top_command` produces from the same `can_run` gate, and `skipped` == the members
        // that gate dropped.
        let mut model = grouped_model(vec![
            card("a", Badge::Idle),
            card("b", Badge::Stopped),
            card("c", Badge::Idle),
            card("d", Badge::Busy),
        ]);
        let dispatched: Vec<String> = top_command(&Control::RunSelected, &model)
            .sent()
            .into_iter()
            .filter_map(|(command, _)| match command {
                Command::Run { service } => Some(service),
                _ => None,
            })
            .collect();
        dispatch_top_control(
            Ok(Control::RunSelected),
            &mut model,
            &mut |_| Ok(()),
            Instant::now(),
            &mut ViewState::default(),
        );
        let pending = model.pending_confirm().expect("modal is up");
        assert_eq!(
            pending.targets, dispatched,
            "the modal lists exactly the dispatched set"
        );
        assert_eq!(
            pending.verb,
            ConfirmVerb::Run { skipped: 2 },
            "skipped == the ineligible members (b stopped, d busy)"
        );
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
        dispatch_top_control(
            Ok(Control::RunSelected),
            &mut model,
            &mut |_| Ok(()),
            Instant::now(),
            &mut ViewState::default(),
        );
        let pending = model.pending_confirm().expect("modal is up");
        assert_eq!(
            pending.targets, dispatched,
            "the confirm lists only the filtered members"
        );
        assert_eq!(pending.verb, ConfirmVerb::Run { skipped: 0 });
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

    /// Dispatch `control` against `model` with a recording writer, returning what reached
    /// the wire — the fan-out confirm tests below each need "what did this keystroke write",
    /// several times over the same model.
    fn dispatch_recording(control: Control, model: &mut DashboardModel) -> Vec<proto::Command> {
        dispatch_at(control, model, Instant::now()).1
    }

    /// [`dispatch_recording`] at a **bound** `now`, also handing back the loop outcome — the
    /// ack tests read `model.flash_message(now)` at the very instant the keystroke was
    /// handled, and one of them asserts the gated no-op repaints nothing.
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

    /// A selected single-row model over one card, for the ack tests. The name is a real
    /// namespaced service with a wide-glyph leaf: the flash names it verbatim, so a
    /// placeholder `a` would only re-encode the blind spot.
    fn selected_row(badge: Badge) -> DashboardModel {
        let mut model = model_with(vec![card("lunchbox::デプロイ", badge)]);
        model.apply_intent(UiIntent::SelectFirst);
        model
    }

    #[test]
    fn running_a_row_acks_in_the_footer_on_the_keystroke() {
        // `[t]` folds no **optimistic** edge on purpose — the client cannot know
        // whether the beat it just woke will claim anything, so there is no honest badge for
        // it to invent locally. The acknowledgement is therefore the footer line, raised in
        // the *same* dispatch that wrote the `Run`, with the row itself untouched. That is
        // no longer the whole story on screen: the daemon answers with its own `Checking`
        // within a beat and the row moves then, on a state the daemon actually observed. The
        // flash stays regardless — it is instant, and a `Run` the gate refuses still needs a
        // word.
        let mut model = selected_row(Badge::Idle);
        model.stamp_next_run("lunchbox::デプロイ", Some(Instant::now()));
        let before = model.cards[0].clone();
        let now = Instant::now();
        let (dispatched, recorded) = dispatch_at(Control::RunSelected, &mut model, now);

        assert_eq!(
            recorded,
            vec![Command::Run {
                service: "lunchbox::デプロイ".into()
            }],
            "the keypress reached the wire"
        );
        assert_eq!(
            model.flash_message(now).as_deref(),
            Some("Running lunchbox::デプロイ"),
            "…and acked itself in the frame that handled it"
        );
        assert!(dispatched.redraw, "the ack is something to paint");
        assert_eq!(
            model.cards[0].badge,
            Badge::Idle,
            "no badge the daemon may never confirm"
        );
        assert_eq!(
            model.cards[0].next_run_at, before.next_run_at,
            "and no countdown moved locally — the daemon's clear owns that"
        );
    }

    #[test]
    fn restarting_acks_whether_or_not_a_badge_moved() {
        // `[r]` on a terminal card re-arms with no local edge and waits on `ServiceArmed`,
        // which the supervisor emits only after `init` returns — so it acks in the footer. On a
        // *running* card the same key folds `Stopping`, and it acks all the same: a badge flip
        // is a row that flickers, not a sentence, and every dispatched batch says it landed.
        for badge in [Badge::Stopped, Badge::Crashed] {
            let mut model = selected_row(badge);
            let now = Instant::now();
            let (_, recorded) = dispatch_at(Control::RestartSelected, &mut model, now);
            assert_eq!(
                recorded,
                vec![Command::Restart {
                    service: "lunchbox::デプロイ".into()
                }],
                "{badge:?}: the re-arm reached the wire"
            );
            assert_eq!(
                model.flash_message(now).as_deref(),
                Some("Restarting lunchbox::デプロイ"),
                "{badge:?}: no edge folded, and the footer acks"
            );
            assert_eq!(model.cards[0].badge, badge, "{badge:?}: the badge held");
        }

        let mut model = selected_row(Badge::Idle);
        let now = Instant::now();
        let (_, recorded) = dispatch_at(Control::RestartSelected, &mut model, now);
        assert_eq!(
            recorded.len(),
            1,
            "a running card restarts through the stop"
        );
        assert_eq!(
            model.cards[0].badge,
            Badge::Stopping,
            "the optimistic edge folded"
        );
        assert_eq!(
            model.flash_message(now).as_deref(),
            Some("Restarting lunchbox::デプロイ"),
            "…and the footer acks beside it"
        );
    }

    #[test]
    fn restart_on_a_poisoned_card_writes_nothing_and_says_why() {
        // The lie the poison gate removes: `[r]` on a force-abandoned card used to dispatch a
        // `Command::Restart` the daemon no-ops, and the ack flashed anyway — so the footer
        // positively asserted `Restarting <name>` for a restart that never happened. Both
        // halves are asserted (the written frames AND the footer), because either alone would
        // still pass a half-fix: nothing is written, and the footer names the poison.
        let mut model = selected_row(Badge::Crashed);
        model.cards[0].poisoned = true;
        let now = Instant::now();
        let (_, recorded) = dispatch_at(Control::RestartSelected, &mut model, now);
        assert!(
            recorded.is_empty(),
            "a poisoned card's restart never reaches the wire; wrote {recorded:?}"
        );
        assert_eq!(
            model.flash_message(now).as_deref(),
            Some("✕ lunchbox::デプロイ was force-abandoned"),
            "…so nothing acks a restart that did not happen, and the refusal says why",
        );
        assert_eq!(
            model.cards[0].badge,
            Badge::Crashed,
            "and the card is untouched"
        );
    }

    #[test]
    fn a_group_run_acks_the_dispatched_count_not_the_selected_one() {
        // A group `[t]` reaches the wire only through the confirm modal's `y`, which
        // re-gates — so the ack must count what was *dispatched*. Four selected, three
        // displayed in the modal (one is `Starting`), and a daemon event flips a fourth to
        // `Busy` while the modal is up: only the post-gate count can produce "Running 2".
        let mut model = grouped_model(vec![
            card("lunchbox::デプロイ", Badge::Idle),
            card("lunchbox::reindex", Badge::Idle),
            card("lunchbox::kanban", Badge::Idle),
            card("lunchbox::warm", Badge::Starting),
        ]);
        let recorded = dispatch_recording(Control::RunSelected, &mut model);
        assert!(recorded.is_empty(), "the first t writes nothing");
        let pending = model.pending_confirm().expect("the run modal is up");
        assert_eq!(pending.targets.len(), 3, "the Starting member is skipped");

        // A run starts on one of the listed members while the operator reads the modal.
        model.apply(
            ServiceEvent::RunStarted {
                service: "lunchbox::kanban".into(),
            },
            Instant::now(),
        );

        let now = Instant::now();
        let (_, recorded) = dispatch_at(Control::ConfirmAccepted, &mut model, now);
        assert_eq!(
            recorded,
            vec![
                Command::Run {
                    service: "lunchbox::デプロイ".into()
                },
                Command::Run {
                    service: "lunchbox::reindex".into()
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
    fn a_group_restart_acks_when_every_member_lacks_an_edge() {
        // A group of terminal members folds no edge anywhere, so the
        // footer is the only acknowledgement and it counts the dispatched set. Mix one running
        // member in and rows start flipping to `Stopping` — the flash stands down.
        let mut all_terminal = grouped_model(vec![
            card("lunchbox::デプロイ", Badge::Stopped),
            card("lunchbox::reindex", Badge::Crashed),
            card("lunchbox::kanban", Badge::Stopped),
        ]);
        dispatch_recording(Control::RestartSelected, &mut all_terminal);
        let now = Instant::now();
        let (_, recorded) = dispatch_at(Control::ConfirmAccepted, &mut all_terminal, now);
        assert_eq!(recorded.len(), 3, "every member re-armed");
        assert_eq!(
            all_terminal.flash_message(now).as_deref(),
            Some("Restarting 3 services")
        );

        let mut mixed = grouped_model(vec![
            card("lunchbox::デプロイ", Badge::Stopped),
            card("lunchbox::reindex", Badge::Crashed),
            card("lunchbox::kanban", Badge::Idle),
        ]);
        dispatch_recording(Control::RestartSelected, &mut mixed);
        let now = Instant::now();
        let (_, recorded) = dispatch_at(Control::ConfirmAccepted, &mut mixed, now);
        assert_eq!(recorded.len(), 3, "all three restart");
        assert_eq!(
            mixed
                .cards
                .iter()
                .filter(|c| matches!(c.badge, Badge::Stopping))
                .count(),
            1,
            "the running member's row flipped"
        );
        assert_eq!(
            mixed.flash_message(now).as_deref(),
            Some("Restarting 3 services"),
            "a moved badge does not stand the ack down"
        );
    }

    #[test]
    fn a_refused_key_says_why_and_a_reload_acks() {
        // No key is swallowed silently any more.
        //
        // (a) A gated no-op: `[t]` on a `Starting` row resolves to no command at all — nothing
        // reaches the wire, and the footer names the state that refused it, so it repaints.
        let mut model = selected_row(Badge::Starting);
        let now = Instant::now();
        let (dispatched, recorded) = dispatch_at(Control::RunSelected, &mut model, now);
        assert!(recorded.is_empty(), "a Starting card cannot run");
        assert!(dispatched.redraw, "the refusal is something to paint");
        assert_eq!(
            model.flash_message(now).as_deref(),
            Some("✕ lunchbox::デプロイ is starting")
        );

        // (b) `Ctrl+R` while the daemon drains — the one verb a drain refuses client-side:
        // nothing reaches the wire, and the refusal reads as one — never as an
        // acknowledgement. A service verb is the daemon's to refuse (ADR-0026, 2026-10-07):
        // `x` on a live card still reaches the wire.
        let mut draining = selected_row(Badge::Idle);
        draining.begin_quitting(Instant::now());
        let now = Instant::now();
        let (dispatched, recorded) = dispatch_at(Control::Reload, &mut draining, now);
        assert!(recorded.is_empty(), "Reload is refused while draining");
        assert!(dispatched.redraw, "the refusal repaints");
        assert_eq!(
            draining.flash_message(now).as_deref(),
            Some("✕ The daemon is shutting down"),
            "a refusal acks nothing"
        );
        let (_, recorded) = dispatch_at(Control::StopSelected, &mut draining, now);
        assert_eq!(
            recorded.len(),
            1,
            "a stop reaches the quitting daemon: {recorded:?}"
        );

        // (c) `Ctrl+R` on a live model reaches the wire and acks the press; the daemon's own
        // `Meta::Reloaded` verdict then takes the line over when it lands.
        let mut live = selected_row(Badge::Idle);
        let now = Instant::now();
        let (_, recorded) = dispatch_at(Control::Reload, &mut live, now);
        assert_eq!(recorded, vec![Command::Reload]);
        assert_eq!(live.flash_message(now).as_deref(), Some("Reloading config"),);
    }

    #[test]
    fn start_stop_and_force_ack_in_the_footer() {
        // `s`/`x` used to acknowledge themselves through the badge flip alone,
        // and the force confirm said nothing at all. Each now posts the confirm modal's
        // `{Verb} {count} {noun}` shape, counting what reached the wire.
        let mut model = selected_row(Badge::Stopped);
        let now = Instant::now();
        let (_, recorded) = dispatch_at(Control::StartSelected, &mut model, now);
        assert_eq!(recorded.len(), 1);
        assert_eq!(
            model.flash_message(now).as_deref(),
            Some("Starting lunchbox::デプロイ")
        );

        let mut model = selected_row(Badge::Idle);
        let (_, recorded) = dispatch_at(Control::StopSelected, &mut model, now);
        assert_eq!(recorded.len(), 1);
        assert_eq!(
            model.flash_message(now).as_deref(),
            Some("Stopping lunchbox::デプロイ")
        );

        // The second `x` raises the force modal; its `y` acks the force by name…
        let (_, recorded) = dispatch_at(Control::StopSelected, &mut model, now);
        assert!(recorded.is_empty(), "the second x only raises the modal");
        let (_, recorded) = dispatch_at(Control::ConfirmAccepted, &mut model, now);
        assert_eq!(
            recorded,
            vec![Command::Abandon {
                service: "lunchbox::デプロイ".into()
            }]
        );
        assert_eq!(
            model.flash_message(now).as_deref(),
            Some("Force-stopping lunchbox::デプロイ")
        );

        // …and over a group, counts only the wedged members it really forced.
        let mut group = grouped_model(vec![
            card("lunchbox::デプロイ", Badge::Stopping),
            card("lunchbox::café_wörker", Badge::Stopping),
            card("lunchbox::reindex", Badge::Idle),
        ]);
        dispatch_recording(Control::StopSelected, &mut group);
        let (_, recorded) = dispatch_at(Control::ConfirmAccepted, &mut group, now);
        assert_eq!(recorded.len(), 2, "only the two wedged members are forced");
        assert_eq!(
            group.flash_message(now).as_deref(),
            Some("Force-stopping 2 stuck services")
        );
    }

    #[test]
    fn every_gate_that_swallows_a_key_says_why() {
        // One row per gate in the card's refusal table, each read
        // off the footer the dispatch actually posted — the refusal comes from the gate that
        // swallowed the key, never from a second predicate.
        let now = Instant::now();
        let refused = |model: &mut DashboardModel, control: Control| {
            let (dispatched, recorded) = dispatch_at(control.clone(), model, now);
            assert!(recorded.is_empty(), "{control:?} wrote {recorded:?}");
            assert!(dispatched.redraw, "{control:?}: a refusal repaints");
            model.flash_message(now).unwrap_or_default()
        };

        for (badge, control, want) in [
            (
                Badge::Idle,
                Control::StartSelected,
                "✕ lunchbox::デプロイ is idle",
            ),
            (
                Badge::Stopped,
                Control::StopSelected,
                "✕ lunchbox::デプロイ is stopped",
            ),
            (
                Badge::Stopped,
                Control::RunSelected,
                "✕ lunchbox::デプロイ is stopped",
            ),
            (
                Badge::Busy,
                Control::RunSelected,
                "✕ lunchbox::デプロイ is busy",
            ),
            (
                Badge::Stopping,
                Control::RestartSelected,
                "✕ lunchbox::デプロイ is stopping",
            ),
        ] {
            let mut model = selected_row(badge);
            assert_eq!(
                refused(&mut model, control.clone()),
                want,
                "{control:?} on {badge:?}"
            );
        }

        // The poison gate names the flag on both of its keys, not the `Crashed` badge.
        for control in [Control::StartSelected, Control::RestartSelected] {
            let mut model = selected_row(Badge::Crashed);
            model.cards[0].poisoned = true;
            assert_eq!(
                refused(&mut model, control),
                "✕ lunchbox::デプロイ was force-abandoned"
            );
        }

        // A group with no eligible member refuses as the group, with the verb it found
        // nothing to do for.
        let mut group = model_with(
            ["lunchbox::nightly::デプロイ", "lunchbox::nightly::reindex"]
                .map(|n| {
                    let mut c = card(n, Badge::Idle);
                    c.group = "lunchbox::nightly".to_string();
                    c
                })
                .to_vec(),
        );
        group.apply_intent(UiIntent::ViewToggle);
        group.apply_intent(UiIntent::GroupCollapseAll);
        group.apply_intent(UiIntent::SelectFirst);
        // Collapsed, the cursor rests on the outermost header, whose subtree is the target.
        assert_eq!(group.selected_group(), Some("lunchbox"));
        assert_eq!(
            refused(&mut group, Control::StartSelected),
            "✕ Nothing in lunchbox to start"
        );
        assert!(!group.is_confirming(), "no modal over an empty set");

        // The lane verbs on a card with no lane name the card.
        let mut solo = lane_board(Some(2));
        select_row(&mut solo, "solo");
        assert_eq!(
            refused(&mut solo, Control::QueueWiden),
            "✕ solo is not on a queue"
        );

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
    fn a_control_no_op_frame_names_what_the_daemon_left() {
        // The line names the badge the revert restored — the one fact the `{ service }` frame
        // leaves — or, for a verb that minted no edge, that there was nothing to do.
        let sink_for = |_: &str| -> Arc<dyn LogSink> { unreachable!("a meta frame mints no sink") };
        let mut sinks: HashMap<String, Arc<dyn LogSink>> = HashMap::new();
        let no_op = || {
            Frame::Meta(Meta::ControlNoOp {
                service: "lunchbox::デプロイ".into(),
            })
        };

        let mut model = selected_row(Badge::Stopped);
        dispatch_recording(Control::StartSelected, &mut model);
        assert_eq!(model.cards[0].badge, Badge::Starting, "the edge folded");
        apply_frame(no_op(), &mut model, &sink_for, &mut sinks);
        assert_eq!(model.cards[0].badge, Badge::Stopped, "and was taken back");
        assert_eq!(
            model.flash_message(Instant::now()).as_deref(),
            Some("✕ lunchbox::デプロイ is already stopped")
        );

        let mut model = selected_row(Badge::Idle);
        dispatch_recording(Control::RunSelected, &mut model);
        apply_frame(no_op(), &mut model, &sink_for, &mut sinks);
        assert_eq!(
            model.flash_message(Instant::now()).as_deref(),
            Some("✕ lunchbox::デプロイ has nothing to do")
        );
    }

    #[test]
    fn a_control_refused_frame_reverts_the_start_and_flashes_why() {
        // ADR-0026 (2026-10-07), through the client's two halves: during a quit `s` on a
        // stopped card still dispatches and folds its edge — the daemon decides per service
        // — and the daemon's refusal folds through `apply_frame`, taking the edge back and
        // flashing its reason.
        let sink_for = |_: &str| -> Arc<dyn LogSink> { unreachable!("a meta frame mints no sink") };
        let mut sinks: HashMap<String, Arc<dyn LogSink>> = HashMap::new();
        let mut model = selected_row(Badge::Stopped);
        model.begin_quitting(Instant::now());
        let recorded = dispatch_recording(Control::StartSelected, &mut model);
        assert_eq!(
            recorded,
            vec![Command::Start {
                service: "lunchbox::デプロイ".into()
            }]
        );
        assert_eq!(model.cards[0].badge, Badge::Starting, "the edge folded");
        apply_frame(
            Frame::Meta(Meta::ControlRefused {
                service: "lunchbox::デプロイ".into(),
                message: "The daemon is shutting down".into(),
            }),
            &mut model,
            &sink_for,
            &mut sinks,
        );
        assert_eq!(model.cards[0].badge, Badge::Stopped, "and was taken back");
        assert_eq!(
            model.flash_message(Instant::now()).as_deref(),
            Some("✕ The daemon is shutting down")
        );
    }

    #[test]
    fn a_lane_at_zero_reads_as_a_pause() {
        // The lane report's one arm, which the keypress path (`-` to zero) and the reload's
        // re-assert both land on: `0` is a declared pause, not a width of nothing.
        let sink_for = |_: &str| -> Arc<dyn LogSink> { unreachable!("a meta frame mints no sink") };
        let mut sinks: HashMap<String, Arc<dyn LogSink>> = HashMap::new();
        let mut model = lane_board(Some(1));
        for (parallelism, want) in [
            (0, "Queue ops::媒体-gpu paused"),
            (1, "Queue ops::媒体-gpu · parallelism set to 1"),
        ] {
            apply_frame(
                Frame::Meta(Meta::QueueParallelism {
                    queue: "ops::媒体-gpu".into(),
                    parallelism,
                }),
                &mut model,
                &sink_for,
                &mut sinks,
            );
            assert_eq!(model.flash_message(Instant::now()).as_deref(), Some(want));
        }
    }

    #[test]
    fn a_daemon_error_frame_flashes_behind_the_refusal_glyph() {
        // The daemon's own sentence, passed through: only the class glyph is the client's.
        let sink_for = |_: &str| -> Arc<dyn LogSink> { unreachable!("a meta frame mints no sink") };
        let mut sinks: HashMap<String, Arc<dyn LogSink>> = HashMap::new();
        let mut model = lane_board(Some(1));
        apply_frame(
            Frame::Meta(Meta::Error {
                message: "Queue ops::ghost does not exist".into(),
            }),
            &mut model,
            &sink_for,
            &mut sinks,
        );
        assert_eq!(
            model.flash_message(Instant::now()).as_deref(),
            Some("✕ Queue ops::ghost does not exist")
        );
    }

    #[test]
    fn a_lost_write_on_a_run_flashes_nothing() {
        // The ack is posted only after every write landed, so a fan-out that died
        // mid-write leaves no "Running 3 services" on screen for a session that just ended.
        let mut model = grouped_model(vec![
            card("lunchbox::デプロイ", Badge::Idle),
            card("lunchbox::reindex", Badge::Idle),
        ]);
        dispatch_recording(Control::RunSelected, &mut model);
        assert!(model.is_confirming(), "the run modal is up before y");

        let now = Instant::now();
        let mut broken = |_: &Frame| -> io::Result<()> {
            Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "daemon went away",
            ))
        };
        let dispatched = dispatch_top_control(
            Ok(Control::ConfirmAccepted),
            &mut model,
            &mut broken,
            now,
            &mut ViewState::default(),
        );
        assert_eq!(dispatched.step, Step::Lost, "a broken write is a lost link");
        assert_eq!(
            model.flash_message(now),
            None,
            "a broken pipe is not an acknowledgement"
        );
    }

    #[test]
    fn a_no_op_outcome_reverts_the_optimistic_badge() {
        // The strand the card was filed for, end to end through the client's two halves:
        // `[s]` writes a `Start` and paints `Starting` optimistically; the daemon no-ops it
        // and — emitting no event of its own — answers with `Meta::ControlNoOp`, which is
        // the only thing that can take the card back out of `Starting`. The mirrored half:
        // a start that really happened settles from its real event, untouched by any of this.
        let mut model = model_with(vec![card("lunchbox::develop", Badge::Crashed)]);
        model.apply_intent(UiIntent::SelectFirst);
        let svc = |m: &DashboardModel| m.cards[0].badge;

        let recorded = dispatch_recording(Control::StartSelected, &mut model);
        assert_eq!(
            recorded,
            vec![Command::Start {
                service: "lunchbox::develop".to_string()
            }],
            "the keypress reached the wire"
        );
        assert_eq!(svc(&model), Badge::Starting, "the optimistic edge folded");

        let sink_for = |_: &str| -> Arc<dyn LogSink> { unreachable!("a meta frame mints no sink") };
        let mut sinks: HashMap<String, Arc<dyn LogSink>> = HashMap::new();
        let repaint = apply_frame(
            Frame::Meta(Meta::ControlNoOp {
                service: "lunchbox::develop".to_string(),
            }),
            &mut model,
            &sink_for,
            &mut sinks,
        );
        assert_eq!(repaint, Repaint::Now, "a lifecycle edge repaints now");
        assert_eq!(
            svc(&model),
            Badge::Crashed,
            "the no-op puts the card back where the press found it"
        );

        // The winning branch is untouched: press again, and the daemon's real `armed` event
        // settles the card `Idle` exactly as before.
        let recorded = dispatch_recording(Control::StartSelected, &mut model);
        assert_eq!(recorded.len(), 1, "the reverted card takes [s] again");
        assert_eq!(svc(&model), Badge::Starting);
        apply_frame(
            Frame::Event(Event::ServiceArmed {
                service: "lunchbox::develop".to_string(),
            }),
            &mut model,
            &sink_for,
            &mut sinks,
        );
        assert_eq!(svc(&model), Badge::Idle, "a real start still settles idle");
    }

    #[test]
    fn a_group_x_over_two_running_members_opens_the_stop_confirm() {
        // `x` on a group header with >1 running member writes nothing and raises the stop
        // confirm, capturing the post-gate names and the ineligible count.
        let mut model = grouped_model(vec![
            card("a", Badge::Idle),
            card("b", Badge::Busy),
            card("c", Badge::Stopped),
        ]);
        let recorded = dispatch_recording(Control::StopSelected, &mut model);
        assert!(recorded.is_empty(), "the first x writes no stop");
        assert!(model.is_confirming(), "the stop modal is up");
        let pending = model.pending_confirm().expect("modal is up");
        assert_eq!(
            pending.verb,
            ConfirmVerb::Stop { skipped: 1 },
            "c is stopped, so it is skipped"
        );
        assert_eq!(pending.targets, ["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn a_group_x_on_a_nested_header_fans_out_over_the_whole_subtree() {
        // ADR-0073: a group operator key on a **nested** header acts on every descendant,
        // not just the services parked directly in that bucket — the confirm lists the whole
        // subtree, and `y` writes one command per listed member. A sibling namespace whose leaf
        // happens to share the name (`ops::api` vs. the root `api`) is untouched.
        let mut cards = vec![
            card("afkd::selfdev::builder", Badge::Idle),
            card("afkd::selfdev::critic", Badge::Busy),
            card("afkd::top", Badge::Idle),
            card("api::solo", Badge::Idle),
        ];
        for (c, group) in cards
            .iter_mut()
            .zip(["afkd::selfdev", "afkd::selfdev", "afkd", "api"])
        {
            c.group = group.to_string();
        }
        let mut model = model_with(cards);
        // The board boots flat (ADR-0066 amendment), where there are no headers to fan out from;
        // flip into the grouped tree this test is about.
        model.apply_intent(UiIntent::ViewToggle);
        model.apply_intent(UiIntent::SelectFirst); // the `afkd` root header
        let recorded = dispatch_recording(Control::StopSelected, &mut model);
        assert!(recorded.is_empty(), "the first x writes no stop");
        let pending = model.pending_confirm().expect("the stop modal is up");
        assert_eq!(
            pending.verb,
            ConfirmVerb::Stop { skipped: 0 },
            "every descendant is stoppable"
        );
        assert_eq!(
            pending.targets,
            [
                "afkd::selfdev::builder".to_string(),
                "afkd::selfdev::critic".to_string(),
                "afkd::top".to_string(),
            ],
            "the whole subtree, two levels deep — and nothing from `api`"
        );
        let recorded = dispatch_recording(Control::ConfirmAccepted, &mut model);
        assert_eq!(recorded.iter().filter_map(command_service).count(), 3);
    }

    #[test]
    fn confirming_the_group_stop_fans_out_stop_and_closes() {
        // `y` on the stop confirm synthesizes `StopSelected`, writing one
        // `Command::Stop` per listed member, then closing the modal.
        let mut model = grouped_model(vec![
            card("a", Badge::Idle),
            card("b", Badge::Busy),
            card("c", Badge::Stopped),
        ]);
        dispatch_recording(Control::StopSelected, &mut model);
        assert!(model.is_confirming(), "the modal is up before y");
        let recorded = dispatch_recording(Control::ConfirmAccepted, &mut model);
        assert_eq!(
            recorded,
            vec![
                Command::Stop {
                    service: "a".into()
                },
                Command::Stop {
                    service: "b".into()
                },
            ],
            "y stops exactly the listed set"
        );
        assert!(!model.is_confirming(), "y closes the modal");
    }

    #[test]
    fn cancelling_the_group_stop_writes_nothing() {
        // `n` dismisses the stop confirm and nothing reaches the wire — "cancel
        // stops none".
        let mut model = grouped_model(vec![card("a", Badge::Idle), card("b", Badge::Busy)]);
        dispatch_recording(Control::StopSelected, &mut model);
        assert!(model.is_confirming(), "the modal is up before n");
        let recorded = dispatch_recording(Control::ConfirmCancelled, &mut model);
        assert!(recorded.is_empty(), "cancelling stops nothing");
        assert!(!model.is_confirming(), "n closes the modal");
    }

    #[test]
    fn group_start_and_restart_over_two_eligible_members_confirm_then_fan_out() {
        // `s` and `r` gate exactly like `x` — the first press writes nothing and raises
        // the verb's own confirm; `y` then writes the two matching commands. Each fixture has
        // two eligible members and one ineligible, so `skipped` is exercised on both verbs.
        let start_fixture = vec![
            card("a", Badge::Stopped),
            card("b", Badge::Crashed),
            card("c", Badge::Idle), // running: cannot start
        ];
        let restart_fixture = vec![
            card("a", Badge::Idle),
            card("b", Badge::Stopped),
            card("c", Badge::Stopping), // draining: gated no-op
        ];
        let cases: [(Control, ConfirmVerb, Vec<CardModel>, Vec<proto::Command>); 2] = [
            (
                Control::StartSelected,
                ConfirmVerb::Start { skipped: 1 },
                start_fixture,
                vec![
                    Command::Start {
                        service: "a".into(),
                    },
                    Command::Start {
                        service: "b".into(),
                    },
                ],
            ),
            (
                Control::RestartSelected,
                ConfirmVerb::Restart { skipped: 1 },
                restart_fixture,
                vec![
                    Command::Restart {
                        service: "a".into(),
                    },
                    Command::Restart {
                        service: "b".into(),
                    },
                ],
            ),
        ];
        for (control, verb, cards, expected) in cases {
            let mut model = grouped_model(cards);
            let recorded = dispatch_recording(control.clone(), &mut model);
            assert!(
                recorded.is_empty(),
                "{control:?}: the first press writes nothing"
            );
            let pending = model.pending_confirm().expect("modal is up");
            assert_eq!(pending.verb, verb, "{control:?}: the verb names the op");
            assert_eq!(pending.targets, ["a".to_string(), "b".to_string()]);
            let recorded = dispatch_recording(Control::ConfirmAccepted, &mut model);
            assert_eq!(
                recorded, expected,
                "{control:?}: y fans out to the listed set"
            );
            assert!(!model.is_confirming(), "{control:?}: y closes the modal");
        }
    }

    #[test]
    fn a_single_eligible_member_and_a_service_row_apply_directly() {
        // The instant path is untouched. A group whose only eligible member is one
        // service, and an individual service row inside a multi-member group, both write on
        // the first press with no modal — for all three verbs. `eligible`/`ineligible` are the
        // badges that verb's gate does and does not take — the `x` row avoiding `Stopping`,
        // which would divert that press to the force arm. `r` refuses only a draining card,
        // so `Stopping` is its ineligible badge (nothing diverts a restart).
        for (control, eligible, ineligible) in [
            (Control::StopSelected, Badge::Idle, Badge::Stopped),
            (Control::StartSelected, Badge::Stopped, Badge::Idle),
            (Control::RestartSelected, Badge::Stopped, Badge::Stopping),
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
    fn x_with_a_stopping_member_still_raises_the_force_confirm() {
        // The arm ordering is load-bearing: the force gate is matched *before* the new
        // fan-out gate, so an `x` whose selection holds a wedged member stays the force
        // confirm (capturing only the `Stopping` ones) rather than a plain group stop.
        let mut model = grouped_model(vec![
            card("a", Badge::Stopping),
            card("b", Badge::Idle),
            card("c", Badge::Busy),
        ]);
        let recorded = dispatch_recording(Control::StopSelected, &mut model);
        assert!(recorded.is_empty(), "the second x writes nothing");
        let pending = model.pending_confirm().expect("modal is up");
        assert_eq!(pending.verb, ConfirmVerb::Force, "the force gate wins");
        assert_eq!(
            pending.targets,
            ["a".to_string()],
            "force captures only the wedged member"
        );
    }

    #[test]
    fn the_group_stop_confirm_lists_exactly_the_dispatched_set_with_skipped() {
        // The confirmed set == the dispatched set — the captured names equal the service
        // names `top_command` produces from the same `can_stop` gate, and `skipped` == the
        // members that gate dropped.
        let mut model = grouped_model(vec![
            card("a", Badge::Idle),
            card("b", Badge::Stopped),
            card("c", Badge::Busy),
            card("d", Badge::Crashed),
        ]);
        let dispatched: Vec<String> = top_command(&Control::StopSelected, &model)
            .sent()
            .into_iter()
            .filter_map(|(command, _)| match command {
                Command::Stop { service } => Some(service),
                _ => None,
            })
            .collect();
        dispatch_recording(Control::StopSelected, &mut model);
        let pending = model.pending_confirm().expect("modal is up");
        assert_eq!(
            pending.targets, dispatched,
            "the modal lists exactly the dispatched set"
        );
        assert_eq!(
            pending.verb,
            ConfirmVerb::Stop { skipped: 2 },
            "skipped == the ineligible members (b stopped, d crashed)"
        );
    }

    #[test]
    fn a_reconnect_snapshot_reseeds_the_poison_and_keeps_start_refused() {
        // Blocking #2 (client half): a re-attach must bring a force-abandoned service back
        // **poisoned** — the snapshot carries `poisoned: true`, `seed_from_snapshot` re-seeds
        // `card.poisoned`, and `command_for_card` still refuses `StartSelected`. Without the
        // persisted field the card would come back a plain re-armable `Crashed`.
        let mut svc = usage_seed_service("web", 0, 0.0, 0);
        svc.state = "crashed".into();
        svc.poisoned = true;
        let model = seed_from_snapshot(
            &[svc],
            "9.9.9",
            &Target::Uds("/tmp/sock".into()),
            None,
            0,
            None,
        );
        let card = &model.cards[0];
        assert_eq!(card.badge, Badge::Crashed, "the coarse state seeds Crashed");
        assert!(card.poisoned, "the reconnect re-seeds the poison bit");
        assert_eq!(
            command_for_card(&Control::StartSelected, card),
            Err(Refusal::Poisoned {
                service: "web".into()
            }),
            "a re-seeded poisoned card still refuses Start"
        );
    }

    #[test]
    fn a_reconnect_snapshot_seeds_a_plain_crashed_service_with_fail_zero() {
        // Durability leg of the orange-diamond AC: a service that crashed while the client was
        // disconnected must come back `Crashed` — and, since a crash is an init fault, not a run
        // failure — with `fail == 0`. The crash leg has to ride the badge: the icon predicate
        // reads `fail > 0 || Crashed`, and the wire's fault counter is the *run* history
        // (`run_failures_total`), which a crash leaves at zero because it left no run dir. The
        // freshly-attached client then renders 🔸 (asserted in the tui crate's `card_icon` 2×2).
        let mut svc = usage_seed_service("web", 0, 0.0, 0);
        svc.state = "crashed".into();
        let model = seed_from_snapshot(
            &[svc],
            "9.9.9",
            &Target::Uds("/tmp/sock".into()),
            None,
            0,
            None,
        );
        let card = &model.cards[0];
        assert_eq!(card.badge, Badge::Crashed, "the coarse state seeds Crashed");
        assert_eq!(
            card.fail, 0,
            "a crash is not a run failure — the counter seeds 0"
        );
        assert!(
            !card.poisoned,
            "a plain crash re-seeds re-armable, not poisoned"
        );
    }

    #[test]
    fn command_for_card_refuses_start_and_restart_on_a_poisoned_card() {
        // Decision 2: a poisoned (force-abandoned) Crashed card refuses `StartSelected` **and**
        // `RestartSelected` — the client never sends a re-arm the daemon would no-op.
        let mut poisoned = card("a", Badge::Crashed);
        poisoned.poisoned = true;
        // The refusal names the flag, not the badge: `Crashed` is a state `s`/`r` take.
        let refused = Err(Refusal::Poisoned {
            service: "a".into(),
        });
        assert_eq!(
            command_for_card(&Control::StartSelected, &poisoned),
            refused
        );
        assert_eq!(
            command_for_card(&Control::RestartSelected, &poisoned),
            refused
        );
        // A plain (non-poisoned) Crashed card still starts and still restarts.
        let plain = card("a", Badge::Crashed);
        assert!(command_for_card(&Control::StartSelected, &plain).is_ok());
        assert!(command_for_card(&Control::RestartSelected, &plain).is_ok());
    }

    #[test]
    fn run_and_force_mint_no_optimistic_edge() {
        // The premise the awaited-verb widening rests on (ADR-0079 §2a): `[t]` and the
        // force confirm dispatch a command and fold **nothing** locally, so the
        // `Meta::ControlNoOp` they now earn has no edge of their own to revert. Asserted
        // beside `[s]`/`[x]`, whose edges are `Some`, so the test cannot pass by every arm
        // returning `None`.
        let idle = card("lunchbox::develop", Badge::Idle);
        let stopping = card("lunchbox::develop", Badge::Stopping);
        let edge = command_for_card;
        assert!(
            matches!(edge(&Control::RunSelected, &idle), Ok((_, None))),
            "`t` sends a run and folds nothing"
        );
        assert!(
            matches!(edge(&Control::ForceConfirmed, &stopping), Ok((_, None))),
            "the force confirm sends a force and folds nothing"
        );
        assert!(
            matches!(
                edge(&Control::StartSelected, &card("a", Badge::Stopped)),
                Ok((_, Some(_)))
            ),
            "`s` still mints its optimistic edge"
        );
        assert!(
            matches!(edge(&Control::StopSelected, &idle), Ok((_, Some(_)))),
            "`x` still mints its optimistic edge"
        );
    }

    #[test]
    fn dispatch_quit_stops_the_loop() {
        let mut model = model_with(vec![card("a", Badge::Idle)]);
        let mut writer = |_: &Frame| -> io::Result<()> { Ok(()) };
        let d = dispatch_top_control(
            Ok(Control::Quit),
            &mut model,
            &mut writer,
            Instant::now(),
            &mut ViewState::default(),
        );
        assert_eq!(d.step, Step::Stop);
    }

    #[test]
    fn dispatch_intent_mutates_selection_without_writing() {
        let mut model = model_with(vec![card("a", Badge::Idle), card("b", Badge::Idle)]);
        let mut recorded: Vec<proto::Command> = Vec::new();
        {
            let mut writer = record_commands(&mut recorded);
            let d = dispatch_top_control(
                Ok(Control::Intent(UiIntent::SelectDown)),
                &mut model,
                &mut writer,
                Instant::now(),
                &mut ViewState::default(),
            );
            assert_eq!(d.step, Step::Continue);
        }
        assert!(recorded.is_empty(), "an intent writes no wire command");
        assert_eq!(
            model.selected_card().unwrap().name,
            "b",
            "the selection moved down a row"
        );
    }

    #[test]
    fn dispatch_reload_writes_a_reload_command() {
        let mut model = model_with(vec![card("a", Badge::Idle)]);
        let mut recorded: Vec<proto::Command> = Vec::new();
        {
            let mut writer = record_commands(&mut recorded);
            dispatch_top_control(
                Ok(Control::Reload),
                &mut model,
                &mut writer,
                Instant::now(),
                &mut ViewState::default(),
            );
        }
        assert_eq!(recorded, vec![Command::Reload]);
    }

    #[test]
    fn dispatch_broken_write_signals_a_lost_connection() {
        // A broken socket write is a *lost connection*, not a quit: it yields `Step::Lost`
        // so the session reconnects (holds the TUI, waits for the daemon) rather than
        // exiting — the mirror of `dispatch_quit_stops_the_loop`, which stays `Step::Stop`.
        let mut model = model_with(vec![card("a", Badge::Idle)]);
        let mut writer = |_: &Frame| -> io::Result<()> { Err(io::Error::other("broken pipe")) };
        let d = dispatch_top_control(
            Ok(Control::StopSelected),
            &mut model,
            &mut writer,
            Instant::now(),
            &mut ViewState::default(),
        );
        assert_eq!(d.step, Step::Lost);
    }

    #[test]
    fn dispatch_group_stop_fans_out_and_folds_every_edge() {
        // A group op writes one per-service command per eligible member and folds each
        // optimistic edge, so every affected row goes transitional at once (ADR-0064). A
        // >1-member group stop is confirm-gated, so the fan-out runs on the accepting `y`.
        let mut model = grouped_model(vec![card("a", Badge::Idle), card("b", Badge::Idle)]);
        dispatch_recording(Control::StopSelected, &mut model);
        assert!(model.is_confirming(), "the group stop is confirm-gated");
        let mut recorded: Vec<proto::Command> = Vec::new();
        {
            let mut writer = record_commands(&mut recorded);
            let d = dispatch_top_control(
                Ok(Control::ConfirmAccepted),
                &mut model,
                &mut writer,
                Instant::now(),
                &mut ViewState::default(),
            );
            assert_eq!(d.step, Step::Continue);
            assert!(d.redraw, "the fan-out mutated state ⇒ redraw");
        }
        assert_eq!(
            recorded,
            vec![
                Command::Stop {
                    service: "a".into()
                },
                Command::Stop {
                    service: "b".into()
                },
            ]
        );
        // Both members folded their optimistic `Stopping` edge.
        for name in ["a", "b"] {
            let card = model.cards.iter().find(|c| c.name == name).unwrap();
            assert_eq!(card.badge, Badge::Stopping, "{name} went transitional");
        }
    }

    #[test]
    fn dispatch_group_stop_lost_on_a_later_write_stops_the_fan_out() {
        // A broken write on *any* of the N commands (here the second) yields `Step::Lost`,
        // so the fan-out aborts and the session reconnects — the group-grain mirror of
        // `dispatch_broken_write_signals_a_lost_connection`. As above, the fan-out is behind
        // the confirm, so the writes happen on the accepting `y`.
        let mut model = grouped_model(vec![card("a", Badge::Idle), card("b", Badge::Idle)]);
        dispatch_recording(Control::StopSelected, &mut model);
        let mut writes = 0;
        let mut writer = |_: &Frame| -> io::Result<()> {
            writes += 1;
            if writes == 2 {
                Err(io::Error::other("broken pipe"))
            } else {
                Ok(())
            }
        };
        let d = dispatch_top_control(
            Ok(Control::ConfirmAccepted),
            &mut model,
            &mut writer,
            Instant::now(),
            &mut ViewState::default(),
        );
        assert_eq!(d.step, Step::Lost);
    }

    #[test]
    fn classify_handshake_rechecks_proto_and_classifies() {
        // A `Welcome` at the current proto attaches, yielding the daemon's version (kept for
        // the header, not dropped); a skewed one is *fatal* (retrying cannot fix a version
        // mismatch — the ADR-0060 §3 re-check on re-attach).
        assert_eq!(
            classify_handshake(Ok(Handshake::Welcome {
                proto: PROTO_VERSION,
                daemon: "9.9.9".into(),
                auth: proto::Auth::None,
            }))
            .expect("a compatible welcome attaches"),
            "9.9.9",
            "the daemon version is captured off the wire, not thrown away"
        );
        let skew = classify_handshake(Ok(Handshake::Welcome {
            proto: PROTO_VERSION + 9,
            daemon: "afkd".into(),
            auth: proto::Auth::None,
        }))
        .expect_err("an incompatible proto is rejected");
        assert!(!skew.retryable, "a proto skew is fatal, not retryable");

        // An explicit reject is fatal and names the refusal.
        let reject = classify_handshake(Ok(Handshake::Reject {
            proto: PROTO_VERSION,
            message: "auth required".into(),
        }))
        .expect_err("a reject is rejected");
        assert!(!reject.retryable);
        assert!(
            reject.message.contains("refused"),
            "the reject message points at the refusal: {}",
            reject.message
        );

        // A read fault mid-handshake is *retryable* — the daemon is simply mid-restart.
        let eof = classify_handshake(Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "daemon closed the connection during the handshake",
        )))
        .expect_err("an EOF is an error");
        assert!(eof.retryable, "a mid-handshake EOF is retryable");
    }

    #[test]
    fn classify_handshake_reads_the_open_and_challenge_shapes() {
        // §6 amendment. An `auth: open` welcome attaches like any other — an unauthenticated
        // TCP endpoint is a real attach, it just says so on the wire.
        assert_eq!(
            classify_handshake(Ok(Handshake::Welcome {
                proto: PROTO_VERSION,
                daemon: "9.9.9".into(),
                auth: proto::Auth::Open,
            }))
            .expect("an open welcome attaches"),
            "9.9.9"
        );
        // A `Challenge` is fatal to the *attach* — redialling password-less cannot fix it —
        // but flagged `challenged`, which is what `run_top` answers with a prompt + one
        // redial instead of an exit.
        let challenge = classify_handshake(Ok(Handshake::Challenge {
            proto: PROTO_VERSION,
        }))
        .expect_err("a challenge is not an attach");
        assert!(challenge.challenged, "the prompt-and-redial signal is set");
        assert!(
            !challenge.retryable,
            "a challenge is not a transport fault to spin on"
        );
        assert_eq!(challenge.message, "the daemon requires a password");
        // Every other classification leaves the flag clear, so nothing else can trip the
        // prompt path.
        for other in [
            classify_handshake(Ok(Handshake::Reject {
                proto: PROTO_VERSION,
                message: "authentication failed".into(),
            })),
            classify_handshake(Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof"))),
        ] {
            assert!(!other.expect_err("an error").challenged);
        }
    }

    #[test]
    fn classify_handshake_stops_fatally_on_an_unknown_reply() {
        // The drift the `Handshake::Unknown` catch-all fixes: a newer daemon's additive
        // handshake variant decodes to `Unknown` and lands here — **fatal**, with a clear
        // reason — rather than failing to deserialize, landing on the `Err` arm, and being
        // classified retryable (an old client spinning in the reconnect loop with a
        // misleading "cannot read the handshake reply").
        let unknown = classify_handshake(Ok(Handshake::Unknown))
            .expect_err("an unrecognised reply is not an attach");
        assert!(!unknown.retryable, "an unknown reply is fatal, not retried");
        assert!(!unknown.challenged);
        assert_eq!(
            unknown.message,
            "unexpected handshake reply from the daemon"
        );
    }

    #[test]
    fn classify_snapshot_accepts_snapshot_and_rejects_others() {
        let services = vec![ServiceState {
            name: "svc".into(),
            state: "armed".into(),
            trigger_label: "interval 1h".into(),
            trigger_detail: "interval · every 1h".into(),
            trigger_fields: Vec::new(),
            confined: false,
            busy_ms: 0,
            group: "afkd.conf".into(),
            icon: String::new(),
            description: String::new(),
            queue: String::new(),
            queue_priority: String::new(),
            queue_parallelism: None,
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
        }];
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
        // The `<ip:port>` arg wins over `top { endpoint }`; the stored password comes
        // from `top { password }` regardless of the address source; no address ⇒ UDS.

        // Arg over config endpoint; stored password carried from config.
        let cfg = config_with_top(Some("cfg-host:1"), Some("s3cret"));
        assert_eq!(
            resolve_target(Some("arg-host:2".into()), Some(&cfg)),
            TargetSpec {
                addr: Some("arg-host:2".into()),
                stored_password: Some("s3cret".into()),
            }
        );

        // No arg ⇒ the configured endpoint, still with the stored password.
        assert_eq!(
            resolve_target(None, Some(&cfg)),
            TargetSpec {
                addr: Some("cfg-host:1".into()),
                stored_password: Some("s3cret".into()),
            }
        );

        // An arg-sourced address still carries the config's stored password (independent).
        let pw_only = config_with_top(None, Some("s3cret"));
        assert_eq!(
            resolve_target(Some("arg-host:2".into()), Some(&pw_only)),
            TargetSpec {
                addr: Some("arg-host:2".into()),
                stored_password: Some("s3cret".into()),
            }
        );

        // No arg, no config ⇒ UDS (no address, no password).
        assert_eq!(
            resolve_target(None, None),
            TargetSpec {
                addr: None,
                stored_password: None,
            }
        );

        // No arg, a `top {}` with only an endpoint ⇒ that endpoint, no stored password (the
        // client will prompt).
        let ep_only = config_with_top(Some("cfg-host:1"), None);
        assert_eq!(
            resolve_target(None, Some(&ep_only)),
            TargetSpec {
                addr: Some("cfg-host:1".into()),
                stored_password: None,
            }
        );
    }

    /// A `top { }` block carrying `entries` as `(key, value, line)` scalars — the shape
    /// [`parse_palette`] reads. The block's own keyword sits on line 1, so a key given
    /// line 0 (the "no line recorded" case) exercises the stamp's fallback. Modelled on
    /// `host::tests::bind_block`.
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

    /// A `top { }` block whose `color` key carries **no** value — what
    /// `top { endpoint "…"; color }` parses to, and the case `SettingsTree::scalar`
    /// words as "expects a single value".
    fn top_block_valueless_color() -> TopSetting {
        use afkd_lang::{SettingsEntry, SettingsTree};
        TopSetting {
            settings: SettingsTree::from_entries(vec![SettingsEntry {
                key: "color".into(),
                line: 7,
                value: None,
                block: None,
            }]),
            line: 1,
        }
    }

    /// The config path every stamp assertion below is written against.
    const CONF: &str = "/tmp/afkd.conf";

    #[test]
    fn parse_palette_defaults_to_ansi_without_the_key() {
        // No block at all, an empty block, and a `top { }` that configures the endpoint but
        // says nothing about colour: all three are today's 16-colour render, silently.
        let empty = top_block(&[]);
        let endpoint_only = top_block(&[("endpoint", "198.51.100.39", 2)]);
        for (what, top) in [
            ("no top block", None),
            ("an empty top block", Some(&empty)),
            ("a top block with no color key", Some(&endpoint_only)),
        ] {
            assert_eq!(
                parse_palette(top, Some(OsStr::new("truecolor")), Path::new(CONF)),
                (Palette::Ansi, None),
                "{what} paints at today's depth, and says nothing"
            );
        }
    }

    #[test]
    fn parse_palette_reads_each_of_the_three_words() {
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
    }

    #[test]
    fn parse_palette_rejects_a_bad_value() {
        // A misspelling is a stamped fault at the key's own line — and a fall back to
        // today's render, not a refusal to start: `top`'s config read is best-effort.
        let top = top_block(&[("endpoint", "198.51.100.39", 2), ("color", "truecolour", 4)]);
        let (depth, message) = parse_palette(Some(&top), None, Path::new(CONF));
        assert_eq!(
            depth,
            Palette::Ansi,
            "a bad value falls back to today's depth"
        );
        let message = message.expect("a bad value is reported");
        assert!(
            message.starts_with("/tmp/afkd.conf:4: "),
            "the fault is stamped with path:line: {message}"
        );
        assert!(
            message.contains("`truecolour`"),
            "the fault quotes the offending word: {message}"
        );
        for legal in ["`ansi`", "`truecolor`", "`auto`"] {
            assert!(
                message.contains(legal),
                "the fault names {legal} as a legal value: {message}"
            );
        }
        assert_eq!(message.lines().count(), 1, "exactly one line: {message}");

        // The near-misses the exact-match grammar refuses on purpose (afkd's own value
        // words are never case-folded, and the lexer hands over a bare token).
        for word in ["Truecolor", "TRUECOLOR", "rgb", "yes", "256color"] {
            let top = top_block(&[("color", word, 4)]);
            let (depth, message) =
                parse_palette(Some(&top), Some(OsStr::new("truecolor")), Path::new(CONF));
            assert_eq!(depth, Palette::Ansi, "`color {word}` is not a depth");
            assert!(
                message.is_some_and(|m| m.contains(&format!("`{word}`"))),
                "`color {word}` is reported"
            );
        }
    }

    #[test]
    fn parse_palette_rejects_a_valueless_color() {
        // A bare `color` is a *different* fault from a misspelling, and keeps the words
        // `SettingsTree::scalar` already uses for it rather than being merged into one
        // vague line.
        let top = top_block_valueless_color();
        let (depth, message) = parse_palette(Some(&top), None, Path::new(CONF));
        assert_eq!(depth, Palette::Ansi);
        let message = message.expect("a valueless key is reported");
        assert_eq!(
            message,
            "/tmp/afkd.conf:7: setting `color` expects a single value"
        );
    }

    #[test]
    fn parse_palette_stamps_the_block_line_when_the_key_has_none() {
        // `line_of` yields 0 for a key with no recorded line; the stamp then points at the
        // `top` keyword itself, so it always names somewhere real (the `bind` rule).
        let top = top_block(&[("color", "truecolour", 0)]);
        let (_, message) = parse_palette(Some(&top), None, Path::new(CONF));
        assert!(
            message.is_some_and(|m| m.starts_with("/tmp/afkd.conf:1: ")),
            "a lineless key stamps the top block's own line"
        );
    }

    /// The resolved address for a CLI arg, with no config in play.
    fn resolved(arg: &str) -> String {
        resolve_target(Some(arg.into()), None)
            .addr
            .expect("an arg is a TCP address")
    }

    #[test]
    fn resolve_target_normalizes_each_address_shape() {
        // One row per shape: the *table* over `with_default_port` is `endpoint.rs`'s
        // (`a_bare_ip_gains_the_default_port` and siblings); what is proven here is that
        // `resolve_target` routes the argument through it at all.
        assert_eq!(
            resolved("198.51.100.39"),
            format!("198.51.100.39:{DEFAULT_TOP_PORT}")
        );
        assert_eq!(resolved("198.51.100.39:9000"), "198.51.100.39:9000");
        assert_eq!(resolved("::1"), format!("[::1]:{DEFAULT_TOP_PORT}"));
        assert_eq!(resolved("orion"), format!("orion:{DEFAULT_TOP_PORT}"));
    }

    #[test]
    fn resolve_target_defaults_the_configured_endpoint_too() {
        // `top { endpoint "198.51.100.39" }` defaults the port the same way — the
        // normalization sits on the resolved address, not on the CLI arm.
        let cfg = config_with_top(Some("198.51.100.39"), Some("s3cret"));
        assert_eq!(
            resolve_target(None, Some(&cfg)),
            TargetSpec {
                addr: Some(format!("198.51.100.39:{DEFAULT_TOP_PORT}")),
                stored_password: Some("s3cret".into()),
            }
        );
        // A configured hostname defaults identically — same seam, no IP-only rule.
        let host_cfg = config_with_top(Some("orion"), Some("s3cret"));
        assert_eq!(
            resolve_target(None, Some(&host_cfg)).addr,
            Some(format!("orion:{DEFAULT_TOP_PORT}"))
        );
        // Precedence is unchanged: the arg still wins, and is itself defaulted.
        assert_eq!(
            resolve_target(Some("::1".into()), Some(&cfg)).addr,
            Some(format!("[::1]:{DEFAULT_TOP_PORT}"))
        );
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

    /// A started `SocketHost` with a TCP endpoint on `127.0.0.1:0` gated by `password`,
    /// seeding one `web` service. Returns the host, its TCP address, the kept-alive control
    /// receiver, and the tempdir (kept alive for the UDS socket).
    fn started_tcp_host(
        password: &str,
    ) -> (
        crate::host::SocketHost,
        String,
        std::sync::mpsc::Receiver<afkd_engine::control::ControlRequest>,
        tempfile::TempDir,
    ) {
        started_tcp_host_auth(crate::host::AuthPolicy::Password(Arc::from(password)))
    }

    /// The [`started_tcp_host`] twin for an endpoint whose `bind` opted out with `password
    /// none` (§6 amendment): bound **unauthenticated**, seeding the same one service.
    fn started_tcp_host_open() -> (
        crate::host::SocketHost,
        String,
        std::sync::mpsc::Receiver<afkd_engine::control::ControlRequest>,
        tempfile::TempDir,
    ) {
        started_tcp_host_auth(crate::host::AuthPolicy::Open)
    }

    /// The shared body of the two, parameterised on how the endpoint authenticates.
    fn started_tcp_host_auth(
        auth: crate::host::AuthPolicy,
    ) -> (
        crate::host::SocketHost,
        String,
        std::sync::mpsc::Receiver<afkd_engine::control::ControlRequest>,
        tempfile::TempDir,
    ) {
        use afkd_engine::control::control_channel;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sock");
        let (sender, rx) = control_channel();
        let seed = vec![ServiceState {
            name: "web".into(),
            state: "armed".into(),
            trigger_label: "interval 1h".into(),
            trigger_detail: "interval · every 1h".into(),
            trigger_fields: Vec::new(),
            confined: false,
            busy_ms: 0,
            group: "afkd.conf".into(),
            icon: String::new(),
            description: String::new(),
            queue: String::new(),
            queue_priority: String::new(),
            queue_parallelism: None,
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
        }];
        let tcp = crate::host::TcpEndpoint {
            listen: "127.0.0.1:0".parse().unwrap(),
            auth,
        };
        let host = crate::host::SocketHost::start(
            &path,
            sender,
            Arc::new(|| {}),
            &seed,
            Some(tcp),
            None,
            None,
        )
        .unwrap();
        let addr = host.tcp_addr().expect("the TCP endpoint bound").to_string();
        (host, addr, rx, dir)
    }

    #[test]
    fn attach_over_tcp_with_the_right_password_seeds() {
        // `attach` over TCP with the right password completes the handshake
        // and yields the seed services — the client↔server password path end to end.
        let (host, addr, _rx, _dir) = started_tcp_host("hunter2");
        let target = Target::Tcp {
            addr,
            password: Some("hunter2".into()),
        };
        let attached = attach(&target).expect("the right password attaches");
        let names: Vec<&str> = attached.services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["web"], "the seed snapshot came over TCP");
        drop(host);
    }

    #[test]
    fn attach_over_tcp_with_a_wrong_password_is_fatal() {
        // A wrong password over TCP is a **fatal** (non-retryable) attach error — a
        // reconnect cannot fix bad auth (the daemon `Reject`s, classified fatal).
        let (host, addr, _rx, _dir) = started_tcp_host("hunter2");
        let target = Target::Tcp {
            addr,
            password: Some("wrong".into()),
        };
        let err = attach(&target).expect_err("a wrong password must not attach");
        assert!(!err.retryable, "bad auth is fatal, not retryable: {err:?}");
        assert!(
            err.message.contains("refused"),
            "the message names the refusal: {}",
            err.message
        );
        drop(host);
    }

    #[test]
    fn attach_over_tcp_without_a_password_is_challenged_not_refused() {
        // §6 amendment, two-sided: the dial-first client sends a password-less `Hello` to a
        // gated endpoint and gets back a `Challenge` — flagged `challenged`, so `run_top`
        // prompts and redials rather than exiting. Distinct from the wrong-password case
        // above, which is still the generic `Reject`.
        let (host, addr, _rx, _dir) = started_tcp_host("hunter2");
        let target = Target::Tcp {
            addr: addr.clone(),
            password: None,
        };
        let err = attach(&target).expect_err("a password-less dial does not attach");
        assert!(err.challenged, "the endpoint asked for a password: {err:?}");
        assert!(!err.retryable);
        // …and the very same target, once the password is folded in, attaches — the exact
        // sequence `run_top` performs after the prompt.
        let target = Target::Tcp {
            addr,
            password: Some("hunter2".into()),
        };
        let attached = attach(&target).expect("the redial with the password attaches");
        let names: Vec<&str> = attached.services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["web"]);
        drop(host);
    }

    #[test]
    fn attach_over_an_open_tcp_endpoint_needs_no_password() {
        // §6 amendment, two-sided: an endpoint whose `bind` wrote `password none` attaches a
        // password-less client straight through — the case where
        // the eager prompt used to extract a secret nobody would ever check.
        let (host, addr, _rx, _dir) = started_tcp_host_open();
        let target = Target::Tcp {
            addr,
            password: None,
        };
        let attached = attach(&target).expect("an open endpoint attaches with no password");
        let names: Vec<&str> = attached.services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["web"], "the seed snapshot came over open TCP");
        drop(host);
    }

    #[test]
    fn attach_over_tcp_arms_keepalive_on_the_streaming_socket() {
        // The never-reconnecting side: the client blocks on `read` with no timeout after the
        // handshake, so a vanished daemon must be surfaced by keepalive. Prove the connection
        // it will block on carries SO_KEEPALIVE.
        let (host, addr, _rx, _dir) = started_tcp_host("hunter2");
        let target = Target::Tcp {
            addr,
            password: Some("hunter2".into()),
        };
        let attached = attach(&target).expect("the right password attaches");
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
                c.queue_parallelism = Some(2);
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

    /// The service each command names, in order.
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

    fn copies(verb: &'static str, ns: &[usize]) -> Vec<(&'static str, String)> {
        ns.iter()
            .map(|n| (verb, format!("selfdev.develop.{n}")))
            .collect()
    }

    #[test]
    fn a_family_row_stop_fans_out_to_every_copy_without_a_confirm() {
        // `x` on the family row stops all three copies at once, as `afkd stop develop` does:
        // one family is one service, so there is no modal, and the ack names the row.
        let mut model = family_row([Badge::Busy, Badge::Idle, Badge::Busy]);
        let now = Instant::now();
        let (_, sent) = dispatch_at(Control::StopSelected, &mut model, now);
        assert_eq!(named(&sent), copies("stop", &[0, 1, 2]));
        assert!(!model.is_confirming());
        assert_eq!(
            model.flash_message(now).as_deref(),
            Some("Stopping selfdev.develop")
        );
        assert!(model.cards[..3].iter().all(|c| c.badge == Badge::Stopping));
        assert_eq!(model.selected_card().unwrap().badge, Badge::Stopping);
    }

    #[test]
    fn a_family_row_restart_and_run_now_reach_every_eligible_copy() {
        let mut model = family_row([Badge::Idle; 3]);
        assert_eq!(
            named(&dispatch_recording(Control::RestartSelected, &mut model)),
            copies("restart", &[0, 1, 2])
        );
        // Run-now is one run per live copy that can take one.
        let mut model = family_row([Badge::Idle; 3]);
        assert_eq!(
            named(&dispatch_recording(Control::RunSelected, &mut model)),
            copies("run", &[0, 1, 2])
        );
        let mut model = family_row([Badge::Idle, Badge::Busy, Badge::Idle]);
        assert_eq!(
            named(&dispatch_recording(Control::RunSelected, &mut model)),
            copies("run", &[0, 2])
        );
        assert!(!model.is_confirming());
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
    fn a_second_stop_on_a_family_forces_only_its_stopping_copies() {
        let mut model = family_row([Badge::Stopping, Badge::Stopping, Badge::Busy]);
        assert!(dispatch_recording(Control::StopSelected, &mut model).is_empty());
        let pending = model.pending_confirm().expect("the force modal is up");
        assert_eq!(pending.verb, ConfirmVerb::Force);
        assert_eq!(
            pending.targets,
            ["selfdev.develop"],
            "the family is listed once"
        );
        assert_eq!(
            named(&dispatch_recording(Control::ConfirmAccepted, &mut model)),
            copies("abandon", &[0, 1])
        );
    }

    #[test]
    fn a_family_with_nothing_eligible_refuses_as_its_row() {
        let mut model = family_row([Badge::Stopped; 3]);
        let now = Instant::now();
        let (_, sent) = dispatch_at(Control::StopSelected, &mut model, now);
        assert!(sent.is_empty());
        assert_eq!(
            model.flash_message(now).as_deref(),
            Some("✕ selfdev.develop is stopped")
        );
        let mut model = family_row([Badge::Crashed; 3]);
        for c in &mut model.cards[..3] {
            c.poisoned = true;
        }
        model.regroup_families();
        let (_, sent) = dispatch_at(Control::StartSelected, &mut model, now);
        assert!(sent.is_empty());
        assert_eq!(
            model.flash_message(now).as_deref(),
            Some("✕ selfdev.develop was force-abandoned")
        );
    }

    #[test]
    fn a_lane_key_on_a_family_row_moves_its_lane_once() {
        let mut model = family_row([Badge::Busy, Badge::Idle, Badge::Idle]);
        assert_eq!(
            dispatch_recording(Control::QueueWiden, &mut model),
            [Command::QueueParallelism {
                queue: "selfdev.gpu".into(),
                parallelism: 3,
            }]
        );
    }
}
