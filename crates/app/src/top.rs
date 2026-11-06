//! The `afkd top` client, the mirror of [`crate::host`]: attach to a daemon's control
//! endpoint, seed the afkd-tui dashboard from the snapshot, fold the event and log stream
//! into it, and send the operator controls back (ADR-0060).
//!
//! A pure observer: `q`/`Ctrl-C` detach without draining the daemon, and a daemon that goes
//! away mid-session leaves a held dashboard that reconnects when it returns, so a restart
//! is survivable. Only no-daemon-at-startup and an incompatible daemon on re-attach exit 1.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use afkd_engine::log::{LogSink, LogStream as EngineLogStream};
use afkd_engine::logclock::StampTime;
use afkd_engine::queue::LaneReading;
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
    self, Command, Event, Frame, Handshake, LaneState, LogStream, Meta, NodeKind, NodeStatus,
    OutSize, ServiceState, Trace, TraceEvent, TraceNode, TraceStamp, PROTO_VERSION,
};
use crate::{default_config_path, socket_path, DefaultConfigPathError, Outcome};

/// Where `afkd top` attaches, resolved once so a reconnect targets the same endpoint.
pub(crate) enum Target {
    /// The local socket at this path; no password (local trust).
    Uds(PathBuf),
    /// A TCP endpoint and its password, if the client has one yet. `None` dials first and
    /// prompts only on a [`Handshake::Challenge`], so an open endpoint is never prompted for.
    Tcp {
        addr: String,
        password: Option<String>,
    },
}

impl Target {
    /// The endpoint label for the header and every diagnostic.
    pub(crate) fn label(&self) -> String {
        match self {
            Self::Uds(path) => path.display().to_string(),
            Self::Tcp { addr, .. } => addr.clone(),
        }
    }

    /// The endpoint to show in the header: the default local socket says nothing, so it
    /// is hidden.
    fn display(&self) -> Option<String> {
        match self {
            Self::Uds(_) => None,
            Self::Tcp { addr, .. } => Some(addr.clone()),
        }
    }

    /// Whether this client can read the daemon's persisted runs itself. A TCP client gets
    /// the tree half as a `Frame::Backfill` burst instead; its log pane still starts empty,
    /// since the log overlap guard is armed from the texts a local backfill pushed.
    fn is_local(&self) -> bool {
        matches!(self, Self::Uds(_))
    }
}

/// The endpoint and stored password `afkd top` resolves before connecting.
#[derive(PartialEq, Eq)]
pub(crate) struct TargetSpec {
    /// The resolved TCP address, or `None` for the local UDS.
    pub(crate) addr: Option<String>,
    /// The stored `top { password }`, used only for a TCP address.
    pub(crate) stored_password: Option<String>,
}

// Leaves out the stored password.
impl std::fmt::Debug for TargetSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TargetSpec")
            .field("addr", &self.addr)
            .finish_non_exhaustive()
    }
}

/// Resolves the endpoint and stored password: the `<host[:port]>` arg wins over
/// `top { endpoint }`, the password is `top { password }` whatever the source. Normalized
/// through [`with_default_port`] here, so the dial and every message name the same
/// `host:port`. Shared with [`crate::control::run_control`] so the verbs cannot drift.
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

/// Resolves the client's palette from its own `top { color }`, `auto` decided against the
/// given `COLORTERM`. Client-local, so a TCP session takes the operator machine's colours.
/// Fail-open, unlike [`crate::host::parse_tcp_endpoint`]: a bad value returns
/// [`Palette::Ansi`] with a message, since a colour is not worth refusing to start over.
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
        crate::setting_stamp(config_path, settings, top.line, key, &problem)
    };
    // `scalar` already words the valueless and block-valued cases distinctly.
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

/// The idle redraw / key-poll tick.
const TICK: Duration = Duration::from_millis(100);

/// How long pre-TUI handshake reads wait, so a stuck daemon cannot hang the client before
/// the dashboard is entered.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a TCP dial waits on one address, so a host that silently drops the attempt fails
/// it in seconds rather than after the kernel's minutes of retries.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// The reconnect probe cadence: fixed, retry-forever, since a restart is seconds-scale and
/// the operator is here to watch this daemon.
const RECONNECT_INTERVAL: Duration = Duration::from_millis(500);

/// A live attachment: the reader past the seed snapshot (streaming reads block), the
/// write half, and the snapshot. Shared by the dashboard and the one-shot control client.
#[derive(Debug)]
pub(crate) struct Attached {
    pub(crate) reader: BufReader<ControlStream>,
    pub(crate) write_half: ControlStream,
    pub(crate) services: Vec<ServiceState>,
    /// How long the daemon had been draining at attach, so a re-attach mid-drain reads it
    /// with its true age.
    pub(crate) quitting_ms: Option<u64>,
    /// The daemon's version from `Welcome`, so the header names the daemon, not the client.
    daemon: String,
    /// The daemon's uptime at attach, on its own clock, so `up` survives a re-attach. `0`
    /// from an older daemon falls the header back to the attach instant.
    daemon_uptime_ms: u64,
    /// The fold state the daemon held at attach, restored so a reconnect keeps its expanded
    /// groups and open peeks. `None` when nobody pushed one (or the daemon restarted).
    view: Option<proto::ViewState>,
    /// The daemon's declared lanes at attach, the one table `afkd queue` and the Queues band
    /// read. `None` from an older daemon.
    pub(crate) lanes: Option<Vec<LaneState>>,
}

/// Why an [`attach`] failed: a retryable transport fault (the daemon is not up yet) or a
/// fatal one (an incompatible proto, a reject). Only the reconnect loop reads the flag.
#[derive(Debug)]
pub(crate) struct AttachError {
    pub(crate) message: String,
    pub(crate) retryable: bool,
    /// What it failed on, for a caller that answers a challenge or words the failure itself.
    pub(crate) fault: AttachFault,
}

/// What an [`attach`] failed on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AttachFault {
    /// Nothing answered at the endpoint.
    Unreachable,
    /// The daemon challenged a password-less `Hello`: fatal like any refusal, but
    /// [`run_top`] answers it by prompting and dialling once more.
    Challenged,
    /// The daemon rejected the handshake, with its own message: a wrong password.
    Rejected(String),
    /// Any other fault of the handshake or the snapshot.
    Other,
}

impl AttachError {
    /// No endpoint to connect to (retryable). A local socket points at how to start a
    /// daemon, a TCP address at `daemon { listen }`.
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
        Self {
            message,
            retryable: true,
            fault: AttachFault::Unreachable,
        }
    }

    /// A transport-level fault: the daemon is not up yet, so keep retrying.
    fn retryable(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: true,
            fault: AttachFault::Other,
        }
    }

    /// A permanent fault (incompatible proto / reject / malformed socket): tear the TUI
    /// down and exit 1 — retrying cannot fix it.
    fn fatal(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: false,
            fault: AttachFault::Other,
        }
    }

    /// The endpoint is password-gated and this dial carried none: [`run_top`] answers it
    /// with a prompt and one redial.
    fn challenged() -> Self {
        Self {
            message: "the daemon requires a password".to_owned(),
            retryable: false,
            fault: AttachFault::Challenged,
        }
    }
}

/// Classifies the handshake reply into the daemon's version. An incompatible proto, a
/// `Reject` or an unexpected reply is fatal (a self-updated daemon may have bumped the
/// proto); a read fault is retryable, since the daemon is mid-restart, not incompatible.
fn classify_handshake(reply: Result<Handshake, io::Error>) -> Result<String, AttachError> {
    match reply {
        Ok(Handshake::Welcome { proto, daemon, .. }) => proto::check_proto(proto)
            .map(|()| daemon)
            .map_err(|err| AttachError::fatal(err.to_string())),
        Ok(Handshake::Reject { message, .. }) => Err(AttachError {
            fault: AttachFault::Rejected(message.clone()),
            ..AttachError::fatal(format!("daemon refused connection: {message}"))
        }),
        Ok(Handshake::Challenge { .. }) => Err(AttachError::challenged()),
        Ok(_) => Err(AttachError::fatal(
            "unexpected handshake reply from the daemon",
        )),
        Err(err) => Err(AttachError::retryable(format!(
            "cannot read the handshake reply: {err}"
        ))),
    }
}

/// What the attach snapshot seeds the model from.
#[derive(Debug)]
struct Seed {
    services: Vec<ServiceState>,
    quitting_ms: Option<u64>,
    uptime_ms: u64,
    view: Option<proto::ViewState>,
    lanes: Option<Vec<LaneState>>,
}

/// Classifies the seed-snapshot frame: any other frame is fatal (a protocol breach), a read
/// fault retryable (the daemon dropped mid-attach).
fn classify_snapshot(reply: Result<Frame, io::Error>) -> Result<Seed, AttachError> {
    match reply {
        Ok(Frame::Meta(Meta::Snapshot {
            services,
            quitting_ms,
            uptime_ms,
            view,
            lanes,
        })) => Ok(Seed {
            services,
            quitting_ms,
            uptime_ms,
            view,
            lanes,
        }),
        Ok(_) => Err(AttachError::fatal("daemon did not send an attach snapshot")),
        Err(err) => Err(AttachError::retryable(format!(
            "cannot read the attach snapshot: {err}"
        ))),
    }
}

/// Connects to the first of `addr`'s resolved addresses that answers within
/// [`CONNECT_TIMEOUT`], so a host that drops the connection attempt bounds the dial.
fn connect_tcp(addr: &str) -> io::Result<TcpStream> {
    let mut last = None;
    for resolved in addr.to_socket_addrs()? {
        match TcpStream::connect_timeout(&resolved, CONNECT_TIMEOUT) {
            Ok(stream) => return Ok(stream),
            Err(err) => last = Some(err),
        }
    }
    Err(last.unwrap_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("{addr} resolves to no address"),
        )
    }))
}

/// Connects, handshakes and reads the seed snapshot, the handshake timeout cleared for
/// streaming. Used at startup, on every reconnect, and by [`crate::control::run_control`].
pub(crate) fn attach(target: &Target) -> Result<Attached, AttachError> {
    let (stream, password) = match target {
        Target::Uds(path) => {
            let stream = UnixStream::connect(path).map_err(|_| AttachError::unreachable(target))?;
            (ControlStream::Uds(stream), None)
        }
        Target::Tcp { addr, password } => {
            let stream = connect_tcp(addr).map_err(|_| AttachError::unreachable(target))?;
            // Streaming reads block with no timeout, so without keepalive a half-open peer
            // would never error and the reconnecting banner would never appear.
            let _ = crate::keepalive::arm_tcp_keepalive(&stream);
            (ControlStream::Tcp(stream), password.clone())
        }
    };
    let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
    let mut write_half = stream
        .try_clone()
        .map_err(|err| AttachError::fatal(format!("cannot use the daemon socket: {err}")))?;
    let mut reader = BufReader::new(stream);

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

    // Streaming reads block from here on: an idle daemon is silent for long stretches.
    let _ = reader.get_ref().set_read_timeout(None);
    Ok(Attached {
        reader,
        write_half,
        services: seed.services,
        quitting_ms: seed.quitting_ms,
        daemon,
        daemon_uptime_ms: seed.uptime_ms,
        view: seed.view,
        lanes: seed.lanes,
    })
}

/// Prompts for the TCP password on stderr with echo off. A non-tty stdin reads with echo,
/// so a piped password still works.
pub(crate) fn prompt_password() -> io::Result<String> {
    use std::io::BufRead as _;

    eprint!("Password: ");
    io::stderr().flush()?;

    let fd = io::stdin().as_raw_fd();
    // On a non-tty this fails and the read keeps its echo.
    // SAFETY: `termios` is a plain C struct, for which all zeroes is a valid value.
    // `tcgetattr` writes into the live `term` and `tcsetattr` only reads `quiet`; both take
    // stdin's fd by value and fail without touching memory when it is not a terminal.
    let saved = unsafe {
        let mut term = std::mem::zeroed::<libc::termios>();
        if libc::tcgetattr(fd, &raw mut term) == 0 {
            let mut quiet = term;
            quiet.c_lflag &= !libc::ECHO;
            libc::tcsetattr(fd, libc::TCSANOW, &raw const quiet);
            Some(term)
        } else {
            None
        }
    };

    let mut line = String::new();
    let read = io::stdin().lock().read_line(&mut line);

    if let Some(term) = saved {
        // SAFETY: `term` is the `termios` that `tcgetattr` filled for this same `fd`, and
        // `tcsetattr` only reads it.
        unsafe {
            libc::tcsetattr(fd, libc::TCSANOW, &raw const term);
        }
    }
    eprintln!();

    read?;
    Ok(line.trim_end_matches(['\r', '\n']).to_owned())
}

/// Attaches to the daemon and drives the dashboard as a pure observer, returning the exit
/// intent: 1 for no daemon at startup or an incompatible one on re-attach, else 0.
///
/// # Errors
///
/// Returns [`DefaultConfigPathError`] when no endpoint is given or configured and the state
/// directory that holds the local socket cannot be named.
pub fn run_top(endpoint: Option<String>) -> Result<Outcome, DefaultConfigPathError> {
    // coverage: effectful (live socket, raw-mode TTY); e2e covers it in crates/cli/tests.
    //
    // The client defaults are best-effort: a load failure means no configured endpoint,
    // not a fatal, and what `top.afkd` could not give is said on plain stderr here.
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
        // Dial first, with the stored password if any: only the daemon knows whether the
        // endpoint is gated, so prompting up front would extract a secret it never wants.
        Some(addr) => Target::Tcp {
            addr,
            password: spec.stored_password,
        },
        None => Target::Uds(socket_path()?),
    };

    // Before any raw-mode entry, so a no-daemon refusal is plain stderr. A `Challenge` is
    // answered rather than reported: prompt, fold the password into the target so every
    // reconnect carries it, and dial once more.
    let first = match attach(&target) {
        Ok(attached) => attached,
        Err(err) if err.fault == AttachFault::Challenged => {
            let Ok(entered) = prompt_password() else {
                eprintln!("afkd top: could not read the password");
                return Ok(Outcome::Failure);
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

    // The shell is RAII-restored on every return and panic; a no-TTY `afkd top` refuses.
    let mut model = attached_model(&first, &target);
    // A bad `top { color }` is reported on plain stderr ahead of the alternate screen and
    // the session runs on 16 colours.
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
    // Both config readers above took `&Config`, so moving it here is clean.
    let keymap = config.map(|c| c.keymap).unwrap_or_default();
    let Ok(mut shell) = Shell::enter(Arc::new(SystemLogClock::new()), keymap, palette) else {
        eprintln!("afkd top requires a terminal");
        return Ok(Outcome::Failure);
    };

    let session = run_session(&mut shell, &mut model, &target, first);
    // Restore the terminal before any stderr, so a fatal line does not land in raw mode.
    drop(shell);
    match session {
        Session::Detached => Ok(Outcome::Success),
        Session::Incompatible(message) => {
            eprintln!("afkd top: {message}");
            Ok(Outcome::Failure)
        }
    }
}

/// How a whole `afkd top` session ended.
enum Session {
    Detached,
    Incompatible(String),
}

/// Drives the dashboard against `first`, and on a mid-session disconnect hold the TUI and
/// reseed from each fresh attach, until the operator quits or a re-attach meets an
/// incompatible daemon. The log-fold channel outlives each attach.
fn run_session(
    shell: &mut Shell,
    model: &mut DashboardModel,
    target: &Target,
    first: Attached,
) -> Session {
    // The tested `afkd-tui` sink sanitizes, stamps and line-splits each `log` frame.
    let (log_sink_for, log_rx) = afkd_tui::log_channel(Arc::new(SystemLogClock::new()));
    // The last fold state pushed to the daemon, re-baselined after every reseed so a state
    // the daemon just handed back is never echoed to it.
    let mut last_view = model.view_state();
    let mut conn = first;
    loop {
        // The reader thread decodes each line to a `Frame`, skips a lone malformed line,
        // and exits on EOF, dropping its `Sender` so the drive loop sees `Disconnected`.
        let Attached {
            reader,
            mut write_half,
            ..
        } = conn;
        let (frame_tx, frame_rx) = mpsc::channel::<Frame>();
        thread::Builder::new()
            .name("afkd-top-read".into())
            .spawn(move || read_loop(reader, &frame_tx))
            .ok();

        // One closure for commands and fold-state pushes: both need the one mutable borrow
        // of the write half. A broken write is a lost connection.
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
            Ended::Quit => return Session::Detached,
            Ended::Disconnected => match await_reconnect(shell, model, target) {
                Reconnect::Quit => return Session::Detached,
                Reconnect::Fatal(message) => return Session::Incompatible(message),
                Reconnect::Attached(attached) => {
                    // Reseed (fresh cards, banner cleared), the run tree and log from disk as
                    // on the initial attach; `TraceTree::open`'s generation guard handles a
                    // restarted daemon's reused node ids. A remote client's backfill arrives
                    // on the fresh connection. The restored fold state re-baselines
                    // `last_view` so it is not echoed straight back.
                    *model = attached_model(&attached, target);
                    last_view = model.view_state();
                    conn = attached;
                }
            },
        }
    }
}

/// The outcome of an `await_reconnect` wait.
enum Reconnect {
    Quit,
    Fatal(String),
    Attached(Attached),
}

/// Holds the TUI while the daemon is away, re-probing every [`RECONNECT_INTERVAL`] until it
/// returns or the operator detaches. The board is frozen by pinning the render clock: every
/// draw, a resize's too, uses the `frozen` instant captured at entry.
fn await_reconnect(shell: &mut Shell, model: &mut DashboardModel, target: &Target) -> Reconnect {
    // coverage: effectful (real shell, live socket); e2e covers the reconnect.
    let frozen = Instant::now();
    model.mark_disconnected();
    let _ = shell.draw(model, frozen);
    // The daemon just left: the first re-probe waits one full interval.
    let mut last_attempt = Instant::now();
    loop {
        let now = Instant::now();
        if shell.heartbeat_due(now) {
            let _ = shell.draw(model, frozen);
        }
        let polled = shell.poll_control(
            TICK,
            // Nothing to force-stop while detached, so `q` always detaches even if a
            // confirm modal was open.
            KeyContext {
                confirm: false,
                ..KeyContext::of(model)
            },
        );
        // Every other key is swallowed: there is no daemon to serve.
        if matches!(polled, Ok(Control::Quit) | Err(_)) {
            return Reconnect::Quit;
        }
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

/// How one drive-loop attach ended; a lost connection routes into [`await_reconnect`].
enum Ended {
    Quit,
    Disconnected,
}

/// The client drive loop: fold the wire event and log stream into the model, paint on
/// change, and dispatch each polled control back over the wire.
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
    // coverage: effectful (real shell); the dispatch decision is `dispatch_top_control`.
    let mut sinks: HashMap<String, Arc<dyn LogSink>> = HashMap::new();
    let mut pending_redraw = true;
    // Every draw reads the held `render_now`, advanced only when a heartbeat bucket rolls,
    // so time cells tick at 1 Hz rather than per keypress: the live twin of the `frozen` pin.
    let mut render_now = Instant::now();
    loop {
        // Each fold says how urgently it wants paint; the burst keeps the most urgent.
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
        // Before `draw`, so it compares against the on-screen frame's bucket.
        render_now = shell.render_clock(render_now, now);
        // The time-derived catch-all; a peeked service's content already moved in-band
        // (`refresh_peek_for`).
        if heartbeat {
            model.refresh_peek();
        }
        // The log pane shows under either focus of the run view.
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

        let polled = shell.poll_control(TICK, KeyContext::of(model));
        let d = dispatch_top_control(&polled, model, writer, now, last_view);
        match d.step {
            Step::Stop => return Ended::Quit,
            Step::Lost => return Ended::Disconnected,
            Step::Continue => {}
        }
        pending_redraw = d.redraw;
    }
}

/// How urgently a folded [`Frame`] wants the board repainted, ordered so a burst folds with
/// `.max()`. Lifecycle edges paint now; in-progress detail is either 1 Hz-quantized already
/// or off-screen outside the run view, so it rides the heartbeat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub(crate) enum Repaint {
    /// Nothing on screen changed.
    #[default]
    None,
    /// In-progress detail: paint in the run view, else let the heartbeat carry it.
    Coalesced,
    /// A state change the operator must see now.
    Now,
}

/// Whether this loop iteration paints: `Coalesced` only in the run view, so a busy
/// service's stream paints the overview at 1 Hz, not the poll's 10 Hz.
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "the bools are the facts the predicate combines, each passed by name at its one call"
)]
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

/// Classifies one inbound [`Event`] (the `ServiceNextRun` re-anchor has its own arm in
/// [`apply_frame`]).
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
        | Event::RunQueueWaiting { .. }
        | Event::RunQueueEntered { .. }
        | Event::RunOk { .. }
        | Event::RunFailed { .. }
        | Event::ServiceError { .. }
        | Event::ServiceCrashed { .. } => Repaint::Now,
        // In-progress detail; the usage stamp's cells redraw with the rest of the row anyway.
        Event::StepEntered { .. } | Event::AgentFinished { .. } => Repaint::Coalesced,
        // Unreachable through this arm, but it shares `apply_frame`'s classifier so the two
        // cannot disagree.
        Event::ServiceNextRun { next_ms, .. } => next_run_repaint(*next_ms),
        Event::Unknown => Repaint::None,
    }
}

/// Classifies a next-run re-anchor by polarity. A clearing (`None`) is the visible half of a
/// poller's run (an Idle badge with a dead countdown is a lie), so it paints now; a live
/// re-anchor is the per-beat stamp the coalescing exists to throttle.
fn next_run_repaint(next_ms: Option<u64>) -> Repaint {
    match next_ms {
        None => Repaint::Now,
        Some(_) => Repaint::Coalesced,
    }
}

/// One wire [`ServiceState`] as a [`ServiceEvent`] `$variant` (`Added` or `Changed`).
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

/// Folds one inbound wire [`Frame`] into the model, returning how urgently it wants paint.
/// Unknown services are ignored throughout.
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
        // A card-field stamp, not a state transition, so it skips the reducer: the live twin
        // of the snapshot seed's anchoring. Above the general `Event` arm so the reducer
        // never sees it.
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
            // The emitting node scopes the line under its run-tree leaf.
            sink.write_line_tagged(engine_stream(log.stream), log.line.as_bytes(), log.node);
            // The line comes back through the sink channel this same iteration, so
            // `log_visible` already states its repaint.
            Repaint::None
        }
        // The proto→engine conversion is the inverse of the host's map.
        Frame::Trace(t) => {
            let (service, event) = trace_to_engine(t);
            model.apply_trace(&service, event);
            Repaint::Coalesced
        }
        // A replayed trace event, the remote client's backfill: the same fold, except history
        // must not restamp the card's last-activity age. `Now`, unlike the live stream: the
        // burst is bounded, so the drain folds it to one paint, and coalescing it would leave
        // a restored peek on its placeholder until the next heartbeat.
        Frame::Backfill(t) => {
            let (service, event) = trace_to_engine(t);
            model.apply_replayed_trace(&service, event);
            Repaint::Now
        }
        // A served `run.log` tail line, the remote client's log backfill. The seam is
        // disarmed during the burst; the `last` line of a busy service arms it from the
        // served texts, so the live replay of the in-progress run folds once. `Now` for the
        // `Backfill` reason.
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
        // The settle event the optimistic edge awaits will never come, so revert the card
        // rather than leave it mid-transition; the reducer posts the refusal.
        Frame::Meta(Meta::ControlNoOp { service }) => {
            model.apply(ServiceEvent::ControlNoOp { service }, Instant::now());
            Repaint::Now
        }
        // A quitting daemon refused a command: revert the optimistic edge and flash why.
        Frame::Meta(Meta::ControlRefused { service, message }) => {
            model.apply(
                ServiceEvent::ControlRefused { service, message },
                Instant::now(),
            );
            Repaint::Now
        }
        // An orphan stopped. No flash: the operator pressed the key.
        Frame::Meta(Meta::Dropped { service }) => {
            model.apply(ServiceEvent::Dropped { service }, Instant::now());
            Repaint::Now
        }
        // An `instances auto` mint, folded like a reload's `added`, then re-sorted so it
        // lands beside its base. No flash: a footer message per mint would be noise.
        Frame::Meta(Meta::Spawned { service, order }) => {
            let now = Instant::now();
            model.apply(card_event!(Added, *service), now);
            model.apply_config_order(&order);
            Repaint::Now
        }
        #[expect(
            clippy::unneeded_field_pattern,
            reason = "the destructure is exhaustive, so a new field does not build until it is handled"
        )]
        Frame::Meta(Meta::Reloaded {
            message,
            // Read only for the line's class: `Failed` kept the previous config and wears
            // the `✕`; `Unknown` (an older daemon) reads as a plain report.
            outcome,
            added,
            changed,
            orphaned,
            adopted,
            dropped,
            stale,
            order,
            // Printed by the one-shot `afkd reload`; the footer flashes the verdict alone.
            warnings: _,
        }) => {
            let now = Instant::now();
            let failed = outcome == proto::ReloadOutcome::Failed;
            model.flash(Notice::Reload { message, failed }, now);
            // The `Added` fold's `Stopped` badge is the terminal truth: a hot reload inserts
            // parked and no `armed` event follows; the operator's `s` arms the add.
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
            // A changed running service is staged, not bounced. The name sets are disjoint,
            // so loop order is immaterial.
            for service in stale {
                model.apply(ServiceEvent::Staled { service }, now);
            }
            for service in dropped {
                model.apply(ServiceEvent::Dropped { service }, now);
            }
            // Last, so a card the `Added` fold appended lands at its config position.
            model.apply_config_order(&order);
            Repaint::Now
        }
        // The flash comes from here, not the send, because the daemon answers with the
        // effective value: a press at either bound flashes what the lane holds, two
        // dashboards agree, and the operator who did not press is told.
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
        // The daemon's lane table, sent only when it changed, so every frame moves the band.
        Frame::Meta(Meta::Lanes { lanes }) => {
            model.set_lanes(lane_readings(&lanes));
            Repaint::Now
        }
        // The daemon host's load, stamped with this client's `Instant` so the layout can age
        // it: under `afkd @host:port top` that is not this machine. `Coalesced` buys no paint
        // between heartbeats, since the run view, the one place it would, has no strip.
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
        // A client attached at the drain edge; a late attacher seeds it from the snapshot.
        Frame::Meta(Meta::Quitting) => {
            model.begin_quitting(Instant::now());
            Repaint::Now
        }
        // Inbound-only frames, the one-shot clients' answers, and unknown types are ignored.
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

/// Reads one line capped at [`proto::MAX_LINE`], as the daemon does: a hostile daemon could
/// otherwise grow the buffer unboundedly with a newline-less line. An over-cap line drains
/// in bounded chunks that each fail to decode.
fn read_capped_line<R: BufRead>(reader: R, line: &mut String) -> io::Result<usize> {
    reader.take(proto::MAX_LINE as u64).read_line(line)
}

/// The reader thread body: forward each decoded [`Frame`], skip a lone malformed line, and
/// exit on EOF, a read error, or a gone receiver. Shared with [`crate::control`].
pub(crate) fn read_loop(mut reader: BufReader<ControlStream>, frames: &mpsc::Sender<Frame>) {
    loop {
        let mut line = String::new();
        match read_capped_line(&mut reader, &mut line) {
            // EOF: the daemon closed the connection, or the read failed.
            Ok(0) | Err(_) => return,
            Ok(_) => {
                if let Ok(frame) = proto::from_line::<Frame>(line.trim_end()) {
                    if frames.send(frame).is_err() {
                        return; // the drive loop is gone
                    }
                }
            }
        }
    }
}

/// The drive loop's control-flow outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// Keeps driving the shell.
    Continue,
    /// Detaches and exits cleanly.
    Stop,
    /// The connection is lost: hold the TUI and reconnect.
    Lost,
}

/// The result of dispatching one polled control: the loop [`Step`] and whether it changed
/// visible state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Dispatched {
    step: Step,
    redraw: bool,
}

/// Whether `control` is refused right now, by the same table the footer reads to stop
/// advertising those keys while quitting.
fn refused_now(model: &DashboardModel, control: &Control) -> bool {
    model.is_quitting() && afkd_tui::quitting_refuses(control)
}

/// One wire command plus the optimistic model edge it folds, if any.
type Dispatch = (Command, Option<ServiceEvent>);

/// What [`top_command`] decided for one key. An enum, so "a refusal exactly when nothing is
/// sent" is the type's, not a convention.
#[derive(Debug, Clone, PartialEq)]
enum TopCommand {
    /// The non-empty batch the key dispatches.
    Send(Vec<Dispatch>),
    /// Nothing is sent, and this gate swallowed the key.
    Refused(Refusal),
}

impl TopCommand {
    /// The batch this decision writes, empty for a refusal. Test-only, so production cannot
    /// drop the refusal on the floor.
    #[cfg(test)]
    fn sent(self) -> Vec<Dispatch> {
        match self {
            Self::Send(batch) => batch,
            Self::Refused(_) => Vec::new(),
        }
    }
}

/// Maps a polled [`Control`] to the wire commands it sends plus each optimistic edge, or the
/// [`Refusal`] the swallowing gate minted. `Reload` is daemon-global; every other verb fans
/// out over [`selected_targets`](DashboardModel::selected_targets), keeping the eligible.
fn top_command(control: &Control, model: &DashboardModel) -> TopCommand {
    // Refuse only the global Reload while draining: a quit serves the service verbs per
    // stop band and answers the rest with `Meta::ControlRefused`.
    if refused_now(model, control) {
        return TopCommand::Refused(Refusal::Draining);
    }
    if matches!(control, Control::Reload) {
        return TopCommand::Send(vec![(Command::Reload, None)]);
    }
    // The lane verbs act on a lane, never a set of services, so a group header is refused.
    // The target is absolute (`current ± 1` off the capacity on screen), so two dashboards
    // converge rather than stack deltas; the daemon clamps and broadcasts. A service whose
    // card carries no capacity reads as the default lane of one. No optimistic edge: the
    // number on screen is always the daemon's.
    if let Control::QueueWiden | Control::QueueNarrow = control {
        // A service row on a lane (`+`/`-`) is read first, then a `Queues` lane row
        // (`h`/`l`).
        let lane = match model.selected_card() {
            Some(card) if !card.queue.is_empty() => {
                Ok((card.queue.clone(), card.queue_capacity.unwrap_or(1)))
            }
            Some(card) => Err(Refusal::NotOnAQueue {
                service: card.name.clone(),
            }),
            None => match (model.selected_queue(), model.selected_group()) {
                (Some((lane, capacity)), _) => Ok((lane.to_owned(), capacity)),
                (None, Some(_)) => Err(Refusal::GroupNotQueue),
                (None, None) => Err(Refusal::NothingSelected),
            },
        };
        let (queue, base) = match lane {
            Ok(lane) => lane,
            Err(refusal) => return TopCommand::Refused(refusal),
        };
        let capacity = match control {
            Control::QueueWiden => base.saturating_add(1),
            _ => base.saturating_sub(1),
        };
        return TopCommand::Send(vec![(Command::QueueCapacity { queue, capacity }, None)]);
    }
    // The returned commands own their names, so the vec holds no borrow of `model`.
    let targets = model.selected_targets();
    if targets.is_empty() {
        return TopCommand::Refused(match model.selected_queue() {
            Some((lane, _)) => Refusal::LaneNotService {
                lane: lane.to_owned(),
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
    // A group header refuses as the group, since its members' reasons differ; a service
    // row passes its card's reason through, a multi-copy family as the one service it shows.
    TopCommand::Refused(
        match (
            model.selected_group(),
            model.selected_card().filter(|c| c.family.is_some()),
            verb_for(control),
        ) {
            (Some(group), _, Some(verb)) => Refusal::NothingInGroup {
                group: group.to_owned(),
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

/// The rows `services` show on, in order, each once: a family is one service, however many
/// copies a key reached.
fn distinct_rows<'a>(
    model: &DashboardModel,
    services: impl Iterator<Item = &'a str>,
) -> Vec<String> {
    let mut rows: Vec<String> = Vec::new();
    for service in services {
        let row = model.row_name(service);
        if !rows.iter().any(|r| r == row) {
            rows.push(row.to_owned());
        }
    }
    rows
}

/// The operator [`Verb`] a fan-out control carries out, for its ack and group refusal.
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

/// The confirm a fan-out key would raise, or `None` when it acts on at most one service (a
/// multi-copy family counts as one). Derived from [`top_command`]'s own output, so the rows
/// shown are the rows dispatched; a refused key yields none.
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
        _ => return None,
    };
    Some((verb, targets))
}

/// Gates one card against a polled operator [`Control`]: the wire command plus optimistic
/// edge, or the [`Refusal`]. The per-badge rule is the one the footer advertises.
fn command_for_card(control: &Control, card: &CardModel) -> Result<Dispatch, Refusal> {
    let name = card.name.clone();
    match control {
        // A poisoned card's leaked thread may still hold the trigger's claim, so no re-arm.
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
        // Only the members wedged in `Stopping`. No optimistic edge: the poisoned `Crashed`
        // settles from the event.
        Control::ForceConfirmed if matches!(card.badge, Badge::Stopping) => {
            Ok((Command::Abandon { service: name }, None))
        }
        Control::RunSelected if card.badge.can_run() => Ok((Command::Run { service: name }, None)),
        // A live service restarts through the stop edge; a draining one is refused, since
        // the supervisor drops the restart. A poisoned card is `Crashed`, so it can only
        // reach the terminal arm below.
        Control::RestartSelected if card.badge.can_stop() => Ok((
            Command::Restart {
                service: name.clone(),
            },
            Some(ServiceEvent::Stopping { service: name }),
        )),
        // …which carries the poison gate: the daemon no-ops it, and with no optimistic edge
        // the ack would assert a restart that never happened.
        Control::RestartSelected
            if matches!(card.badge, Badge::Stopped | Badge::Crashed) && !card.poisoned =>
        {
            Ok((Command::Restart { service: name }, None))
        }
        // A poisoned card is `Crashed`, which `s`/`r` would otherwise take, so name the flag.
        Control::StartSelected | Control::RestartSelected if card.poisoned => {
            Err(Refusal::Poisoned { service: name })
        }
        _ => Err(Refusal::CardState {
            service: name,
            badge: card.badge,
        }),
    }
}

/// The service a per-service wire [`Command`] names — `Reload` and the read-only queries, the
/// global ones, name none (nor does the lane verb, which names a queue, nor an unknown tag).
fn command_service(command: &Command) -> Option<&str> {
    match command {
        Command::Start { service }
        | Command::Stop { service }
        | Command::Run { service }
        | Command::Restart { service }
        | Command::Abandon { service } => Some(service.as_str()),
        Command::Reload
        | Command::Quit
        | Command::Status
        | Command::Runs { .. }
        | Command::Doctor
        | Command::Validate
        | Command::QueueCapacity { .. }
        | Command::Unknown => None,
    }
}

/// The footer acknowledgement one dispatched batch owes the operator, since a badge flip is
/// invisible for a collapsed fan-out. Counted over the dispatched rows, so a key that reached
/// a family's three copies acks `Stopping develop`. `None` for the lane verbs, whose report
/// is the daemon's clamped `Meta::QueueCapacity`.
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

/// Carries out one [`top_command`] decision for both dispatch sites (the operator arm and the
/// confirm's `y`): posts a refusal, or writes the batch, folds each edge and acks. `Err` is
/// a broken write. The ack is posted after the writes, so a fan-out that died mid-write
/// leaves no ack for a session that just ended.
fn dispatch_commands(
    control: &Control,
    decision: TopCommand,
    model: &mut DashboardModel,
    writer: &mut dyn FnMut(&Frame) -> io::Result<()>,
    now: Instant,
) -> io::Result<()> {
    let commands = match decision {
        TopCommand::Send(commands) => commands,
        TopCommand::Refused(refusal) => {
            model.flash(Notice::Refused(refusal), now);
            return Ok(());
        }
    };
    let ack = ack_for(control, &commands, model);
    for (command, edge) in commands {
        writer(&Frame::Command(command))?;
        if let Some(edge) = edge {
            model.apply(edge, now);
        }
    }
    if let Some(notice) = ack {
        model.flash(notice, now);
    }
    Ok(())
}

/// The effectful half of the dispatch: apply one polled control and return the loop
/// [`Step`] and redraw. Afterwards the fold state is pushed as one [`Frame::View`] when it
/// moved, so an expand reaches the daemon on its keystroke, not at a detach a killed
/// connection never makes.
fn dispatch_top_control(
    ctl: &io::Result<Control>,
    model: &mut DashboardModel,
    writer: &mut dyn FnMut(&Frame) -> io::Result<()>,
    now: Instant,
    last_view: &mut ViewState,
) -> Dispatched {
    let redraw = match ctl {
        // A pure observer never drains the daemon. A read error detaches too, so the RAII
        // guard restores the terminal rather than spinning on broken input.
        Ok(Control::Quit) | Err(_) => {
            return Dispatched {
                step: Step::Stop,
                redraw: false,
            }
        }
        // The client is not quitting, so there is no drain frame to gate against.
        Ok(Control::Intent(intent)) => {
            model.apply_intent(*intent);
            true
        }
        // The second `x`: a `Stop` whose selection has a member already wedged in `Stopping`
        // opens the force confirm (the first press sent the `Stop`), listing only those.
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
        // A key reaching more than one service states what it will do and waits for a `y`.
        // After the force arm on purpose: an `x` over a `Stopping` member is the force gate.
        Ok(
            control @ (Control::StartSelected
            | Control::StopSelected
            | Control::RunSelected
            | Control::RestartSelected),
        ) if fanout_confirm(control, model).is_some() => {
            // Recomputed rather than unwrapped (the crate denies `expect`).
            if let Some((verb, targets)) = fanout_confirm(control, model) {
                model.request_confirm(verb, targets);
            }
            true
        }
        // The confirm's `y`: re-gate the pending verb through `top_command`, so a badge that
        // flipped while the modal was up shrinks the dispatched set, never grows it.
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
                // Emitted only while the modal is up; a missing pending is a no-op.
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
            // The modal closed, so the frame moved even when nothing was dispatched.
            true
        }
        Ok(Control::ConfirmCancelled) => {
            model.cancel_confirm();
            true
        }
        // A group key over more than one eligible member was intercepted above.
        Ok(
            control @ (Control::StartSelected
            | Control::StopSelected
            | Control::RunSelected
            | Control::RestartSelected
            | Control::Reload
            // The lane verbs act on one lane, so there is no blast radius to confirm.
            | Control::QueueWiden
            | Control::QueueNarrow),
        ) => {
            // A refused key writes nothing and says why; either way the footer moved. A broken
            // write on any command is a lost connection, not a quit.
            let decision = top_command(control, model);
            if dispatch_commands(control, decision, model, &mut *writer, now).is_err() {
                return Dispatched {
                    step: Step::Lost,
                    redraw: false,
                };
            }
            true
        }
        // `ForceConfirmed` is synthesized inside the `ConfirmAccepted` arm; no key polls it.
        Ok(Control::ForceConfirmed | Control::Continue) => false,
        // The reflow touches neither model nor wire, so the push below is a no-op.
        Ok(Control::Redraw) => true,
    };
    // Deduped, so the keystroke path writes at most one small frame per real fold change.
    // Compared on every control rather than listing the ones that can move the fold, a list
    // that would rot when one is added.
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

/// The model a fresh attach starts from: [`seed_from_snapshot`], then, on a local attach,
/// every service's run tree, peek and log from its latest run, kept or in flight. A TCP client
/// gets the tree as a `Frame::Backfill` burst instead.
fn attached_model(attached: &Attached, target: &Target) -> DashboardModel {
    let mut model = seed_from_snapshot(
        &attached.services,
        &attached.daemon,
        target,
        attached.quitting_ms,
        attached.daemon_uptime_ms,
        attached.view.as_ref(),
        attached.lanes.as_deref().unwrap_or_default(),
    );
    if target.is_local() {
        crate::backfill::backfill_latest_runs(
            &mut model,
            &attached.services,
            &crate::backfill::RunBases::from_env(),
        );
    }
    model
}

/// Seeds the dashboard model from the attach snapshot, on every attach so a self-updated
/// daemon re-seeds cleanly. A draining daemon moves the model straight into `Quitting`,
/// back-dated by the drain's age (the `Meta::Quitting` broadcast is transient), and a held
/// `view` restores the expanded groups and open peeks, here so no call site can skip it.
/// `lanes` is the daemon's lane table the Queues band reads. `pub(crate)` so `crate::parity`
/// drives the real remote seam.
pub(crate) fn seed_from_snapshot(
    services: &[ServiceState],
    daemon: &str,
    target: &Target,
    quitting_ms: Option<u64>,
    daemon_uptime_ms: u64,
    view: Option<&proto::ViewState>,
    lanes: &[LaneState],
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
            card.description.clone_from(&svc.description);
            card.queue.clone_from(&svc.queue);
            // The level and the live capacity, so a client attaching after somebody's `+`
            // steps from the runtime number, not the declared one.
            card.queue_priority.clone_from(&svc.queue_priority);
            card.queue_capacity = svc.queue_capacity;
            // A run whose block waits on a lane at attach reads `Queued (waiting on …)`.
            card.waiting_on = svc.waiting_on.clone().unwrap_or_default();
            // The reconcile markers ride the snapshot, so a cold attach and a reconnect light
            // them too, not only a client attached at the reload instant.
            card.orphan = svc.orphan;
            card.stale = svc.stale;
            card.badge = badge_from_state(&svc.state);
            // So a reconnect brings a force-abandoned service back poisoned, not re-armable.
            card.poisoned = svc.poisoned;
            // Render-unused since the `~` sigil went; kept plumbed for a poller view.
            card.is_poller = svc.is_poller;
            // The daemon's session totals, re-stamped on every re-attach. The daemon only
            // broadcasts a finish or completion after the client registered (host `emit`'s
            // lock), so the live folds add on top with no double-count. The ok-run count is
            // `runs - fail`.
            card.tokens_total = svc.tokens;
            card.cost_total = svc.cost;
            card.turns_total = svc.turns;
            card.runs = svc.runs_total;
            card.fail = svc.run_failures_total;
            card.busy_total = Duration::from_millis(svc.run_time_total_ms);
            card.ok_busy_total = Duration::from_millis(svc.ok_run_time_total_ms);
            // Re-anchored on the client's own clock, so `Next` counts down skew-free. After
            // the direct badge set, since `enter` would clear it.
            card.next_run_at = svc
                .next_ms
                .and_then(|ms| now.checked_add(Duration::from_millis(ms)));
            // Back-dated to the run's real start; an older daemon sends no `busy_ms`, so the
            // elapsed counts from the attach instant.
            if svc.busy_ms > 0 {
                card.in_flight_since = now
                    .checked_sub(Duration::from_millis(svc.busy_ms))
                    .or(Some(now));
            } else if matches!(card.badge, Badge::Busy) {
                card.in_flight_since = Some(now);
            }
            // For every service, busy included, so a group's rollup age is right on attach.
            // `checked_sub` saturates near process boot.
            card.last_activity_at = svc
                .last_activity_ms
                .and_then(|ms| now.checked_sub(Duration::from_millis(ms)));
            // So an hour in `Stopping` reads that hour on attach. After the direct badge set,
            // since `enter` would re-stamp it; `seed` fills the attach instant for `None`.
            card.state_entered_at = svc
                .state_ms
                .and_then(|ms| now.checked_sub(Duration::from_millis(ms)));
            card
        })
        .collect();
    // `model.started` stays the attach instant; only the header `up` back-dates.
    let mut model = DashboardModel::seed(target.label(), now, cards);
    // `seed` stores the label unconditionally; the header hides the default local socket.
    model.target = target.display();
    let civil = SystemWallClock.civil_now("");
    let started_tod =
        u32::from(civil.hour) * 3600 + u32::from(civil.minute) * 60 + u32::from(civil.second);
    model.started_tod = started_tod;
    // A duration on the daemon's own clock, so a skewed remote's wall clock never enters.
    // `0` from an older daemon falls back to the attach instant.
    model.up_since = now
        .checked_sub(Duration::from_millis(daemon_uptime_ms))
        .unwrap_or(now);
    daemon.clone_into(&mut model.version);
    model.set_lanes(lane_readings(lanes));
    // Back-dated on the client's clock as `up_since` is.
    if let Some(quitting_ms) = quitting_ms {
        model.begin_quitting(
            now.checked_sub(Duration::from_millis(quitting_ms))
                .unwrap_or(now),
        );
    }
    // After `begin_quitting`, which resets the view mode but not the fold sets, so a
    // re-attach mid-drain keeps both. It replaces `seed`'s boot expansion; names since
    // dropped are inert.
    if let Some(view) = view {
        model.restore_view_state(&view_from_wire(view));
    }
    model
}

/// The wire's lane table as the model holds it, in the daemon's order.
pub(crate) fn lane_readings(lanes: &[LaneState]) -> Vec<LaneReading> {
    lanes
        .iter()
        .map(|lane| LaneReading {
            name: lane.name.clone(),
            capacity: lane.capacity as usize,
            held: lane.held as usize,
            waiting: lane.waiting as usize,
        })
        .collect()
}

/// The model's view state as its wire twin; both vectors keep `BTreeSet` order.
fn view_to_wire(view: &ViewState) -> proto::ViewState {
    proto::ViewState {
        expanded: view.expanded.clone(),
        peeked: view.peeked.clone(),
        grouped: view.grouped,
        busy_only: view.busy_only,
    }
}

/// The inverse of [`view_to_wire`]. Names are carried verbatim; the model treats an unknown
/// one as inert.
fn view_from_wire(view: &proto::ViewState) -> ViewState {
    ViewState {
        expanded: view.expanded.clone(),
        peeked: view.peeked.clone(),
        grouped: view.grouped,
        busy_only: view.busy_only,
    }
}

/// Maps a coarse wire state label to a [`Badge`]; an unknown one degrades to
/// [`Badge::Idle`].
fn badge_from_state(state: &str) -> Badge {
    match state {
        "starting" => Badge::Starting,
        "busy" => Badge::Busy,
        "queued" => Badge::Queued,
        "checking" => Badge::Checking,
        "stopping" => Badge::Stopping,
        "stopped" => Badge::Stopped,
        "crashed" => Badge::Crashed,
        // `armed`, and an unknown label.
        _ => Badge::Idle,
    }
}

/// Maps a wire [`Event`] to the [`ServiceEvent`] the model folds; an unknown one decodes to
/// nothing, so a newer daemon's event never faults an older client.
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
        Event::RunQueueWaiting { service, queue } => {
            ServiceEvent::RunQueueWaiting { service, queue }
        }
        Event::RunQueueEntered { service } => ServiceEvent::RunQueueEntered { service },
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
        // `ServiceNextRun` is stamped directly in `apply_frame`.
        Event::ServiceNextRun { .. } | Event::Unknown => return None,
    })
}

/// Maps the proto-local [`LogStream`] to the engine's.
fn engine_stream(stream: LogStream) -> EngineLogStream {
    match stream {
        // A future stream stays visible on the neutral channel.
        LogStream::Stdout | LogStream::Unknown => EngineLogStream::Stdout,
        LogStream::Stderr => EngineLogStream::Stderr,
    }
}

/// Splits a wire [`Trace`] frame into its service name and the engine event the client
/// folds. `pub` for the `cli` e2e.
#[must_use]
pub fn trace_to_engine(t: Trace) -> (String, EngineTraceEvent) {
    (t.service, trace_event_to_engine(t.event))
}

/// The proto→engine `TraceEvent` map.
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
        // A `Closed` for id 0 is a no-op: the per-service allocator starts at 1.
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

/// Maps a wire [`TraceNode`] to the engine's; the tree's structure is in the ids, so an
/// unknown kind degrades to a neutral `Cmd` leaf.
fn trace_node_to_engine(node: TraceNode) -> EngineTraceNode {
    EngineTraceNode {
        id: node.id,
        parent: node.parent,
        kind: kind_to_engine(node.kind),
        label: node.label,
        detail: node.detail,
    }
}

/// Maps a wire [`NodeKind`]; an unknown one degrades to `Cmd`.
fn kind_to_engine(kind: NodeKind) -> EngineNodeKind {
    match kind {
        NodeKind::Workflow => EngineNodeKind::Workflow,
        NodeKind::Agent => EngineNodeKind::Agent,
        NodeKind::Cmd | NodeKind::Unknown => EngineNodeKind::Cmd,
        NodeKind::Tool => EngineNodeKind::Tool,
        NodeKind::Sandbox => EngineNodeKind::Sandbox,
        NodeKind::Worktree => EngineNodeKind::Worktree,
        NodeKind::Queue => EngineNodeKind::Queue,
        NodeKind::QueueWait => EngineNodeKind::QueueWait,
        NodeKind::Guard => EngineNodeKind::Guard,
        NodeKind::Parallel => EngineNodeKind::Parallel,
        NodeKind::Repeat => EngineNodeKind::Repeat,
        NodeKind::Sleep => EngineNodeKind::Sleep,
        NodeKind::Fs => EngineNodeKind::Fs,
        NodeKind::Lifecycle => EngineNodeKind::Lifecycle,
        NodeKind::Http => EngineNodeKind::Http,
    }
}

/// Maps a wire [`NodeStatus`]. The engine has no `Unknown` (it is the client's own
/// reconciliation status), so a newer daemon's degrades to a terminal `Failed`.
fn status_to_engine(status: NodeStatus) -> EngineNodeStatus {
    match status {
        NodeStatus::Ok => EngineNodeStatus::Ok,
        NodeStatus::Failed | NodeStatus::Unknown => EngineNodeStatus::Failed,
        NodeStatus::Skipped => EngineNodeStatus::Skipped,
        NodeStatus::Killed => EngineNodeStatus::Killed,
        NodeStatus::Running => EngineNodeStatus::Running,
    }
}

/// Maps a wire [`OutSize`]; an unknown one shows no size.
fn outsize_to_engine(out: OutSize) -> Option<EngineOutSize> {
    Some(match out {
        OutSize::Lines { n } => EngineOutSize::Lines(n),
        OutSize::Bytes { n } => EngineOutSize::Bytes(n),
        OutSize::Diff { added, removed } => EngineOutSize::Diff { added, removed },
        OutSize::Unknown => return None,
    })
}

/// Maps a wire [`TraceStamp`] to the engine's.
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

/// Writes `msg` as one flushed JSONL line.
pub(crate) fn write_frame<W: Write, T: serde::Serialize>(mut w: W, msg: &T) -> io::Result<()> {
    w.write_all(proto::to_line(msg).as_bytes())?;
    w.write_all(b"\n")?;
    w.flush()
}

/// Reads one line and decodes it as `T`; EOF and read faults are plain `io::Error`s.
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
        let mut reader = BufReader::new(io::Cursor::new(wire));

        // (a) The over-cap line is truncated to at most `MAX_LINE` bytes — bounded, not buffered
        // whole.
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
                "Config reloaded · no changes".to_owned(),
            ),
            (ReloadOutcome::Failed, failure, format!("✕ {failure}")),
            (
                ReloadOutcome::Unknown,
                "Config reloaded · 1 added",
                "Config reloaded · 1 added".to_owned(),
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
    /// (nothing fails when a variant becomes unreachable).
    /// Adding a future variant forces a new arm here, in the app crate that must wire it. The
    /// lifecycle group crosses via [`event_to_service_event`]; the reconcile group
    /// (`Added`/`Changed`/`Orphaned`/`Adopted`/`Staled`/`Dropped`) is constructed by
    /// [`apply_frame`]'s `Reloaded` arm; the optimistic group (`Starting`/`Stopping`, and the
    /// `ControlNoOp`/`ControlRefused` that take one back) is minted by the control dispatch
    /// and [`apply_frame`]'s `ControlNoOp`/`ControlRefused` arms.
    // The guard is a *compile-time* check: it is never called, by design, so
    // rustc sees it as dead. Deleting it would let a new `ServiceEvent` variant land unwired.
    #[expect(dead_code, reason = "a compile-time guard, never called")]
    fn every_service_event_is_constructable(e: &ServiceEvent) {
        match e {
            ServiceEvent::Armed { .. }
            | ServiceEvent::Paused { .. }
            | ServiceEvent::Queued { .. }
            | ServiceEvent::Checking { .. }
            | ServiceEvent::CheckDone { .. }
            | ServiceEvent::RunStarted { .. }
            | ServiceEvent::StepEntered { .. }
            | ServiceEvent::RunQueueWaiting { .. }
            | ServiceEvent::RunQueueEntered { .. }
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

    /// Folds `frames` into a seeded model, returning each frame's [`Repaint`] verdict.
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
            HostLoad {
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
        // The lane table is sent only when it changed, and it moves the band, so it paints.
        assert_eq!(
            fold(
                Frame::Meta(Meta::Lanes {
                    lanes: vec![LaneState {
                        name: "ops.重い".into(),
                        capacity: 2,
                        held: 2,
                        waiting: 1,
                        declared: 3,
                    }],
                }),
                &mut model,
            ),
            Repaint::Now
        );
        assert!(
            model.visible_rows().iter().any(|row| matches!(
                row,
                afkd_tui::model::VisibleRow::Queue {
                    lane: "ops.重い",
                    held: 2,
                    waiting: 1,
                    ..
                }
            )),
            "the table folded"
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
            (1, Some("board unreachable · 東京".to_owned())),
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
        let svc = || "デプロイ".to_owned();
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
                afkd_tui::model::VisibleRow::Peek { .. } => "<peek>".to_owned(),
                afkd_tui::model::VisibleRow::Spacer => "<spacer>".to_owned(),
                afkd_tui::model::VisibleRow::QueuesHeader => "<queues>".to_owned(),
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
        // reload that adds it — the path that could append the group past `printouts`. One
        // shared fixture, two surfaces, no hand-written expected row list.
        let all = reloaded_config();
        let order: Vec<String> = all.iter().map(|s| s.name.clone()).collect();
        let target = Target::Uds("/tmp/sock".into());

        let mut booted = seed_from_snapshot(&all, "9.9.9", &target, None, 0, None, &[]);

        let (added, before): (Vec<ServiceState>, Vec<ServiceState>) =
            all.iter().cloned().partition(|s| s.group == "lunchbox");
        let mut reloaded = seed_from_snapshot(&before, "9.9.9", &target, None, 0, None, &[]);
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
        // The client half: the daemon hands back the fold state at attach, and the seed
        // — the one path a reconnect reseeds through — applies it, so the board comes back
        // with the group the operator had open and the peek they were watching. Over the
        // realistic config fixture (nested groups, an emoji member, a bare top-level
        // service), and with one name the config has since dropped riding along.
        //
        // The ADR-0066 amendment rides the same assertion, and the fixture makes it
        // *discriminating*: every service in the snapshot carries a group, so `seed`'s boot
        // expansion would open **both** `afkd` and `lunchbox`, while the restored blob names only
        // `lunchbox`. The board below therefore proves the restore replaced the seed rather than
        // merging with it — `afkd` comes back **collapsed**, which the seed alone would never do.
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
            lanes: None,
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
            &[],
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
            &[],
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
        // The push half: a keystroke that moved the fold, the view (`v`) or the busy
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
                    &Ok(Control::Intent(intent)),
                    &mut model,
                    &mut writer,
                    Instant::now(),
                    &mut last_view,
                );
            }
        }
        let view = |expanded: &[&str], peeked: bool, grouped: bool, busy_only: bool| {
            Frame::View(proto::ViewState {
                expanded: expanded.iter().map(ToString::to_string).collect(),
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
            &Ok(Control::Redraw),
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
            &Ok(Control::StopSelected),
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
            &Ok(Control::ConfirmAccepted),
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

    /// The `Queues` band's rows as `lane c<capacity> h<held> w<waiting>`, in render order.
    fn band(model: &DashboardModel) -> Vec<String> {
        model
            .visible_rows()
            .iter()
            .filter_map(|row| match row {
                afkd_tui::model::VisibleRow::Queue {
                    lane,
                    capacity,
                    held,
                    waiting,
                } => Some(format!("{lane} c{capacity} h{held} w{waiting}")),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_band_counts_a_blocks_hold_and_wait_off_the_snapshots_lanes() {
        // The services as the daemon serves them while `blocker`, on no lane of its own, is
        // mid-run: an earlier `with queue(gpu)` block still holds `gpu`, and its
        // `with queue(重い.heavy)` block waits behind `holder`'s run. No card badge says a
        // block holds or waits, so only the snapshot's lane table can count them.
        let services = vec![
            ServiceState {
                name: "holder".into(),
                state: "busy".into(),
                busy_ms: 4_000,
                queue: "重い.heavy".into(),
                queue_priority: "normal".into(),
                queue_capacity: Some(1),
                ..seed_service()
            },
            ServiceState {
                name: "blocker".into(),
                state: "queued".into(),
                busy_ms: 1_500,
                waiting_on: Some("重い.heavy".into()),
                ..seed_service()
            },
            ServiceState {
                name: "lunchbox.reports_📈_début".into(),
                state: "armed".into(),
                ..seed_service()
            },
        ];
        let lane = |name: &str, capacity, held, waiting| LaneState {
            name: name.to_owned(),
            capacity,
            held,
            waiting,
            declared: capacity,
        };
        let mut model = seed_from_snapshot(
            &services,
            "9.9.9",
            &Target::Uds("/tmp/sock".into()),
            None,
            0,
            None,
            &[lane("gpu", 1, 1, 0), lane("重い.heavy", 1, 1, 1)],
        );
        assert_eq!(band(&model), ["gpu c1 h1 w0", "重い.heavy c1 h1 w1"]);

        // The block is admitted and gives `gpu` back: the next table moves the band.
        let mut sinks: HashMap<String, Arc<dyn LogSink>> = HashMap::new();
        let repaint = apply_frame(
            Frame::Meta(Meta::Lanes {
                lanes: vec![lane("gpu", 1, 0, 0), lane("重い.heavy", 1, 1, 0)],
            }),
            &mut model,
            &no_sink,
            &mut sinks,
        );
        assert_eq!(repaint, Repaint::Now);
        assert_eq!(band(&model), ["gpu c1 h0 w0", "重い.heavy c1 h1 w0"]);

        // A daemon that declares no lane, or an older one that sends no table, draws no band.
        let bare = seed_from_snapshot(
            &services,
            "9.9.9",
            &Target::Uds("/tmp/sock".into()),
            None,
            0,
            None,
            &[],
        );
        assert_eq!(band(&bare), [] as [String; 0]);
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
            &[],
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
            (Duration::from_mins(82), Duration::from_mins(73))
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
        let model = seed_from_snapshot(&services, "9.9.9", &tcp, None, 0, None, &[]);
        assert_eq!(model.target.as_deref(), Some("198.51.100.4:7777"));
    }

    #[test]
    fn a_run_waiting_mid_run_on_a_lane_seeds_waiting_on_its_runs_clock() {
        // A late attach to a run whose `with queue` block waits reads it `Queued` on the lane
        // it waits on, its run clock back-dated as any running run's, and its own lane kept.
        let services = vec![ServiceState {
            name: "lun.blocker".into(),
            state: "queued".into(),
            busy_ms: 90_000,
            queue: "ops.light".into(),
            waiting_on: Some("ops.重い-heavy".into()),
            ..seed_service()
        }];
        let model = seed_from_snapshot(
            &services,
            "9.9.9",
            &Target::Uds("/tmp/sock".into()),
            None,
            0,
            None,
            &[],
        );
        let card = &model.cards[0];
        assert_eq!(card.badge, Badge::Queued);
        assert_eq!(card.waiting_on, "ops.重い-heavy");
        assert_eq!(card.queue, "ops.light");
        let since = card.in_flight_since.expect("the run is in flight");
        assert!(model.started.duration_since(since) >= Duration::from_secs(89));
    }

    #[test]
    fn seed_from_snapshot_back_dates_every_clock_off_the_wire() {
        // Every age the wire carries is a **duration** re-anchored on the client's own
        // monotonic clock (`now − age`), never a daemon wall clock compared with a client one
        // — so a remote host's offset cannot leak in, and an attach reads the true age rather
        // than counting up from the attach instant. The dwells stay minutes-scale on purpose:
        // production subtracts from `Instant::now()`.
        const UPTIME: Duration = Duration::from_hours(12);
        const DRAIN: Duration = Duration::from_hours(3);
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
            // to the attach instant.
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
        let before = Instant::now();
        let model = seed_from_snapshot(
            &services,
            "9.9.9",
            &Target::Uds("/tmp/s".into()),
            Some(DRAIN.as_millis() as u64),
            UPTIME.as_millis() as u64,
            None,
            &[],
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
        // age, not this connection's, nor the 12h uptime — two anchors that must stay
        // apart.
        let afkd_tui::RunState::Quitting { since } = model.run_state else {
            panic!("expected Quitting, got {:?}", model.run_state);
        };
        assert!(
            since >= before.checked_sub(DRAIN).unwrap()
                && since <= after.checked_sub(DRAIN).unwrap()
        );
        assert!(
            model.up_since >= before.checked_sub(UPTIME).unwrap()
                && model.up_since <= after.checked_sub(UPTIME).unwrap()
        );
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
            &[],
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
        let model = seed_from_snapshot(&[first], "9.9.9", &target, None, 3_600_000, None, &[]);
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
        let mut model = seed_from_snapshot(&[second], "9.9.9", &target, None, 3_720_000, None, &[]);
        assert!(
            Instant::now().saturating_duration_since(model.up_since) >= Duration::from_mins(62),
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
            (10, 2, Duration::from_mins(11), Duration::from_secs(540)),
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
        let a = || "a".to_owned();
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
            c.group = "grp".to_owned();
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
        // clone per key, which is the property `control_hints`' doc claims for presence,
        // held for weight too.
        //
        // It also pins the `x` cell's label to the same fact: it reads `force-stop` exactly
        // when pressing `x` opens the force-confirm modal — one cell, one gesture, where a
        // mixed group could advertise two.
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
        .chain(std::iter::once(("poisoned".to_owned(), {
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
            m.cards[0].queue = "ops.媒体-gpu".to_owned();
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
                (name.to_owned(), grouped_model(cards))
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
    fn record_commands(into: &mut Vec<Command>) -> impl FnMut(&Frame) -> io::Result<()> + '_ {
        move |frame: &Frame| {
            if let Frame::Command(command) = frame {
                into.push(command.clone());
            }
            Ok(())
        }
    }

    /// Dispatches `control` against `model` at a **bound** `now` with a recording writer,
    /// handing back the loop outcome and what reached the wire — the ack tests read
    /// `model.flash_message(now)` at the very instant the keystroke was handled.
    fn dispatch_at(
        control: Control,
        model: &mut DashboardModel,
        now: Instant,
    ) -> (Dispatched, Vec<Command>) {
        let mut recorded: Vec<Command> = Vec::new();
        let dispatched = {
            let mut writer = record_commands(&mut recorded);
            dispatch_top_control(
                &Ok(control),
                model,
                &mut writer,
                now,
                &mut ViewState::default(),
            )
        };
        (dispatched, recorded)
    }

    /// [`dispatch_at`] now, keeping only what reached the wire.
    fn dispatch_recording(control: Control, model: &mut DashboardModel) -> Vec<Command> {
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
    fn named(commands: &[Command]) -> Vec<(&'static str, String)> {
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
        assert_eq!(
            dispatch_recording(Control::ConfirmCancelled, &mut model),
            [] as [Command; 0]
        );
        assert!(!model.is_confirming(), "n closes the modal");
    }

    #[test]
    fn a_single_eligible_member_and_a_service_row_apply_directly() {
        // The instant path stays instant. A group whose only eligible member is one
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
            c.group = group.to_owned();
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
                "afkd.builder".to_owned(),
                "afkd.critic".to_owned(),
                "afkd.top".to_owned(),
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
            vec!["keep_a".to_owned(), "keep_b".to_owned()],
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
        assert_eq!(
            dispatch_recording(Control::ConfirmCancelled, &mut model),
            [] as [Command; 0]
        );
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
        assert_eq!(
            dispatch_recording(Control::StopSelected, &mut group),
            [] as [Command; 0]
        );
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
        // The gated refusals: one row per gate, each read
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

        // The poison gate names the flag on both of its keys, not the `Crashed` badge — a
        // footer that read the badge would ack a `Restarting <name>` the daemon then no-ops.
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
                    c.group = "lunchbox".to_owned();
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
                    c.queue = "ops.媒体-gpu".to_owned();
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
        let service = || "lunchbox.デプロイ".to_owned();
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

    /// The daemon's table carries the lane at `capacity`, and carries none when the cards
    /// show none.
    fn lane_board(capacity: Option<u32>) -> DashboardModel {
        let mut model = model_with(
            ["媒体.encode", "媒体.thumbs", "媒体.render", "solo"]
                .map(|n| card(n, Badge::Idle))
                .to_vec(),
        );
        for c in model.cards.iter_mut().filter(|c| c.name != "solo") {
            c.queue = "ops.媒体-gpu".to_owned();
            c.queue_priority = "normal".to_owned();
            c.queue_capacity = capacity;
        }
        let lanes: Vec<LaneState> = capacity
            .map(|capacity| LaneState {
                name: "ops.媒体-gpu".into(),
                capacity,
                ..LaneState::default()
            })
            .into_iter()
            .collect();
        model.set_lanes(lane_readings(&lanes));
        model.apply_intent(UiIntent::SelectFirst);
        model
    }

    /// Moves the selection onto the row named `name`.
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

    /// Puts the cursor on the `Queues` row for `lane` — the section is the board's tail, so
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
        // at 1 still writes a `-` of 0, a member showing nothing (`None`: skew, or a husk) is
        // read as the default lane of one, and one at `Some(0)` steps off the zero; the daemon
        // clamps and answers. The `Queues` row always shows the daemon's own capacity.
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
        for (showing, widen, narrow) in [(Some(2), 3, 1), (Some(1), 2, 0), (Some(0), 1, 0)] {
            rows.push((Row::Lane, showing, widen, narrow));
        }
        rows.push((Row::Family, Some(2), 3, 1));
        for (row, showing, widen, narrow) in rows {
            let (model, queue, what) = match row {
                Row::Member(name) => {
                    let mut model = lane_board(showing);
                    select_row(&mut model, name);
                    (model, "ops.媒体-gpu", name.to_owned())
                }
                Row::Lane => {
                    let mut model = lane_board(showing);
                    select_lane(&mut model, "ops.媒体-gpu");
                    (model, "ops.媒体-gpu", "the lane row".to_owned())
                }
                Row::Family => (
                    family_row([Badge::Busy, Badge::Idle, Badge::Idle]),
                    "selfdev.gpu",
                    "the family row".to_owned(),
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
        assert_eq!(model.selected_queue(), Some(("ops.媒体-gpu", 2)));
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
        assert_eq!(model.selected_queue(), Some(("ops.媒体-gpu", 3)));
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
        assert_eq!(
            dispatch_recording(Control::StopSelected, &mut model),
            [] as [Command; 0]
        );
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
        assert_eq!(
            dispatch_recording(Control::RunSelected, &mut model),
            [] as [Command; 0]
        );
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
                (err.retryable, err.fault == AttachFault::Challenged),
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
            lanes: None,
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
            lanes: None,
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
                resolve_target(arg.map(str::to_owned), config.as_ref()),
                TargetSpec {
                    addr,
                    stored_password: stored_password.map(str::to_owned),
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
                key: (*key).to_owned(),
                line: *line,
                value: Some(SettingsValue::Scalar((*value).to_owned())),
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
        // says nothing about colour: all three are the default 16-colour render, silently.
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
        // naming the three legal ones — and a fall back to the default render, not a refusal to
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
            let bound = crate::host::parse_tcp_endpoint(&bind, Path::new("/tmp/afkd.conf"))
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
            &sender,
            &crate::host::Triggers::inert(),
            &[seed_service()],
            Some(tcp),
            crate::backfill::RunCorpus::default(),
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
            "the client armed SO_KEEPALIVE on the streaming TCP socket"
        );
        drop(host);
    }
}
