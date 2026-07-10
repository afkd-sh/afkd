//! The interactive run-loop: attach the `afkd-tui` dashboard to a supervised
//! run (ADR-0024, ADR-0025).
//!
//! This is **thin wiring** in the one composition root: it seeds the dashboard
//! view-model from config, attaches the TUI observer to the engine
//! [`Supervisor`](afkd_engine::supervisor::Supervisor) through the
//! `with_reporter` seam, runs the supervisor on a background thread, and drives the
//! terminal shell on the main thread. The user controls are `q` (quit — drive the
//! existing graceful drain) and `s`/`x` (per-service start/stop, ADR-0026). No engine
//! change beyond the observer/control seams: `q` injects a first interrupt through the
//! **same** [`StopToken`] path the supervisor already drains on.
//!
//! **The supervisor runs exactly once per process** (ADR-0025 removed reload). That
//! single-run invariant is load-bearing: the [`InterruptInbox`] is never reused across
//! runs, so no stale interrupt forwarder can steal a later run's shutdown wake-up.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use afkd_config::{Config, ConfigError, Service};
use afkd_engine::control::{control_channel, ControlSender, ServiceControl};
use afkd_engine::interrupt::{Interrupt, SignalSource};
use afkd_engine::report::Reporter;
use afkd_engine::supervisor::{Shutdown, SupervisedService, Supervisor};
use afkd_engine::wallclock::WallClock;
use afkd_system::{ChildProcessGroups, SignalListener, SystemLogClock, SystemWallClock};
use afkd_tui::{Badge, CardModel, Control, DashboardModel, LogLine, RunState, ServiceEvent, Shell};

use crate::factories::BuiltinSchema;
use crate::{
    behaves_the_same, build_first, build_reload, installed_binary_path, outcome_of, reconcile,
    sandbox_registry, spark_style, uses_in_sandbox, ConfigOfRecord, FirstBuild, Outcome, Reconcile,
    ReloadBuild, SinkFor, DAILY_KIND, HOURLY_KIND, INTERVAL_KIND, MONTHLY_KIND, WATCH_KIND,
};

/// How often the shell redraws / polls for a key when idle.
const TICK: Duration = Duration::from_millis(100);

/// How long the plain dashboard sits with **no key input** before it goes **dormant**
/// (idle "naked" mode): the selection highlight drops so the board reads as a calm status
/// surface, and the next key only re-arms interaction (ADR-0024). Reset by every
/// dispatched key; re-nakeds after another full timeout.
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// The app-side cold-reload state (ADR-0028) the drive loop carries: the inputs a
/// reload re-builds from (`config_path`, the **retained** chokepoint, the `sink_for`
/// factory), the last-good [`ConfigOfRecord`], and the two deferred-action sets keyed
/// off the stop edge. Held only while a supervisor is live; a refused (never-running)
/// config has none, so `Ctrl-R`/`r` are inert there.
struct ReloadState<'a> {
    /// The config path a reload re-loads from.
    config_path: &'a Path,
    /// The retained chokepoint reloaded services spawn through (and `kill_all` runs on).
    process_groups: Arc<ChildProcessGroups>,
    /// The per-service capturing-sink factory, kept open so a reload can mint sinks for
    /// new/restarted services (the log channel stays alive for the whole session).
    sink_for: SinkFor<'a>,
    /// The live dashboard observer, re-handed to reloaded/restarted services so their
    /// trello trigger's non-fire errors reach the same dashboard. Non-optional —
    /// interactive always has an observer attached.
    reporter: Arc<dyn Reporter>,
    /// The last-good config-of-record: the baseline a reload reconciles against and the
    /// recipe source `s`/`r`/the deferred restart clone from.
    cor: ConfigOfRecord,
    /// Services whose stop edge should trigger a re-arm onto the current cor recipe.
    pending_restart: HashSet<String>,
    /// Services whose stop edge should drop their card (an orphan stop-and-drop).
    pending_drop: HashSet<String>,
}

/// Run the configured services with the interactive TUI dashboard attached,
/// returning the exit intent.
///
/// **The supervisor runs exactly once** (ADR-0025 removed reload): build it, run it on
/// a background thread, drive the shell on the main thread until the user quits, then
/// drain and map the outcome. Once the shell is entered its RAII guard restores the
/// terminal on **every** exit path — a clean quit, an `?`-propagated [`ConfigError`] (a
/// bad vendor setting still surfaces through the same `build_first` path the hermetic
/// `validate` build uses), or a panic unwind — so the terminal is never left in raw
/// mode.
pub fn run_interactive(config: Config, config_path: &Path) -> Result<Outcome, ConfigError> {
    // coverage: Category-A effectful exclusion — this body and the `drive_shell`
    // scaffold below need a real raw-mode TTY (`Shell::enter`) and a live supervisor
    // thread (`build_first` + `Supervisor::new` + `thread::spawn`/`join`), so they are
    // not hermetically testable. The liftable decision logic is in `dispatch_control`
    // (unit-tested) and the seed/control/gating free fns; the `cli` e2e suite covers the
    // interactive run path end-to-end (a PTY-driven `afkd -i`). Stash the process argv
    // (including `argv[0]`) BEFORE the drain (ADR-0049 §6.2): `env::args_os()` is
    // process-stable, so capturing it here — the raw args, not reconstructed-from-parsed
    // — carries the exact invocation out to an `Outcome::Restart` so `main` re-execs the
    // freshly-installed binary with the same argv. Cheap and only used on a restart.
    let argv: Vec<std::ffi::OsString> = std::env::args_os().collect();

    // The dashboard observer (an `Arc<dyn Reporter>`) and the channel the shell drains;
    // the model seeded once from config (names, trigger labels, sandbox indicator).
    let (observer, events) = afkd_tui::observer();
    // The SEPARATE log-capture channel (ADR-0027): a per-service sink factory plus the
    // receiver the shell drains into each service's `LogRing`. Distinct from the
    // `ServiceEvent` channel above so log volume never back-pressures the observer.
    // Inject the real civil-time clock (system zone resolved once) into the capture
    // sinks: each `ChannelLogSink` reads it per line to stamp the structured `StampTime`
    // the pure log view renders as a time-only stamp and derives day markers from
    // (ADR-0042). Keeps `tui` free of any `system` dependency.
    let (sink_for, log_lines) = afkd_tui::log_channel(Arc::new(SystemLogClock::new()));
    let mut model = seed_dashboard(&config, config_path);

    // The composite interrupt inbox: `q`/Ctrl-C raise a first interrupt through the
    // SAME StopToken path the supervisor drains on, and a real SIGINT is forwarded
    // into it too (best-effort) — one shutdown mechanism, not two. Built once and used
    // by the single supervisor run, so no stale forwarder can outlive it (P0-B).
    let inbox = Arc::new(InterruptInbox::new());
    forward_sigint(&inbox);

    // Resolve the configured (or defaulted) sparkline style BEFORE entering raw
    // mode, so an invalid `sparkline_style` value faults with a clean terminal
    // rather than after the alternate screen is up. (`build_first` →
    // `build_services` validates it too; this early call is what keeps a bad value
    // from ever reaching raw mode.) Since `run_mode` now validates + constructs the
    // whole config up front (its `validate_report` gate), this `?` — like
    // `build_first`'s below — is defensive re-construction of an already-validated
    // config: a fault is caught before this function is ever reached.
    let style = spark_style(&config)?;

    // Enter raw mode (RAII-restored on drop/panic). If the terminal cannot be put
    // into raw mode there is no dashboard to drive, so print a clear line and refuse —
    // a piped/no-TTY `afkd -i` is otherwise a silent exit 1 (same plain-`eprintln!`
    // stderr idiom as `emit_config_warnings`).
    let mut shell = match Shell::enter(style) {
        Ok(shell) => shell,
        Err(_) => {
            eprintln!("afkd -i requires a terminal");
            return Ok(Outcome::Failure);
        }
    };

    // Build the supervisor through the shared first-build path (ADR-0028 keeps BOTH the
    // chokepoint and the services so a cold reload can retain a recipe map) — exactly
    // once — with the per-service capturing sink attached (ADR-0027): every `run_cmd`
    // line and every supervisor init/cleanup-fault line routes into the service's
    // scrollback instead of the alternate screen. Its `?` is now defensive: `run_mode`
    // validated + constructed this same config up front, so a construct fault is caught
    // before raw mode (removing the release-refactor obligation to thread an
    // already-built supervisor in here).
    let (handle, running, control, mut reload_state) =
        match build_first(&config, Some(&sink_for), Some(Arc::clone(&observer)))? {
            FirstBuild::Ready {
                process_groups,
                services,
            } => {
                // Retain one arm-recipe per service (clone) before the services move into the
                // supervisor — the cold-reload config-of-record (ADR-0028).
                let recipes: HashMap<String, SupervisedService> = services
                    .iter()
                    .map(|svc| (svc.name.clone(), svc.clone()))
                    .collect();
                // The per-service control seam (ADR-0026): the supervisor owns the receiver;
                // the app holds the sender to translate `s`/`x`/`r` intents into engine
                // `ServiceControl`.
                let (control_sender, control_rx) = control_channel();
                let supervisor = Supervisor::new(services)
                    .with_reporter(Arc::clone(&observer))
                    .with_control(Some(control_rx));
                let signals: Arc<dyn SignalSource + Send + Sync> =
                    Arc::clone(&inbox) as Arc<dyn SignalSource + Send + Sync>;
                let groups = Arc::clone(&process_groups);
                // The supervisor blocks on its own thread; the shell render/input loop owns
                // the main thread. A no-op notify keeps the supervisor's graceful-shutdown
                // message off the alternate screen.
                let handle =
                    thread::spawn(move || supervisor.run(signals, groups.as_ref(), &|_| {}));
                let reload_state = ReloadState {
                    config_path,
                    process_groups,
                    sink_for: &sink_for,
                    reporter: Arc::clone(&observer),
                    cor: ConfigOfRecord {
                        config,
                        recipes,
                        ..Default::default()
                    },
                    pending_restart: HashSet::new(),
                    pending_drop: HashSet::new(),
                };
                (Some(handle), true, Some(control_sender), Some(reload_state))
            }
            // A declared sandbox cannot be honored: show it inline and wait for a quit
            // rather than tearing the dashboard down. There is no live supervisor, so the
            // header reflects the genuinely-stopped state (RunState::Stopped).
            FirstBuild::Refused(why) => {
                model.pin_flash(why);
                model.run_state = RunState::Stopped;
                (None, false, None, None)
            }
        };

    // NOTE: `sink_for` is deliberately NOT dropped here (ADR-0028): a reload must mint
    // capturing sinks for new/restarted services, so the log channel stays open for the
    // whole session. It closes when this function returns just after the drive loop.

    // Drive the shell until the quit drain completes. The control sender (if any) lets
    // `s`/`x`/`r`/`Ctrl-R` reach the running supervisor; the log receiver feeds the
    // per-service scrollback. `q` raises the FIRST interrupt onto the existing shutdown
    // machine and enters quitting mode (the dashboard keeps rendering the drain); a
    // second `q` raises the force-confirm modal, and its `y` raises the SECOND
    // (forced/kill_all). The loop returns once the supervisor thread has finished
    // draining — or at once for a refused (never-running) config.
    drive_shell(
        &mut shell,
        &mut model,
        &events,
        &log_lines,
        control.as_ref(),
        &inbox,
        handle.as_ref(),
        reload_state.as_mut(),
    );

    // The supervisor has already drained (the drive loop returned on its completion);
    // join it for the shutdown outcome. A best-effort `raise` first covers the rare
    // input-error exit path where the drive loop returned without the user quitting.
    let shutdown = match handle {
        Some(handle) => {
            // `raise` is a counting increment, not idempotent — but this extra raise is
            // harmless: the drive loop only returns once the supervisor has finished
            // draining, so this interrupt lands on an already-drained (about-to-join)
            // supervisor and is never consumed. It only matters on the rare
            // input-error exit path, where the loop returned without the user quitting:
            // there it nudges the supervisor to shut down before the join.
            inbox.raise();
            handle.join().unwrap_or(Shutdown::Graceful)
        }
        None => Shutdown::Graceful,
    };

    // A refused (never-running) config quits as a failure; a drained run maps its
    // shutdown to the exit intent. When the drain was a restart (ADR-0049 §6), read the
    // restart bit off the model and carry the install-path exe + stashed argv into
    // `Outcome::Restart`, which `main` `execve`s. `installed_binary_path` can only fault
    // with `$HOME` unset — treat that (unreachable for an interactive run) as no restart,
    // so the drain still maps to its normal graceful/forced outcome rather than panicking.
    let restart = if model.is_restarting() {
        match installed_binary_path() {
            Ok(exe) => Some((exe, argv)),
            Err(_) => None,
        }
    } else {
        None
    };
    Ok(if running {
        outcome_of(shutdown, restart)
    } else {
        Outcome::Failure
    })
}

/// The shell tick loop: drain observer events into the model, redraw, and read a key.
///
/// Two phases, one loop (ADR-0026 quit-reuses-the-machine):
///
/// - **Before quitting** — `q`/Ctrl-C raises the **first** interrupt onto the existing
///   shutdown machine through `inbox` and enters quitting mode (the dashboard does
///   **not** return; it keeps rendering the drain). `s`/`x` reach the running
///   supervisor; selection/filter/log intents apply to the model.
/// - **While quitting** — the loop keeps draining events + redrawing so the drain
///   progress (`draining N in-flight`) updates live. A second `q` raises the
///   force-confirm modal; the modal's `y` then raises the **second** interrupt → the
///   forced `kill_all` path (`n`/`Esc` dismiss it). The loop returns once the supervisor
///   thread `handle` has finished (the drain completed), so the caller can join it and
///   restore the terminal.
///
/// A refused (never-running) config has no `handle`: there the first `q` returns at
/// once. A terminal read error returns too, so the RAII guard restores the terminal
/// rather than spinning on broken input.
// The drive loop wires together the shell, the two engine channels, the interrupt
// inbox, the supervisor handle, and the cold-reload state — each a distinct collaborator
// the loop genuinely needs; grouping them into a struct would only relocate the breadth
// (mirrors `run_service_lifecycle`'s same allow).
#[allow(clippy::too_many_arguments)]
fn drive_shell(
    shell: &mut Shell,
    model: &mut DashboardModel,
    events: &std::sync::mpsc::Receiver<afkd_tui::ServiceEvent>,
    log_lines: &std::sync::mpsc::Receiver<LogLine>,
    control: Option<&ControlSender>,
    inbox: &Arc<InterruptInbox>,
    handle: Option<&thread::JoinHandle<Shutdown>>,
    mut reload: Option<&mut ReloadState>,
) {
    // Carries a keypress mutation to the next iteration's paint (mirroring today's
    // draw-then-poll-then-dispatch ordering). Initialised `true` so the first frame paints
    // promptly at startup — including a refused-config `pin_flash` — without waiting for
    // the first heartbeat.
    let mut pending_redraw = true;
    // The idle clock for dormant "naked" mode (ADR-0024): the instant of the last
    // dispatched key. Seeded at loop entry so a board left untouched from startup nakeds
    // after `IDLE_TIMEOUT`; every dispatched key resets it below.
    let mut last_input = Instant::now();
    loop {
        // Fold every pending observer event into the model, each stamped with its
        // arrival instant (the shell owns the clock; the engine seam is clock-free).
        // The stop edge (`Paused{paused:true}`) is intercepted while folding so a
        // deferred restart/drop fires once the service has actually drained (ADR-0028):
        // the pure `on_stop_edge` decides; the effectful send/card-removal stays here.
        // A folded event is visible model change, so it paints this iteration.
        let mut folded_event = false;
        while let Ok(event) = events.try_recv() {
            folded_event = true;
            let edge = match (&event, reload.as_deref_mut()) {
                (
                    ServiceEvent::Paused {
                        service,
                        paused: true,
                    },
                    Some(rs),
                ) => Some((
                    service.clone(),
                    on_stop_edge(
                        service,
                        &mut rs.cor,
                        &mut rs.pending_restart,
                        &mut rs.pending_drop,
                    ),
                )),
                _ => None,
            };
            // The `afkd_quit_and_restart` step raised restart intent (ADR-0049 §4): fold it,
            // then raise the FIRST interrupt onto the SAME `inbox`/StopToken path `q` uses, so
            // the drain plays out identically and yields `Outcome::Restart` after. The
            // `!is_quitting()` guard is the idempotency latch: a duplicate restart step
            // (e.g. a watch fire that slips debounce) arrives while already quitting, so it
            // never raises the SECOND (force-kill) interrupt. `apply` (via
            // `begin_restarting`) flips the model, so the edge is read BEFORE the fold.
            let restart_edge =
                matches!(event, ServiceEvent::RestartRequested { .. }) && !model.is_quitting();
            model.apply(event, Instant::now());
            if restart_edge {
                inbox.raise();
            }
            if let Some((name, action)) = edge {
                apply_edge_action(name, action, model, control);
            }
        }
        // Drain every captured log line into its service's scrollback ring (ADR-0027).
        // A separate channel from the observer events, so neither back-pressures the
        // other. The rings are fed every iteration; only the *draw trigger* is gated on
        // the log view being open (AC #4).
        let mut got_line = false;
        while let Ok(line) = log_lines.try_recv() {
            got_line = true;
            model.apply_log(line);
        }
        let log_visible = log_redraw(got_line, model.is_log_view());
        // Exit when the supervisor has nothing left to drive. A refused config that never
        // had a supervisor exits the moment it is asked to quit (there is no handle to
        // drain). Otherwise exit whenever the handle is finished: in normal Running
        // operation the supervisor runs until a drain completes, so a finished handle
        // always means the run is over — a completed graceful/forced drain, or the
        // decision-4 race where a drain wins in the instant between our abort and the
        // supervisor honoring it (the completed drain wins; the `AbortShutdown` we sent
        // drops best-effort). After a successful abort the supervisor resumed Phase 1, so
        // the handle is *not* finished and the loop keeps driving the live dashboard.
        if model.is_quitting() && handle.is_none() {
            return; // refused config: no supervisor to drain
        }
        if let Some(h) = handle {
            if h.is_finished() {
                return;
            }
        }
        // Paint only when something changed — a carried keypress mutation, a folded
        // event, a log line while the log view is open — or the 1 Hz idle heartbeat is
        // due. Idle iterations (poll → Continue, no events, no logs) skip the paint, so
        // idle costs one frame per wall-second, not ~10. The heartbeat reads the same
        // clock `draw` samples on, so a due heartbeat forces the paint that then takes
        // the on-schedule sample. A transient I/O error on a frame is non-fatal (try
        // again next tick) so a flaky write never tears the dashboard down.
        let now = Instant::now();
        let heartbeat = shell.heartbeat_due(now);
        // Idle → dormant: after `IDLE_TIMEOUT` of no key input on the plain list, drop the
        // selection highlight (naked mode). Entering forces a repaint so the un-highlighted
        // frame lands immediately, not on the next heartbeat.
        let entered_dormant = should_go_dormant(now, last_input, model);
        if entered_dormant {
            model.go_dormant();
        }
        if should_draw(pending_redraw, folded_event, log_visible, heartbeat) || entered_dormant {
            let _ = shell.draw(model, now);
        }
        // Poll one control and act on it. The decision logic lives in the pure
        // `dispatch_control` (a testability seam); the scaffold above (drains,
        // drain-check, draw) and the poll itself stay here, effectful. A terminal
        // read error narrows to `Err(())` → `Step::Stop`, so the RAII guard restores
        // the terminal rather than spinning on broken input.
        let polled = shell
            .poll_control(
                TICK,
                model.is_confirming_force(),
                model.is_help_open(),
                model.is_filter_typing(),
                model.is_log_view(),
                model.is_info_view(),
                model.is_quitting(),
                model.is_dormant(),
            )
            .map_err(|_| ());
        // Any real key resets the idle clock (so it re-nakeds only after a fresh
        // `IDLE_TIMEOUT`); an idle poll tick (`Continue`) does not. `Wake` is a key too,
        // so it resets — the swallowed wake re-arms interaction and restarts the clock.
        let is_key = matches!(polled, Ok(ref c) if *c != Control::Continue);
        let d = dispatch_control(polled, model, control, inbox, reload.as_deref_mut());
        if d.step == Step::Stop {
            return;
        }
        if is_key {
            last_input = now;
        }
        // Carry this control's mutation to the next iteration's paint (mirroring today's
        // draw-next-iteration ordering, so key-to-visible latency is unchanged).
        pending_redraw = d.redraw;
    }
}

/// The drive loop's control-flow outcome, lifted out so the dispatch is testable:
/// keep looping, or stop and let the caller join + restore the terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// Keep driving the shell.
    Continue,
    /// Stop the drive loop (terminal read error).
    Stop,
}

/// The result of dispatching one polled control: the loop control-flow [`Step`] and
/// whether the control mutated visible model state (`redraw`). The loop carries `redraw`
/// to the next iteration's paint decision — a keypress mutation paints the next frame,
/// exactly mirroring today's draw-then-poll-then-dispatch ordering (so key-to-visible
/// latency is unchanged), while a gated-out / no-op control paints nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Dispatched {
    step: Step,
    redraw: bool,
}

/// Whether the drive loop should paint this iteration: something visible changed — a
/// keypress mutation carried from last iteration (`pending`), an observer event folded
/// this iteration (`folded_event`), a log line while the log view is open
/// (`log_visible`) — **or** the 1 Hz idle `heartbeat` is due. An idle, non-heartbeat
/// iteration is all-`false` and paints nothing, so idle costs one paint per wall-second,
/// not one per `TICK`. A **pure** decision, unit-tested without a TTY.
fn should_draw(pending: bool, folded_event: bool, log_visible: bool, heartbeat: bool) -> bool {
    pending || folded_event || log_visible || heartbeat
}

/// Whether the dashboard should **enter** dormant (idle "naked") mode this iteration:
/// it is not already dormant, it is on the **plain list** (no capturing overlay, filter
/// typing, log/info view, or drain — so `dormant ⟹ plain list`, which keeps the shell's
/// wake-swallow from ever eating a log/info/help key), and `IDLE_TIMEOUT` has elapsed
/// since the last key input. A **pure** decision — the driver supplies both instants and
/// the model, so the 30s clock is unit-tested without sleeping (the model owns the flag,
/// the timer lives here app-side, per the ADR-0024/0030 boundary).
fn should_go_dormant(now: Instant, last_input: Instant, model: &DashboardModel) -> bool {
    !model.is_dormant()
        && !model.is_log_view()
        && !model.is_info_view()
        && !model.is_help_open()
        && !model.is_confirming_force()
        && !model.is_filter_typing()
        && !model.is_quitting()
        && now.saturating_duration_since(last_input) >= IDLE_TIMEOUT
}

/// Whether a drained log line should trigger a repaint: only when at least one line
/// landed (`got_line`) **and** the log view is open (`log_view_open`). Log lines are
/// still drained into the rings every iteration regardless; this gates only the *draw
/// trigger* on the view being visible (AC #4). **Pure**.
fn log_redraw(got_line: bool, log_view_open: bool) -> bool {
    got_line && log_view_open
}

/// Map one polled control to its model/inbox/control effect, returning a [`Dispatched`]:
/// whether the drive loop should continue or stop, and whether the control mutated
/// visible model state (`redraw`). This is the **decision** half of the loop — pure
/// routing of a keypress to `begin_quit`/`send_control`/`apply_intent_gated`, extracted
/// from the effectful [`drive_shell`] scaffold as a behavior-preserving testability seam
/// (the loop calls it; it touches no TTY and no supervisor thread).
fn dispatch_control(
    ctl: Result<Control, ()>,
    model: &mut DashboardModel,
    control: Option<&ControlSender>,
    inbox: &Arc<InterruptInbox>,
    reload: Option<&mut ReloadState>,
) -> Dispatched {
    // `redraw` = "this control mutated visible model state", so the loop paints it. A
    // deliberate keypress that flips a flag / mutates a card / flashes is `true`; a
    // gated-out or no-op control is `false`.
    let redraw = match ctl {
        // `q`/Ctrl-C: first press begins the graceful drain (first interrupt + quitting
        // mode); a second press while already draining raises the force-confirm modal
        // (raising NOTHING — only `y` forces). Do NOT stop: the loop keeps drawing until
        // the supervisor finishes. A refused config (no handle) ends on the next
        // top-of-loop check.
        Ok(Control::Quit) => {
            quit_pressed(model, inbox);
            true
        }
        // The modal's `y`: the user confirmed the forced kill → raise the SECOND
        // interrupt onto the same machine, the supervisor's `kill_all` path. (A rare
        // non-mutating deliberate keypress — an accepted safe over-count.)
        Ok(Control::ForceConfirmed) => {
            inbox.raise();
            true
        }
        // The modal's `n`/`Esc`: dismiss it back to plain draining; raise nothing.
        Ok(Control::ForceCancelled) => {
            model.cancel_force();
            true
        }
        // `a` while draining: abort the quit (ADR-0026). Send `AbortShutdown` to cancel the
        // supervisor's in-flight drain (best-effort — a late abort onto a wound-down channel
        // is a harmless no-op), then flip the model back to Running so the live dashboard
        // returns. The supervisor resumes Phase 1; the still-alive handle keeps the loop
        // driving. Not restarted: drained services stay parked `Stopped` (the user restarts
        // by hand). Gated on `is_quitting()` so a stray `AbortQuit` off the drain is inert.
        Ok(Control::AbortQuit) if model.is_quitting() => {
            if let Some(c) = control {
                c.send(ServiceControl::AbortShutdown);
            }
            model.abort_quitting();
            true
        }
        // Not quitting: inert (defensive; the translator emits `AbortQuit` only while
        // quitting, so this arm is unreachable from the shell).
        Ok(Control::AbortQuit) => false,
        // `s`/`x`: translate the neutral start/stop intent + the selected service
        // name into an engine `ServiceControl`, gated by the selected badge's
        // state (ADR-0026). The pure model holds no engine type; the app maps it.
        // Inert once quitting (the run is winding down). `s` carries the current cor
        // recipe so a reloaded-but-stopped service starts onto the new config (ADR-0028).
        // `redraw` is the boolean `send_control` returns — `true` only on a real
        // transition, so a gated `s` on an already-idle service does not redraw.
        Ok(Control::StartSelected) if !model.is_quitting() => {
            let recipes = reload.as_deref().map(|rs| &rs.cor.recipes);
            send_control(control, model, true, recipes)
        }
        Ok(Control::StopSelected) if !model.is_quitting() => {
            send_control(control, model, false, None)
        }
        // `t`: force an immediate run of the selected service (ADR-0026). Gated app-side
        // to an idle service of any trigger kind; a `t` elsewhere is a no-op that does
        // not redraw. Inert once quitting (the run is winding down).
        Ok(Control::FireSelected) if !model.is_quitting() => fire_selected(control, model),
        // `Ctrl-R`: reload the config (ADR-0028) — rebuild, reconcile, apply. Inert while
        // quitting and a no-op for a refused (never-running) config.
        Ok(Control::Reload) if !model.is_quitting() => {
            if let Some(rs) = reload {
                reload_now(rs, model, control);
            }
            true
        }
        // `r`: restart the selected service (ADR-0028) — stop-and-restart a running one,
        // stop-and-drop an orphan, or start a stopped one onto the current cor recipe.
        Ok(Control::RestartSelected) if !model.is_quitting() => {
            if let Some(rs) = reload {
                restart_selected(rs, model, control);
            }
            true
        }
        // A pure selection/filter/log intent: apply it to the model (the source of
        // truth); the next redraw reflects the new selection/filter. GATED while
        // quitting (P0-B) inside `apply_intent_gated`: once the drain has begun the
        // dashboard must stay on the ADR-0026 drain-progress frame — a stray
        // `l`/navigation/filter key must not re-open the log view or move off it.
        // Only `q`/`Ctrl-C` stay live while quitting. `redraw` is the boolean
        // `apply_intent_gated` returns — `false` when gated out while quitting.
        Ok(Control::Intent(intent)) => apply_intent_gated(model, intent),
        // A key received while dormant (idle "naked" mode): the shell swallowed it into a
        // wake — clear dormant so the un-naked frame (with the selection highlight back)
        // paints next iteration. No normal handler runs; only `Ctrl-C` bypasses (it maps
        // to `Quit`, not `Wake`).
        Ok(Control::Wake) => {
            model.wake();
            true
        }
        // The gated start/stop/reload/restart controls while quitting, and a no-op tick:
        // nothing changed, so nothing to paint.
        Ok(Control::StartSelected)
        | Ok(Control::StopSelected)
        | Ok(Control::FireSelected)
        | Ok(Control::Reload)
        | Ok(Control::RestartSelected)
        | Ok(Control::Continue) => false,
        // A terminal read error: stop driving so the RAII guard restores the
        // terminal rather than spinning on a broken input.
        Err(()) => {
            return Dispatched {
                step: Step::Stop,
                redraw: false,
            }
        }
    };
    Dispatched {
        step: Step::Continue,
        redraw,
    }
}

/// Not `Debug` (the carried recipe holds trait objects); tests match on the variant.
enum EdgeAction {
    /// Re-arm the service from the carried recipe (a `r` restart of a running service).
    StartFrom(Box<SupervisedService>),
    DropCard,
    /// No deferred action for this stop edge.
    None,
}

/// The **pure** stop-edge decision (ADR-0028): consult the deferred-action sets and the
/// config-of-record, returning what the effectful caller should do when the named
/// service finishes draining. A pending restart re-arms onto the **current** cor recipe
/// (read at the edge, so a `Ctrl-R` that landed mid-drain is the one adopted); a pending
/// drop removes the orphan's card. The sets are consumed (the deferral fires once).
///
/// The stop edge is also where an orphan's instance dies, so it is where the cor forgets
/// that orphan's stashed effective def: nothing is left to adopt, and the next reload's
/// baseline must not be a definition no instance is running any more. A non-orphan's stop
/// edge (an `r` restart) removes nothing — only orphaned ids are ever stashed.
fn on_stop_edge(
    name: &str,
    cor: &mut ConfigOfRecord,
    pending_restart: &mut HashSet<String>,
    pending_drop: &mut HashSet<String>,
) -> EdgeAction {
    cor.orphan_defs.remove(name);
    if pending_restart.remove(name) {
        // Re-arm from the current config-of-record recipe (bound at the edge, not at the
        // keypress). A missing recipe (the service was removed mid-drain) drops through.
        if let Some(recipe) = cor.recipes.get(name) {
            return EdgeAction::StartFrom(Box::new(recipe.clone()));
        }
    }
    if pending_drop.remove(name) {
        return EdgeAction::DropCard;
    }
    EdgeAction::None
}

/// Apply a stop-edge [`EdgeAction`] (the effectful half of the deferred restart/drop):
/// send the re-arm `Start`, or remove the orphan's card. The supervisor's parked
/// `Stopped` entry for a dropped service is left inert — Phase 1 needs no engine
/// "remove" primitive (documented).
fn apply_edge_action(
    name: String,
    action: EdgeAction,
    model: &mut DashboardModel,
    control: Option<&ControlSender>,
) {
    match action {
        EdgeAction::StartFrom(recipe) => {
            if let Some(control) = control {
                control.send(ServiceControl::Start {
                    name: name.clone(),
                    recipe: Some(recipe),
                });
                // Reflect the deferred re-arm immediately (the `starting` badge).
                model.apply(ServiceEvent::Starting { service: name }, Instant::now());
            }
        }
        EdgeAction::DropCard => model.cards.retain(|c| c.name != name),
        EdgeAction::None => {}
    }
}

/// Reload the config (ADR-0028 `Ctrl-R`): rebuild against the retained chokepoint, reconcile
/// against the running set, and apply. The **single keep-last-good + flash** path: a
/// parse failure, an unhonorable sandbox, or the confiner-presence refusal all converge
/// on posting a `model.flash` and touching nothing running. On success it sends an
/// `Insert` per added service — plus a follow-up `Start` when that service's resolved
/// `autostart` is true (incl. the default), arming it as boot would — folds the reconcile
/// events through `model.apply`, and swaps the config-of-record. Reload never `Start`s or
/// `Stop`s an *existing* service; arming a newly-added autostart service is the one edge
/// where `Ctrl-R` causes execution (ADR-0028 amendment).
fn reload_now(rs: &mut ReloadState, model: &mut DashboardModel, control: Option<&ControlSender>) {
    // The app layer owns the clock: one `now` stamps both the reconcile-event fold and the
    // transient flash, so the failure / refusal / no-op / success paths all share it.
    let now = Instant::now();
    let build = build_reload(
        rs.config_path,
        &rs.process_groups,
        Some(rs.sink_for),
        Some(Arc::clone(&rs.reporter)),
    );
    match build {
        // A malformed reload: keep last-good, surface the structured fault as a flash.
        Err(err) => model.flash(
            format!("reload failed: {err} - previous config still active"),
            now,
        ),
        // An unhonorable sandbox / confiner-presence refusal: keep last-good + flash.
        Ok(ReloadBuild::Refused(why)) => {
            model.flash(format!("{why} - previous config still active"), now)
        }
        Ok(ReloadBuild::Ready {
            config: new,
            services,
        }) => {
            // No-op: the freshly built config *behaves* the same as the config-of-record,
            // so nothing that matters changed. Compared span-blind and duration-blind — a
            // comment, a reflow, or `every 1m` rewritten `every 60s` is not a change — for
            // the same reason `EffectiveDef` is, and through the same `BuiltinSchema` it
            // uses (ADR-0028 amendment). Surface a distinct flash and touch nothing running.
            if behaves_the_same(&new, &rs.cor.config, &BuiltinSchema) {
                model.flash("Config unchanged", now);
                return;
            }
            let recipes: HashMap<String, SupervisedService> = services
                .iter()
                .map(|svc| (svc.name.clone(), svc.clone()))
                .collect();
            let running = running_set(model);
            let result = reconcile(&rs.cor, &new, &running, &BuiltinSchema);

            // Added: park a new Stopped service in the supervisor AND add its card. When the
            // added service's resolved `autostart` is true (incl. the default), also arm it —
            // matching boot, where `arm_all` honors `autostart` (ADR-0028 amendment).
            for name in &result.added {
                if let Some(recipe) = recipes.get(name) {
                    if let Some(control) = control {
                        control.send(ServiceControl::Insert(Box::new(recipe.clone())));
                    }
                    model.apply(
                        ServiceEvent::Added {
                            service: name.clone(),
                            trigger_label: added_trigger_label(&new, name),
                            trigger_detail: added_trigger_detail(&new, name),
                            confined: added_confined(&new, name),
                        },
                        now,
                    );
                    // Arm the just-parked spec (`Start { recipe: None }` re-arms it), reflecting
                    // the `Starting` badge locally; the async `service_armed` settles it `Idle`.
                    if recipe.autostart {
                        if let Some(control) = control {
                            control.send(ServiceControl::Start {
                                name: name.clone(),
                                recipe: None,
                            });
                        }
                        model.apply(
                            ServiceEvent::Starting {
                                service: name.clone(),
                            },
                            now,
                        );
                    }
                }
            }
            for name in &result.orphaned {
                model.apply(
                    ServiceEvent::Orphaned {
                        service: name.clone(),
                    },
                    now,
                );
            }
            for name in &result.adopted {
                model.apply(
                    ServiceEvent::Adopted {
                        service: name.clone(),
                    },
                    now,
                );
            }
            for name in &result.stale {
                // An adopted service that really drifted while it was away *is* in `stale`,
                // but it is reported as *adopted* only — it carries no `*` (R2/C3). Skipping
                // it here makes the displayed stale set exactly `stale − adopted`, the
                // **running** subset of the summary's `changed` count (stopped drift counts
                // but earns no `*`, so the two diverge in the stopped-drift case).
                if result.adopted.contains(name) {
                    continue;
                }
                model.apply(
                    ServiceEvent::StaleChanged {
                        service: name.clone(),
                        stale: true,
                    },
                    now,
                );
            }

            // Dropped: a removed-and-not-running service. Remove its stale card here,
            // synchronously on the reload-apply path — the same `retain` primitive the
            // orphan stop-and-drop uses (`apply_edge_action`), but applied immediately
            // rather than via `pending_drop`/the stop edge. A dropped service is not
            // running, so it will never emit the `Paused`/stop edge a deferred drop waits
            // on; the reload apply is the only moment it can be reliably removed. No
            // `ServiceControl` is sent — the supervisor's parked `Stopped` entry stays
            // inert (the Phase-1 limitation above stands).
            for name in &result.dropped {
                model.cards.retain(|c| c.name != *name);
            }

            // Build the success summary before `new` is moved into the cor.
            let summary = reload_summary(&result);

            // Swap the config-of-record and surface the outcome summary. The reconcile's
            // orphan-def stash rides along: it is the baseline every *later* reload compares
            // a returning orphan against, and it is meaningless without the config it was
            // computed from. Every early return above leaves the old cor — and so the old
            // stash — untouched, which is right: nothing was orphaned or adopted.
            rs.cor = ConfigOfRecord {
                config: new,
                recipes,
                orphan_defs: result.orphan_defs,
            };
            model.flash(summary, now);
        }
    }
}

/// Build the success summary for a reload from its reconcile result (C1/C2): the locked
/// sentence-case strings, no `~`/`+`/`-` anywhere. `changed` is the drifted-*replaced*
/// subset, run-state-agnostic — `result.changed` less the adopted ids, which the `adopted`
/// count already spells. The two sets are **not** disjoint: `changed ∩ adopted` is exactly
/// the orphans that drifted while they were away, so this is a set difference and not a
/// subtraction. It counts stopped drift too, so it is a superset of the displayed `*`
/// count, which stays running-only.
///
/// - All four counts zero → `Config reloaded: no changes`.
/// - Exactly one category non-zero → the noun is spelled: `Config reloaded: 3 services
///   changed` (singular/plural by the count).
/// - More than one non-zero → the noun is dropped and the non-zero parts are comma-joined
///   in the fixed order **added, removed, changed, adopted**: `Config reloaded: 2 added,
///   1 removed, 1 changed`.
fn reload_summary(result: &Reconcile) -> String {
    let added = result.added.len();
    // `removed` counts outcomes, not mechanisms: both the still-running removed
    // (`orphaned`) and the not-running removed (`dropped`) fold into the one verb.
    let removed = result.orphaned.len() + result.dropped.len();
    let changed = result
        .changed
        .iter()
        .filter(|name| !result.adopted.contains(name))
        .count();
    let adopted = result.adopted.len();

    // The non-zero parts in fixed order, each `N <verb>` — the single source of order both
    // the single-category and the multi-category branch read from.
    let parts: Vec<(usize, &str)> = [
        (added, "added"),
        (removed, "removed"),
        (changed, "changed"),
        (adopted, "adopted"),
    ]
    .into_iter()
    .filter(|(n, _)| *n > 0)
    .collect();

    match parts.as_slice() {
        // No material change (an empty diff, or only adopted-and-drifted folding out).
        [] => "Config reloaded: no changes".to_string(),
        // Exactly one category: spell the noun, agreeing with the count.
        [(n, verb)] => {
            let plural = if *n == 1 { "" } else { "s" };
            format!("Config reloaded: {n} service{plural} {verb}")
        }
        // More than one: drop the noun and comma-join the non-zero parts.
        _ => {
            let joined = parts
                .iter()
                .map(|(n, verb)| format!("{n} {verb}"))
                .collect::<Vec<_>>()
                .join(", ");
            format!("Config reloaded: {joined}")
        }
    }
}

/// Restart the **selected** service (ADR-0028 `r`): an orphan is a gated stop-and-drop;
/// a running service (idle/busy/ERR) is a stop-then-restart onto the current cor recipe
/// at the stop edge; a stopped service is a start onto the current recipe (so a
/// reloaded-then-stopped service restarts onto the new config). A down service with no
/// startable state is a no-op.
fn restart_selected(
    rs: &mut ReloadState,
    model: &mut DashboardModel,
    control: Option<&ControlSender>,
) {
    let Some(card) = model.selected_card() else {
        return;
    };
    let name = card.name.clone();
    if matches!(card.badge, Badge::Starting | Badge::Stopping) {
        // Mid-transition: uniform no-op, orphan or not. `r` never fires against a state
        // that is itself the result of a control key mid-flight (mirrors the `s`/`x`
        // gates); this wins over the orphan stop-and-drop below.
        return;
    }
    if card.orphan {
        // Orphan: gated stop-and-drop.
        if let Some(control) = control {
            control.send(ServiceControl::Stop(name.clone()));
        }
        rs.pending_drop.insert(name);
    } else if matches!(card.badge, Badge::Idle | Badge::Busy) {
        // Running (idle/busy): stop, then re-arm onto the current cor at the edge. Reflect
        // the in-flight stop immediately (the `stopping` badge). The transitional states
        // are gated out above, so this is a restart-local test, not `is_running_badge`.
        if let Some(control) = control {
            control.send(ServiceControl::Stop(name.clone()));
        }
        rs.pending_restart.insert(name.clone());
        model.apply(ServiceEvent::Stopping { service: name }, Instant::now());
    } else if matches!(card.badge, Badge::Stopped | Badge::Crashed) {
        // Stopped/crashed: start onto the current cor recipe (the reloaded config), if
        // known. Reflect the in-flight start immediately (the `starting` badge).
        if let Some(recipe) = rs.cor.recipes.get(&name) {
            if let Some(control) = control {
                control.send(ServiceControl::Start {
                    name: name.clone(),
                    recipe: Some(Box::new(recipe.clone())),
                });
            }
            model.apply(ServiceEvent::Starting { service: name }, Instant::now());
        }
    }
}

/// Whether a stored badge means the service has a **live supervised instance**
/// (ADR-0028): idle/busy and the two transitional states (starting/stopping) all have a
/// supervised thread; voluntarily `stopped` and `crashed` (init-faulted / never armed)
/// do not. The reconcile "running" set and the `r` restart routing share this one
/// definition.
fn is_running_badge(badge: Badge) -> bool {
    matches!(
        badge,
        Badge::Idle | Badge::Busy | Badge::Starting | Badge::Stopping
    )
}

/// The set of service names with a live supervised instance (ADR-0028 reconcile input):
/// every card whose badge is running ([`is_running_badge`]). An orphan keeps its running
/// badge, so it is included — exactly what the reconcile adopt/orphan cases need.
fn running_set(model: &DashboardModel) -> HashSet<String> {
    model
        .cards
        .iter()
        .filter(|c| is_running_badge(c.badge))
        .map(|c| c.name.clone())
        .collect()
}

/// The trigger label to seed an added card with (ADR-0028), mirroring `seed_dashboard`:
/// the new service's [`trigger_label`], or empty if the service vanished mid-reconcile.
fn added_trigger_label(config: &Config, name: &str) -> String {
    config
        .services
        .iter()
        .find(|s| s.name == name)
        .map(trigger_label)
        .unwrap_or_default()
}

/// The expanded info-view trigger string to seed an added card with (ADR-0034), the
/// sibling of [`added_trigger_label`]: the new service's [`trigger_detail`], or empty if
/// the service vanished mid-reconcile.
fn added_trigger_detail(config: &Config, name: &str) -> String {
    config
        .services
        .iter()
        .find(|s| s.name == name)
        .map(trigger_detail)
        .unwrap_or_default()
}

/// Whether an added service applies an `in_sandbox` scope (ADR-0028), mirroring
/// `seed_dashboard`'s sandbox indicator: resolved against the new config's registry.
fn added_confined(config: &Config, name: &str) -> bool {
    let registry = sandbox_registry(&config.sandboxes);
    config
        .services
        .iter()
        .find(|s| s.name == name)
        .map(|svc| uses_in_sandbox(config, svc, &registry))
        .unwrap_or(false)
}

/// Handle a `q`/`Ctrl-C` press (ADR-0026 quit machine): the **first** press begins the
/// graceful drain ([`begin_quit`]); a press while already draining (but not yet
/// confirming) raises the force-confirm modal ([`DashboardModel::request_force`]) — it
/// raises **no** interrupt, so the modal is a real gate (only `y`/[`Control::ForceConfirmed`]
/// raises the second interrupt). A press while the modal is already up is a no-op (the
/// modal is a capturing translator, so this is unreachable from the shell; the guard keeps
/// it honest).
fn quit_pressed(model: &mut DashboardModel, inbox: &Arc<InterruptInbox>) {
    if !model.is_quitting() {
        begin_quit(model, inbox);
    } else if !model.is_confirming_force() {
        model.request_force();
    }
}

/// Begin the graceful quit drain (ADR-0026): raise the **first** interrupt onto the
/// existing shutdown machine and enter the model's quitting mode so the dashboard
/// renders the drain. **Idempotent** — only the *first* `q` raises an interrupt; a
/// repeated `q` while already quitting is routed by [`quit_pressed`] to the confirm
/// modal instead, so it can never be mistaken for the second (forced) interrupt that
/// only the modal's `y` raises.
fn begin_quit(model: &mut DashboardModel, inbox: &Arc<InterruptInbox>) {
    if model.is_quitting() {
        return;
    }
    model.begin_quitting();
    inbox.raise();
}

/// Apply a pure UI [`intent`](afkd_tui::UiIntent) to the model **unless** the
/// dashboard is already quitting (P0-B). While quitting, every view-changing /
/// model-mutating intent — `LogToggle`, navigation, filter — is ignored so the drain
/// frame (ADR-0026) cannot be navigated away or have the log re-opened over it. Quit
/// (`q`/`Ctrl-C`) is a separate control, not an intent, so it stays live.
///
/// Returns `false` when the intent was gated out (quitting no-op) and `true` when it was
/// applied — the caller's redraw trigger. A within-model no-op intent (`SelectDown` at
/// the last row) still reports `true`: an accepted safe over-count on a real keypress,
/// never idle churn.
fn apply_intent_gated(model: &mut DashboardModel, intent: afkd_tui::UiIntent) -> bool {
    if model.is_quitting() {
        return false;
    }
    model.apply_intent(intent);
    true
}

/// Translate a neutral start/stop request (`s`/`x`) into an engine
/// [`ServiceControl`] for the **selected** service and send it (ADR-0026).
///
/// This is the one place the neutral TUI intent meets the engine control type — the
/// pure model never imports it. The request is **gated** by the selected service's
/// badge: `start` only when it can start (stopped/ERR), `stop` only when it can stop
/// (idle/busy), so a mis-fired key is a silent no-op rather than a bad command. With
/// no control sender (a refused, never-running config) it is a no-op.
///
/// Returns `true` only on the path that actually sends a command (a real transition);
/// the no-sender / no-card / gated-out early-returns yield `false`, so a mis-fired `s`
/// on an already-idle service does not trigger a redraw.
fn send_control(
    control: Option<&ControlSender>,
    model: &mut DashboardModel,
    start: bool,
    recipes: Option<&HashMap<String, SupervisedService>>,
) -> bool {
    let Some(control) = control else { return false };
    let Some(card) = model.selected_card() else {
        return false;
    };
    let gated = if start {
        card.badge.can_start()
    } else {
        card.badge.can_stop()
    };
    if !gated {
        return false;
    }
    let name = card.name.clone();
    let command = if start {
        // Carry the current config-of-record recipe (ADR-0028) so a reloaded-but-stopped
        // service starts onto the NEW config rather than the supervisor's retained spec.
        // With no cor (a refused/never-running config) the recipe is `None` — a plain
        // re-arm from the retained spec, today's behaviour.
        let recipe = recipes
            .and_then(|r| r.get(&name))
            .map(|svc| Box::new(svc.clone()));
        ServiceControl::Start {
            name: name.clone(),
            recipe,
        }
    } else {
        ServiceControl::Stop(name.clone())
    };
    control.send(command);
    // Reflect the in-flight transition immediately (ADR-0026): the engine's later
    // `Armed` / `Paused(true)` confirmation settles the terminal `idle` / `stopped`.
    let edge = if start {
        ServiceEvent::Starting { service: name }
    } else {
        ServiceEvent::Stopping { service: name }
    };
    model.apply(edge, Instant::now());
    true
}

/// Translate a `t` press into an engine [`ServiceControl::Fire`] for the **selected**
/// service and send it — a forced immediate run of any idle service (ADR-0026).
///
/// The sibling of [`send_control`], gated only to an **idle** service ([`Badge::can_fire`]):
/// a fire forces one run of an armed, waiting service whatever its trigger kind. A `t` on a
/// service that is stopped/busy/mid-transition is a silent no-op (mirroring how a mis-fired
/// `s`/`x` is gated out). With no control sender (a refused, never-running config) it is a
/// no-op.
///
/// Returns `true` only on the path that actually sends the command; the no-sender /
/// no-card / gated-out early-returns yield `false`, so a mis-fired `t` does not redraw.
/// Unlike `send_control` it applies **no** optimistic model edge — a fire triggers a run
/// on an already-idle service, and the engine's `FireStarted`/`FireOk` events drive the
/// badge; there is no in-flight *lifecycle* transition to reflect here.
fn fire_selected(control: Option<&ControlSender>, model: &DashboardModel) -> bool {
    let Some(control) = control else { return false };
    let Some(card) = model.selected_card() else {
        return false;
    };
    if !card.badge.can_fire() {
        return false;
    }
    control.send(ServiceControl::Fire {
        name: card.name.clone(),
    });
    true
}

/// Seed the dashboard model from config: the config path, the attach instant, and
/// one card per service (name, trigger label, sandbox indicator), in config order.
fn seed_dashboard(config: &Config, config_path: &Path) -> DashboardModel {
    let registry = sandbox_registry(&config.sandboxes);
    // One launch instant shared by the header uptime and the info-view timing anchors
    // (ADR-0034): the wall-clock anchor below projects from the same `started`.
    let started = Instant::now();
    let cards = config
        .services
        .iter()
        .map(|svc| {
            let mut card = CardModel::seed(
                svc.name.clone(),
                trigger_label(svc),
                uses_in_sandbox(config, svc, &registry),
            );
            // The expanded info-view trigger string is formatted app-side and handed
            // across pre-rendered (ADR-0034 §2): the settings tree never enters the core.
            card.trigger_detail = trigger_detail(svc);
            // Mirror the reconcile-`Added` fold (model.rs): an `autostart false`
            // service is parked `Stopped`, so seed it `Stopped` synchronously rather
            // than flashing the `Starting` default until the async `service_paused(true)`
            // round-trip lands.
            if !svc.autostart {
                card.badge = Badge::Stopped;
            }
            card
        })
        .collect();
    let mut model = DashboardModel::seed(config_path.display().to_string(), started, cards);
    // Read the real wall clock once (ADR-0034 §1): seconds since system-local midnight at
    // launch. The pure core projects every info-view time of day from this + the monotonic
    // `started`, so no clock read enters `afkd-tui`.
    let civil = SystemWallClock::new().civil_now("");
    let started_tod =
        u32::from(civil.hour) * 3600 + u32::from(civil.minute) * 60 + u32::from(civil.second);
    model.set_started_tod(started_tod);
    model
}

/// The cadence is the raw `every` scalar echoed exactly as written (`30s`, `1h`),
/// matching `trigger_detail`; when `every` is absent the label degrades to the
/// bare kind (`"interval"`).
fn trigger_label(service: &Service) -> String {
    let kind = &service.trigger.kind;
    if kind == INTERVAL_KIND {
        if let Some(every) = service.trigger.settings.opt_scalar("every") {
            if !every.is_empty() {
                return format!("interval {every}");
            }
        }
    }
    kind.clone()
}

/// List-valued keys are space-joined; scalar keys are echoed verbatim. Only keys
/// actually set appear; a kind outside the expansion set (gitea, `none`, unknown)
/// degrades to the bare kind — the same value those info-view rows show today.
/// Formatted app-side so the settings tree never enters the pure core (the
/// ADR-0030/ADR-0024 boundary).
fn trigger_detail(service: &Service) -> String {
    let kind = service.trigger.kind.as_str();
    // (key, is_list) in display order, per kind. An empty slice ⇒ the bare-kind fallback.
    let keys: &[(&str, bool)] = if kind == INTERVAL_KIND {
        &[("every", false)]
    } else if kind == DAILY_KIND {
        &[("at", true), ("days", true), ("timezone", false)]
    } else if kind == HOURLY_KIND {
        &[
            ("at", true),
            ("between", true),
            ("days", true),
            ("timezone", false),
        ]
    } else if kind == MONTHLY_KIND {
        &[("day", true), ("at", true), ("timezone", false)]
    } else if kind == WATCH_KIND {
        &[
            ("paths", true),
            ("events", true),
            ("glob", true),
            ("debounce", false),
        ]
    } else if kind == afkd_trello::TRIGGER_KIND {
        &[
            ("board", false),
            ("pick_from", false),
            ("poll_interval", false),
            ("max_attempts", false),
        ]
    } else {
        // gitea (excluded by scope), `none`, and any unknown kind → bare kind.
        return kind.to_string();
    };

    let settings = &service.trigger.settings;
    let mut detail = kind.to_string();
    for (key, is_list) in keys {
        let value = if *is_list {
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
        detail.push_str(&format!(" · {key} {value}"));
    }
    detail
}

/// Forward a real SIGINT into the `inbox` (best-effort): install the system
/// listener and, on a background thread, raise the inbox for each interrupt it
/// delivers. If installation fails the dashboard still drives shutdown via
/// `q`/Ctrl-C, so this is a courtesy, not a requirement.
fn forward_sigint(inbox: &Arc<InterruptInbox>) {
    if let Ok(listener) = SignalListener::install() {
        let inbox = Arc::clone(inbox);
        thread::spawn(move || loop {
            listener.next_interrupt();
            inbox.raise();
        });
    }
}

/// A counting interrupt inbox the dashboard `raise`s and the supervisor drains on:
/// it is a [`SignalSource`] (so the supervisor's existing shutdown machine reads it
/// unchanged) whose interrupts arrive from the TUI (`q`) and a forwarded real
/// SIGINT alike. One shutdown mechanism, not two.
pub(crate) struct InterruptInbox {
    pending: Mutex<usize>,
    woken: Condvar,
}

impl InterruptInbox {
    /// A fresh inbox with no pending interrupts.
    pub(crate) fn new() -> Self {
        Self {
            pending: Mutex::new(0),
            woken: Condvar::new(),
        }
    }

    /// Raise one interrupt, waking a supervisor blocked in `next_interrupt`.
    pub(crate) fn raise(&self) {
        let mut pending = self.pending.lock().unwrap_or_else(|p| p.into_inner());
        *pending += 1;
        self.woken.notify_one();
    }
}

impl SignalSource for InterruptInbox {
    fn next_interrupt(&self) -> Interrupt {
        let mut pending = self.pending.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if *pending > 0 {
                *pending -= 1;
                return Interrupt;
            }
            pending = self.woken.wait(pending).unwrap_or_else(|p| p.into_inner());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_config::{ConfigLoader, MemoryLoader};
    use afkd_engine::supervisor::Supervisor;
    use afkd_system::ChildProcessGroups;
    use afkd_tui::ServiceEvent;

    /// A two-card model with the selection on row 0, for control-gating tests.
    fn control_model() -> DashboardModel {
        DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                CardModel::seed("deploy_stage", "none", false),
                CardModel::seed("nightly_docs", "interval·1h", false),
            ],
        )
    }

    #[test]
    fn send_control_stops_an_idle_selected_service_and_starts_a_stopped_one() {
        // The intent→ServiceControl mapping (ADR-0026): `x` on an idle service sends
        // Stop(name); `s` on a stopped service sends Start(name) — both for the
        // SELECTED row, resolved from the pure model.
        let (sender, rx) = control_channel();
        let mut model = control_model();
        // Arm deploy_stage → idle; selection is on row 0 (deploy_stage).
        model.apply(
            ServiceEvent::Armed {
                service: "deploy_stage".into(),
            },
            Instant::now(),
        );

        // `x` (stop) on the idle selected service → Stop(deploy_stage). `ServiceControl`
        // is no longer `PartialEq` (a recipe carries trait objects, ADR-0028), so the
        // command is asserted via `matches!` on the variant + name.
        send_control(Some(&sender), &mut model, false, None);
        assert!(
            matches!(rx.try_recv().unwrap().command, ServiceControl::Stop(name) if name == "deploy_stage")
        );

        // Now the service is stopped (badge → Paused via the engine event).
        model.apply(
            ServiceEvent::Paused {
                service: "deploy_stage".into(),
                paused: true,
            },
            Instant::now(),
        );
        // `s` (start) on the stopped selected service → Start(deploy_stage).
        send_control(Some(&sender), &mut model, true, None);
        assert!(matches!(
            rx.try_recv().unwrap().command,
            ServiceControl::Start { name, .. } if name == "deploy_stage"
        ));
    }

    #[test]
    fn send_control_is_gated_by_the_selected_badge_state() {
        // Gating (ADR-0026 §key gating): `s` (start) on an IDLE service is a no-op
        // (start needs stopped/ERR); `x` (stop) on a STOPPED service is a no-op
        // (stop needs idle/busy). Neither sends a command.
        let (sender, rx) = control_channel();
        let mut model = control_model();
        model.apply(
            ServiceEvent::Armed {
                service: "deploy_stage".into(),
            },
            Instant::now(),
        );

        // `s` (start) on an idle service: gated out, no command.
        send_control(Some(&sender), &mut model, true, None);
        assert!(rx.try_recv().is_err(), "start on idle must not send");

        // Stop it, then `x` (stop) on the already-stopped service: gated out.
        model.apply(
            ServiceEvent::Paused {
                service: "deploy_stage".into(),
                paused: true,
            },
            Instant::now(),
        );
        send_control(Some(&sender), &mut model, false, None);
        assert!(rx.try_recv().is_err(), "stop on stopped must not send");
    }

    #[test]
    fn send_control_with_no_sender_is_a_noop() {
        // A refused (never-running) config has no control sender: `s`/`x` are inert.
        let mut model = control_model();
        model.apply(
            ServiceEvent::Armed {
                service: "deploy_stage".into(),
            },
            Instant::now(),
        );
        send_control(None, &mut model, false, None); // no panic, nothing to assert beyond that
    }

    /// A two-card model for the fire tests — the sibling of [`control_model`]. Row 0 is a
    /// `none` (operator-only) service, row 1 a scheduled interval one; `t` forces a run of
    /// whichever is selected and idle.
    fn fire_model() -> DashboardModel {
        DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                CardModel::seed("deploy_stage", "none", false),
                CardModel::seed("nightly_docs", "interval·1h", false),
            ],
        )
    }

    #[test]
    fn fire_selected_sends_fire_for_an_idle_service() {
        // AC: `t` on an armed (idle) selected service sends ServiceControl::Fire, whatever
        // its trigger kind (here the `none` service on row 0).
        let (sender, rx) = control_channel();
        let mut model = fire_model();
        model.apply(
            ServiceEvent::Armed {
                service: "deploy_stage".into(),
            },
            Instant::now(),
        );
        assert!(fire_selected(Some(&sender), &model), "a real fire redraws");
        assert!(matches!(
            rx.try_recv().unwrap().command,
            ServiceControl::Fire { name } if name == "deploy_stage"
        ));
    }

    #[test]
    fn fire_selected_fires_any_idle_kind_but_is_gated_by_state() {
        // AC: `t` forces a run of ANY idle service — a scheduled (non-`none`) idle service
        // now fires — but the gate is state-only: a stopped service does not fire.
        let (sender, rx) = control_channel();

        // A scheduled (interval) idle service: select row 1, arm it idle → it FIRES now.
        let mut model = fire_model();
        model.apply_intent(afkd_tui::UiIntent::SelectDown);
        model.apply(
            ServiceEvent::Armed {
                service: "nightly_docs".into(),
            },
            Instant::now(),
        );
        assert!(
            fire_selected(Some(&sender), &model),
            "any idle service fires, whatever its kind"
        );
        assert!(matches!(
            rx.try_recv().unwrap().command,
            ServiceControl::Fire { name } if name == "nightly_docs"
        ));

        // A stopped service (not idle): gated out.
        let mut model = fire_model();
        model.apply(
            ServiceEvent::Paused {
                service: "deploy_stage".into(),
                paused: true,
            },
            Instant::now(),
        );
        assert!(
            !fire_selected(Some(&sender), &model),
            "a stopped service must not fire"
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn fire_selected_with_no_sender_is_a_noop() {
        // A refused (never-running) config has no control sender: `t` is inert.
        let mut model = fire_model();
        model.apply(
            ServiceEvent::Armed {
                service: "deploy_stage".into(),
            },
            Instant::now(),
        );
        assert!(
            !fire_selected(None, &model),
            "no sender ⇒ no fire, no redraw"
        );
    }

    #[test]
    fn begin_quit_is_idempotent_and_raises_exactly_one_interrupt() {
        // `q` → graceful: `begin_quit` enters quitting mode and raises the FIRST
        // interrupt. A repeated `q` while already quitting must NOT raise again — so it
        // can never be mistaken for the second (forced) interrupt that only the modal's
        // `y` (Control::ForceConfirmed) raises.
        let inbox = Arc::new(InterruptInbox::new());
        let mut model = control_model();
        assert!(!model.is_quitting());
        begin_quit(&mut model, &inbox);
        assert!(model.is_quitting(), "q enters quitting mode");
        // Exactly one interrupt is pending now; draining the empty service set with it
        // yields Graceful (one consumed interrupt = graceful).
        begin_quit(&mut model, &inbox); // idempotent: no second raise
        let groups = ChildProcessGroups::new();
        let signals: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&inbox) as Arc<dyn SignalSource + Send + Sync>;
        let outcome = Supervisor::new(Vec::new()).run(signals, groups.as_ref(), &|_| {});
        assert_eq!(
            outcome,
            Shutdown::Graceful,
            "one interrupt → graceful, never forced"
        );
    }

    #[test]
    fn q_raises_one_interrupt_and_confirmed_force_raises_a_second() {
        // The quit machine onto the existing two-interrupt mechanism (ADR-0026): the first
        // `q` raises the FIRST interrupt (graceful), a second `q` raises the modal, and the
        // modal's `y` (ForceConfirmed) raises the SECOND (forced). We assert the raised
        // counts directly against the `SignalSource` the supervisor drains. (The
        // supervisor's own suite proves the second interrupt escalates to `kill_all`.)
        let inbox = Arc::new(InterruptInbox::new());
        let mut model = control_model();
        quit_pressed(&mut model, &inbox); // q → first interrupt
        assert!(model.is_quitting());
        quit_pressed(&mut model, &inbox); // q again → modal, no interrupt
        assert!(model.is_confirming_force());
        // `y` on the modal → the second interrupt.
        dispatch_control(Ok(Control::ForceConfirmed), &mut model, None, &inbox, None);
        // Two interrupts are now consumable through the SignalSource the supervisor reads
        // — the first would drive graceful, the second forced.
        assert!(matches!(inbox.next_interrupt(), Interrupt));
        assert!(matches!(inbox.next_interrupt(), Interrupt));
    }

    #[test]
    fn a_raised_interrupt_drains_the_supervisor_gracefully() {
        // The composite signal source: a TUI `q` (a `raise`) produces the first
        // interrupt the supervisor drains on → Graceful, through the SAME
        // SignalSource seam the real listener satisfies. An empty service set drains
        // immediately once the first interrupt is consumed.
        let inbox = Arc::new(InterruptInbox::new());
        inbox.raise();
        let groups = ChildProcessGroups::new();
        let signals: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&inbox) as Arc<dyn SignalSource + Send + Sync>;
        let outcome = Supervisor::new(Vec::new()).run(signals, groups.as_ref(), &|_| {});
        assert_eq!(outcome, Shutdown::Graceful);
    }

    #[test]
    fn force_is_reachable_after_ctrl_c_while_filter_typing() {
        // P0-A: a Ctrl-C while typing a filter enters quitting mode. `begin_quitting`
        // clears the filter, so `is_filter_typing()` is false — the shell then routes a
        // second `q` through the list key table (not into the filter), raising the
        // confirm modal whose `y` forces. Here we cover the app side: the cleared-typing
        // model lets the modal→`y` flow raise the SECOND interrupt onto the same machine.
        use afkd_tui::UiIntent;
        let inbox = Arc::new(InterruptInbox::new());
        let mut model = control_model();
        // Type a filter.
        model.apply_intent(UiIntent::FilterBegin);
        model.apply_intent(UiIntent::FilterPush('d'));
        assert!(model.is_filter_typing(), "mid-filter before Ctrl-C");
        // Ctrl-C while typing → graceful quit (first interrupt) + quitting mode.
        quit_pressed(&mut model, &inbox); // mirrors Control::Quit handling
        assert!(model.is_quitting());
        // Filter typing is now cleared, so the shell uses the LIST key table where a
        // second `q` raises the modal rather than a filter keystroke.
        assert!(
            !model.is_filter_typing(),
            "quitting cleared the filter (P0-A)"
        );
        // Second `q` → modal; `y` → second interrupt onto the same machine.
        quit_pressed(&mut model, &inbox);
        assert!(model.is_confirming_force());
        dispatch_control(Ok(Control::ForceConfirmed), &mut model, None, &inbox, None);
        assert!(matches!(inbox.next_interrupt(), Interrupt)); // first (graceful)
        assert!(matches!(inbox.next_interrupt(), Interrupt)); // second (forced)
    }

    #[test]
    fn intents_are_gated_while_quitting_so_the_drain_frame_stays() {
        // P0-B: once quitting, a view-changing/model-mutating intent (here `l`,
        // LogToggle) must be a no-op — otherwise it would re-open the log view and hide
        // the ADR-0026 drain-progress frame. Before quitting the same intent applies.
        use afkd_tui::UiIntent;
        let mut model = control_model();
        // Before quitting: `l` opens the log view.
        apply_intent_gated(&mut model, UiIntent::LogToggle);
        assert!(model.is_log_view(), "l opens the log view before quitting");
        // Back to the list, then begin quitting.
        apply_intent_gated(&mut model, UiIntent::LogToggle);
        assert!(!model.is_log_view());
        let inbox = Arc::new(InterruptInbox::new());
        begin_quit(&mut model, &inbox);
        assert!(model.is_quitting());
        // While quitting: `l` is a no-op — the dashboard stays on the (list) drain frame.
        apply_intent_gated(&mut model, UiIntent::LogToggle);
        assert!(
            !model.is_log_view(),
            "l while quitting is gated (P0-B): stays on the drain frame"
        );
        // Navigation is also inert while quitting (selection does not move).
        let before = model.selected_index();
        apply_intent_gated(&mut model, UiIntent::SelectDown);
        assert_eq!(
            model.selected_index(),
            before,
            "navigation gated while quitting"
        );
    }

    #[test]
    fn start_and_navigation_are_inert_while_quitting() {
        // AC-B2 (regression lock): while quitting, BOTH a navigation intent (`SelectDown`)
        // and a start request (`StartSelected`) are no-ops — the existing
        // `apply_intent_gated` / `!is_quitting()` guards keep the drain frame inert. No
        // production change; this pins both halves in one place so a future refactor that
        // folded the guards would trip here.
        use afkd_tui::UiIntent;
        let (sender, rx) = control_channel();
        let inbox = Arc::new(InterruptInbox::new());
        let mut model = control_model();
        // Arm then stop deploy_stage (row 0) so `s` WOULD send Start were it not gated.
        model.apply(
            ServiceEvent::Armed {
                service: "deploy_stage".into(),
            },
            Instant::now(),
        );
        model.apply(
            ServiceEvent::Paused {
                service: "deploy_stage".into(),
                paused: true,
            },
            Instant::now(),
        );
        assert!(
            model.selected_card().unwrap().badge.can_start(),
            "the selected service is startable"
        );

        // Sanity: before quitting, `s` on the stopped selected service is live (sends Start).
        let live = dispatch_control(
            Ok(Control::StartSelected),
            &mut model,
            Some(&sender),
            &inbox,
            None,
        );
        assert!(live.redraw, "StartSelected is live before quitting");
        assert!(matches!(
            rx.try_recv().unwrap().command,
            ServiceControl::Start { name, .. } if name == "deploy_stage"
        ));

        begin_quit(&mut model, &inbox);
        assert!(model.is_quitting());

        // Navigation is inert: `SelectDown` neither moves the selection nor redraws.
        let before = model.selected_index();
        let nav = dispatch_control(
            Ok(Control::Intent(UiIntent::SelectDown)),
            &mut model,
            Some(&sender),
            &inbox,
            None,
        );
        assert!(!nav.redraw, "SelectDown is gated while quitting");
        assert_eq!(
            model.selected_index(),
            before,
            "the selection is frozen while quitting"
        );

        // Start is inert: `StartSelected` raises no control and does not redraw.
        let start = dispatch_control(
            Ok(Control::StartSelected),
            &mut model,
            Some(&sender),
            &inbox,
            None,
        );
        assert!(!start.redraw, "StartSelected is gated while quitting");
        assert!(
            rx.try_recv().is_err(),
            "no control is raised while quitting"
        );
    }

    #[test]
    fn dispatch_i_opens_and_closes_the_info_view() {
        // ADR-0030: an `i` (InfoToggle) intent flows through dispatch_control →
        // apply_intent_gated → the model, opening then closing the info/detail view (no
        // terminal, no new Control variant — it rides the existing Intent path).
        use afkd_tui::UiIntent;
        let inbox = Arc::new(InterruptInbox::new());
        let mut model = control_model();
        assert!(!model.is_info_view());
        let d = dispatch_control(
            Ok(Control::Intent(UiIntent::InfoToggle)),
            &mut model,
            None,
            &inbox,
            None,
        );
        assert_eq!(d.step, Step::Continue);
        assert!(d.redraw, "an applied intent redraws");
        assert!(model.is_info_view(), "i opens the info view");
        // Toggling again returns to the list.
        dispatch_control(
            Ok(Control::Intent(UiIntent::InfoToggle)),
            &mut model,
            None,
            &inbox,
            None,
        );
        assert!(!model.is_info_view(), "i again returns to the list");
    }

    #[test]
    fn dispatch_quit_enters_quitting_and_raises_one_interrupt() {
        let inbox = Arc::new(InterruptInbox::new());
        let mut model = control_model();
        let d = dispatch_control(Ok(Control::Quit), &mut model, None, &inbox, None);
        assert_eq!(
            d.step,
            Step::Continue,
            "quit keeps the loop draining the drain"
        );
        assert!(d.redraw, "entering quitting redraws (the drain frame)");
        assert!(model.is_quitting());
        // Exactly one interrupt is consumable.
        assert!(matches!(inbox.next_interrupt(), Interrupt));
    }

    #[test]
    fn dispatch_first_quit_drains_then_second_shows_confirm_modal() {
        // AC 7/14: the first `q` enters quitting + raises ONE interrupt; a second `q`
        // while draining raises the force-confirm modal and raises NOTHING more (only the
        // modal's `y` forces).
        let inbox = Arc::new(InterruptInbox::new());
        let mut model = control_model();
        let d = dispatch_control(Ok(Control::Quit), &mut model, None, &inbox, None);
        assert_eq!(d.step, Step::Continue);
        assert!(model.is_quitting());
        assert!(
            !model.is_confirming_force(),
            "first q does not show the modal"
        );
        // Second `q`: the modal appears, but no second interrupt is raised yet.
        dispatch_control(Ok(Control::Quit), &mut model, None, &inbox, None);
        assert!(
            model.is_confirming_force(),
            "second q raises the confirm modal"
        );
        // Exactly ONE interrupt is consumable (the first); the second press raised none.
        assert!(matches!(inbox.next_interrupt(), Interrupt));
        // A repeated `q` while the modal is up is a no-op (still no extra interrupt).
        dispatch_control(Ok(Control::Quit), &mut model, None, &inbox, None);
        assert!(model.is_confirming_force());
    }

    #[test]
    fn dispatch_force_confirmed_raises_the_second_interrupt() {
        // AC 7/14: the modal's `y` (ForceConfirmed) raises the SECOND interrupt → the
        // forced kill_all path. Drive q (first) → q (modal) → y (second).
        let inbox = Arc::new(InterruptInbox::new());
        let mut model = control_model();
        dispatch_control(Ok(Control::Quit), &mut model, None, &inbox, None); // first interrupt
        dispatch_control(Ok(Control::Quit), &mut model, None, &inbox, None); // modal up
        let d = dispatch_control(Ok(Control::ForceConfirmed), &mut model, None, &inbox, None);
        assert_eq!(d.step, Step::Continue);
        // Two interrupts are now consumable (first graceful, second forced).
        assert!(matches!(inbox.next_interrupt(), Interrupt));
        assert!(matches!(inbox.next_interrupt(), Interrupt));
    }

    #[test]
    fn dispatch_force_cancelled_returns_to_draining() {
        // AC 7/14: the modal's `n`/`Esc` (ForceCancelled) dismisses it back to plain
        // draining and raises nothing.
        let inbox = Arc::new(InterruptInbox::new());
        let mut model = control_model();
        dispatch_control(Ok(Control::Quit), &mut model, None, &inbox, None); // first interrupt
        dispatch_control(Ok(Control::Quit), &mut model, None, &inbox, None); // modal up
        assert!(model.is_confirming_force());
        let d = dispatch_control(Ok(Control::ForceCancelled), &mut model, None, &inbox, None);
        assert_eq!(d.step, Step::Continue);
        assert!(d.redraw, "dismissing the modal redraws");
        assert!(!model.is_confirming_force(), "cancel dismisses the modal");
        assert!(model.is_quitting(), "still draining after cancel");
        // Only the first interrupt was ever raised.
        assert!(matches!(inbox.next_interrupt(), Interrupt));
    }

    #[test]
    fn abort_quit_while_quitting_flips_model_and_sends_abortshutdown() {
        // `a` while draining flips the model back to Running
        // and sends `ServiceControl::AbortShutdown` to cancel the supervisor's drain. The
        // loop keeps driving (Step::Continue).
        let (sender, rx) = control_channel();
        let inbox = Arc::new(InterruptInbox::new());
        let mut model = control_model();
        dispatch_control(Ok(Control::Quit), &mut model, Some(&sender), &inbox, None);
        assert!(model.is_quitting());
        // Drain the first (graceful) interrupt the `q` raised, so `rx` below is the abort.
        assert!(matches!(inbox.next_interrupt(), Interrupt));

        let d = dispatch_control(
            Ok(Control::AbortQuit),
            &mut model,
            Some(&sender),
            &inbox,
            None,
        );
        assert_eq!(d.step, Step::Continue, "the loop keeps driving after abort");
        assert!(d.redraw, "returning to the dashboard redraws");
        assert!(!model.is_quitting(), "abort returns the model to Running");
        assert!(matches!(
            rx.try_recv().unwrap().command,
            ServiceControl::AbortShutdown
        ));
    }

    #[test]
    fn abort_quit_when_not_quitting_is_inert() {
        // Defensive (the translator emits `AbortQuit` only while quitting): a Running-model
        // `AbortQuit` sends nothing and mutates nothing.
        let (sender, rx) = control_channel();
        let inbox = Arc::new(InterruptInbox::new());
        let mut model = control_model();
        assert!(!model.is_quitting());
        let d = dispatch_control(
            Ok(Control::AbortQuit),
            &mut model,
            Some(&sender),
            &inbox,
            None,
        );
        assert_eq!(d.step, Step::Continue);
        assert!(!d.redraw, "an inert abort does not redraw");
        assert!(!model.is_quitting(), "model unchanged");
        assert!(rx.try_recv().is_err(), "no command sent when not quitting");
    }

    #[test]
    fn first_quit_with_nothing_in_flight_drains_gracefully() {
        // AC 14: with no in-flight fires the first `q` raises one interrupt and the
        // (empty) service set drains immediately to Graceful — no modal needed.
        let inbox = Arc::new(InterruptInbox::new());
        let mut model = control_model();
        dispatch_control(Ok(Control::Quit), &mut model, None, &inbox, None);
        assert!(model.is_quitting());
        assert!(!model.is_confirming_force());
        let groups = ChildProcessGroups::new();
        let signals: Arc<dyn SignalSource + Send + Sync> =
            Arc::clone(&inbox) as Arc<dyn SignalSource + Send + Sync>;
        let outcome = Supervisor::new(Vec::new()).run(signals, groups.as_ref(), &|_| {});
        assert_eq!(
            outcome,
            Shutdown::Graceful,
            "one interrupt + nothing in flight → graceful, no modal"
        );
    }

    #[test]
    fn sigint_path_forces_on_the_second_without_a_modal() {
        // AC 9/17: a real OS SIGINT bypasses the modal entirely — the signal forwarder
        // raises the inbox directly. Two raises yield two consumable interrupts and the
        // model's `is_confirming_force()` stays false (the modal is in-TUI only).
        let inbox = Arc::new(InterruptInbox::new());
        let model = control_model();
        inbox.raise(); // first SIGINT
        inbox.raise(); // second SIGINT → forces directly
        assert!(
            !model.is_confirming_force(),
            "the SIGINT path never sets the modal flag"
        );
        assert!(matches!(inbox.next_interrupt(), Interrupt));
        assert!(matches!(inbox.next_interrupt(), Interrupt));
    }

    #[test]
    fn dispatch_x_stops_the_selected_service() {
        // AC 10: `x` (StopSelected) sends Stop(name) for the selected service through the
        // existing send_control path.
        let inbox = Arc::new(InterruptInbox::new());
        let (sender, rx) = control_channel();
        let mut model = control_model();
        model.apply(
            ServiceEvent::Armed {
                service: "deploy_stage".into(),
            },
            Instant::now(),
        );
        let d = dispatch_control(
            Ok(Control::StopSelected),
            &mut model,
            Some(&sender),
            &inbox,
            None,
        );
        assert_eq!(d.step, Step::Continue);
        assert!(d.redraw, "a real stop transition redraws");
        assert!(matches!(
            rx.try_recv().unwrap().command,
            ServiceControl::Stop(name) if name == "deploy_stage"
        ));
    }

    #[test]
    fn dispatch_start_stop_is_gated_and_inert_while_quitting() {
        let inbox = Arc::new(InterruptInbox::new());
        let (sender, rx) = control_channel();
        let mut model = control_model();
        model.apply(
            ServiceEvent::Armed {
                service: "deploy_stage".into(),
            },
            Instant::now(),
        );

        // `x` (stop) on the idle selected service → Stop(deploy_stage). Matched via
        // `matches!` since `ServiceControl` is no longer `PartialEq` (ADR-0028).
        let d = dispatch_control(
            Ok(Control::StopSelected),
            &mut model,
            Some(&sender),
            &inbox,
            None,
        );
        assert_eq!(d.step, Step::Continue);
        assert!(d.redraw, "a real stop transition redraws");
        assert!(matches!(
            rx.try_recv().unwrap().command,
            ServiceControl::Stop(name) if name == "deploy_stage"
        ));

        // Once quitting, start/stop are inert (fall through the gated arms) — and inert
        // means no redraw.
        begin_quit(&mut model, &inbox);
        let stop = dispatch_control(
            Ok(Control::StopSelected),
            &mut model,
            Some(&sender),
            &inbox,
            None,
        );
        let start = dispatch_control(
            Ok(Control::StartSelected),
            &mut model,
            Some(&sender),
            &inbox,
            None,
        );
        assert!(
            !stop.redraw && !start.redraw,
            "gated-while-quitting start/stop do not redraw"
        );
        assert!(
            rx.try_recv().is_err(),
            "start/stop are inert while quitting"
        );
    }

    #[test]
    fn dispatch_intent_applies_then_is_gated_while_quitting() {
        use afkd_tui::UiIntent;
        let inbox = Arc::new(InterruptInbox::new());
        let mut model = control_model();
        // Before quitting: `l` opens the log view — an applied intent redraws.
        let d = dispatch_control(
            Ok(Control::Intent(UiIntent::LogToggle)),
            &mut model,
            None,
            &inbox,
            None,
        );
        assert!(d.redraw, "an applied intent redraws");
        assert!(model.is_log_view());
        // Back to the list, begin quitting, then `l` is gated.
        dispatch_control(
            Ok(Control::Intent(UiIntent::LogToggle)),
            &mut model,
            None,
            &inbox,
            None,
        );
        begin_quit(&mut model, &inbox);
        let gated = dispatch_control(
            Ok(Control::Intent(UiIntent::LogToggle)),
            &mut model,
            None,
            &inbox,
            None,
        );
        assert!(
            !gated.redraw,
            "an intent gated while quitting does not redraw"
        );
        assert!(
            !model.is_log_view(),
            "intents are gated while quitting (P0-B)"
        );
    }

    #[test]
    fn dispatch_continue_is_a_noop_and_err_stops_the_loop() {
        let inbox = Arc::new(InterruptInbox::new());
        let mut model = control_model();
        // A no-actionable poll keeps the loop going without touching the model — and
        // without a redraw (an idle tick paints nothing).
        assert_eq!(
            dispatch_control(Ok(Control::Continue), &mut model, None, &inbox, None),
            Dispatched {
                step: Step::Continue,
                redraw: false,
            },
        );
        assert!(!model.is_quitting());
        // A terminal read error stops the loop so the RAII guard restores the TTY.
        assert_eq!(
            dispatch_control(Err(()), &mut model, None, &inbox, None),
            Dispatched {
                step: Step::Stop,
                redraw: false,
            },
        );
    }

    #[test]
    fn should_draw_gates_idle_but_paints_on_change_or_heartbeat() {
        // AC #1/#2: an idle, non-heartbeat iteration paints nothing; any change term or
        // the heartbeat paints. Together, ~9 idle iterations/sec skip the paint and the
        // 1 heartbeat/sec paints.
        assert!(
            !should_draw(false, false, false, false),
            "idle paints nothing"
        );
        assert!(should_draw(false, false, false, true), "heartbeat paints");
        assert!(
            should_draw(true, false, false, false),
            "carried keypress paints"
        );
        assert!(
            should_draw(false, true, false, false),
            "a folded event paints"
        );
        assert!(
            should_draw(false, false, true, false),
            "a visible log line paints"
        );
    }

    #[test]
    fn log_redraw_only_when_the_log_view_is_open() {
        // AC #4: a log line paints only where visible — line + log view open. A line while
        // on the main/info view, or no line at all, does not.
        assert!(log_redraw(true, true), "line + log view open → paint");
        assert!(
            !log_redraw(true, false),
            "line while list/info view → no paint"
        );
        assert!(!log_redraw(false, true), "no line → no paint");
    }

    #[test]
    fn should_go_dormant_fires_after_the_idle_timeout_on_the_plain_list() {
        // The plain dashboard nakeds exactly at `last_input + IDLE_TIMEOUT` — not
        // before — and not once it is already dormant (the gate is one-shot per wake).
        let mut model = control_model();
        let last_input = Instant::now();
        // Just short of the timeout: still awake.
        let almost = last_input + IDLE_TIMEOUT - Duration::from_millis(1);
        assert!(
            !should_go_dormant(almost, last_input, &model),
            "under the timeout stays awake"
        );
        // At the timeout: naked.
        let due = last_input + IDLE_TIMEOUT;
        assert!(
            should_go_dormant(due, last_input, &model),
            "the 30s timeout nakeds the plain list"
        );
        // Already dormant: the gate does not re-fire (the driver only enters once).
        model.go_dormant();
        assert!(
            !should_go_dormant(due, last_input, &model),
            "an already-dormant board does not re-enter"
        );
    }

    #[test]
    fn every_key_resets_the_idle_clock_before_re_nakeding() {
        // With the idle clock reset to a keypress instant, the board holds awake right
        // up to the fresh timeout and nakeds only after another full `IDLE_TIMEOUT` — the
        // "every key resets; re-nakeds after another 30s" contract.
        let model = control_model();
        let t_key = Instant::now();
        assert!(
            !should_go_dormant(t_key + IDLE_TIMEOUT - Duration::from_secs(1), t_key, &model),
            "a reset held it awake at 29s"
        );
        assert!(
            should_go_dormant(t_key + IDLE_TIMEOUT, t_key, &model),
            "it re-nakeds a full timeout after the reset"
        );
    }

    #[test]
    fn dormant_is_scoped_to_the_dashboard_not_the_log_or_info_views() {
        // The log/info views never go dormant — the idle timer only nakeds
        // the plain service dashboard, so the wake-swallow can never eat a log/info key.
        let due = Instant::now();
        let last_input = due - IDLE_TIMEOUT - Duration::from_secs(1); // well past the timeout

        let mut logv = control_model();
        logv.apply_intent(afkd_tui::UiIntent::LogToggle); // open the selected service's log
        assert!(logv.is_log_view(), "the log view is open");
        assert!(
            !should_go_dormant(due, last_input, &logv),
            "the log view never nakeds"
        );

        let mut infov = control_model();
        infov.apply_intent(afkd_tui::UiIntent::InfoToggle);
        assert!(infov.is_info_view(), "the info view is open");
        assert!(
            !should_go_dormant(due, last_input, &infov),
            "the info view never nakeds"
        );
    }

    #[test]
    fn wake_clears_dormant_and_redraws() {
        // A swallowed `Wake` (the first dormant key) clears the dormant bit
        // and redraws, so the un-naked frame with the selection highlight back paints next
        // iteration — no normal handler runs.
        let inbox = Arc::new(InterruptInbox::new());
        let mut model = control_model();
        model.go_dormant();
        assert!(model.is_dormant());
        let woke = dispatch_control(Ok(Control::Wake), &mut model, None, &inbox, None);
        assert!(!model.is_dormant(), "wake clears the dormant bit");
        assert!(woke.redraw, "wake forces the un-naked repaint");
        assert_eq!(woke.step, Step::Continue, "wake keeps driving the loop");
    }

    #[test]
    fn dispatch_redraw_tracks_whether_the_control_mutated() {
        // AC #3: a control that mutates visible state redraws; a gated-out one does not.
        let inbox = Arc::new(InterruptInbox::new());
        let (sender, _rx) = control_channel();
        let mut model = control_model();
        // Arm then stop the selected service so `s` is a real start transition.
        model.apply(
            ServiceEvent::Armed {
                service: "deploy_stage".into(),
            },
            Instant::now(),
        );
        model.apply(
            ServiceEvent::Paused {
                service: "deploy_stage".into(),
                paused: true,
            },
            Instant::now(),
        );
        // `s` on a stopped selected service → a real transition → redraw.
        let start = dispatch_control(
            Ok(Control::StartSelected),
            &mut model,
            Some(&sender),
            &inbox,
            None,
        );
        assert!(start.redraw, "a real start transition redraws");

        // A navigation intent is a real keypress → redraw (even at a boundary: a safe
        // over-count).
        let nav = dispatch_control(
            Ok(Control::Intent(afkd_tui::UiIntent::SelectDown)),
            &mut model,
            None,
            &inbox,
            None,
        );
        assert!(nav.redraw, "a navigation keypress redraws");

        // `s` gated out on an idle service (start needs stopped/ERR) → no send, no redraw.
        model.apply(
            ServiceEvent::Armed {
                service: "deploy_stage".into(),
            },
            Instant::now(),
        );
        let gated = dispatch_control(
            Ok(Control::StartSelected),
            &mut model,
            Some(&sender),
            &inbox,
            None,
        );
        assert!(
            !gated.redraw,
            "a gated `s` on an already-idle service does not redraw"
        );
    }

    fn load_src(src: &str) -> Config {
        ConfigLoader::builder()
            .loader(MemoryLoader::new().with("afkd.conf", src))
            .root("afkd.conf")
            .load()
            .unwrap()
    }

    #[test]
    fn build_first_is_ready_for_a_well_formed_config() {
        // `build_first` parity with `run_interactive`'s start-up path: a well-formed
        // config builds ready services (the same construction the interactive run
        // reaches, with a `None` sink here — the hermetic build-and-drop shape).
        let config = load_src(
            r#"service s { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "true" } }"#,
        );
        match crate::build_first(&config, None, None).expect("builds") {
            FirstBuild::Ready { .. } => {}
            FirstBuild::Refused(why) => panic!("unexpected refusal: {why}"),
        }
    }

    #[test]
    fn seed_dashboard_builds_one_card_per_service_with_trigger_labels() {
        // The dashboard model is seeded once from config (ADR-0025: reload removed, the
        // supervisor runs once): one card per service in config order, each with its
        // trigger label (interval cadence appended, watch by kind).
        let path = std::path::Path::new("afkd.conf");
        let config = load_src(
            r#"
            service keep { root "/repo"; trigger interval { every "30s" } on_trigger { run_cmd "true" } }
            service added { root "/repo"; trigger watch { paths "src" } on_trigger { run_cmd "true" } }
            "#,
        );
        let model = seed_dashboard(&config, path);
        assert_eq!(model.cards.len(), 2);
        let keep = model.cards.iter().find(|c| c.name == "keep").unwrap();
        assert_eq!(keep.trigger_label, "interval 30s");
        // The expanded info-view detail is seeded alongside the compact label (ADR-0034).
        assert_eq!(keep.trigger_detail, "interval · every 30s");
        assert_eq!(keep.fires, 0);
        let added = model.cards.iter().find(|c| c.name == "added").unwrap();
        assert_eq!(added.trigger_label, "watch");
        assert_eq!(added.trigger_detail, "watch · paths src");
        assert_eq!(added.fires, 0);
    }

    #[test]
    fn seed_dashboard_parks_an_autostart_false_service_stopped() {
        // Boot seed must mirror the reconcile-`Added` fold: an `autostart false`
        // service renders `Stopped` from the first frame, not a `Starting` flash that
        // waits on the async `service_paused(true)` round-trip. `autostart true`
        // services keep the `Starting` seed (they settle `Idle` on `service_armed`).
        let path = std::path::Path::new("afkd.conf");
        let config = load_src(
            r#"
            service off { root "/repo"; autostart false; trigger interval { every "1s" } on_trigger { run_cmd "true" } }
            service on { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "true" } }
            "#,
        );
        let model = seed_dashboard(&config, path);
        let off = model.cards.iter().find(|c| c.name == "off").unwrap();
        assert_eq!(
            off.badge,
            Badge::Stopped,
            "autostart false seeds Stopped, no Starting flash"
        );
        let on = model.cards.iter().find(|c| c.name == "on").unwrap();
        assert_eq!(
            on.badge,
            Badge::Starting,
            "autostart true keeps the Starting seed"
        );
    }

    /// Build a one-service config with the given `trigger <body>` and return that
    /// service's info-view trigger detail (ADR-0034).
    fn detail_of(trigger_body: &str) -> String {
        let src = format!(
            r#"service s {{ root "/repo"; trigger {trigger_body} on_trigger {{ run_cmd "true" }} }}"#
        );
        let config = load_src(&src);
        let svc = config.services.iter().find(|s| s.name == "s").unwrap();
        trigger_detail(svc)
    }

    #[test]
    fn trigger_detail_expands_each_kind() {
        // One worked string per kind in the expansion set (ADR-0034 §5).
        assert_eq!(
            detail_of(r#"interval { every "30s" }"#),
            "interval · every 30s"
        );
        assert_eq!(
            detail_of(r#"daily { at "09:00"; days "mon" "tue"; timezone "Europe/Amsterdam" }"#),
            "daily · at 09:00 · days mon tue · timezone Europe/Amsterdam"
        );
        assert_eq!(
            detail_of(r#"hourly { at ":15"; between "08:00" "20:00" }"#),
            "hourly · at :15 · between 08:00 20:00"
        );
        assert_eq!(
            detail_of(
                r#"monthly { day "1" "15" "last"; at "09:00"; timezone "Europe/Amsterdam" }"#
            ),
            "monthly · day 1 15 last · at 09:00 · timezone Europe/Amsterdam"
        );
        assert_eq!(
            detail_of(
                r#"watch { paths "docs/"; events "modify"; glob "**/*.md"; debounce "500ms" }"#
            ),
            "watch · paths docs/ · events modify · glob **/*.md · debounce 500ms"
        );
        assert_eq!(
            detail_of(
                r#"trello { board "myboard"; pick_from "Inbox"; poll_interval "10s"; max_attempts "1" }"#
            ),
            "trello · board myboard · pick_from Inbox · poll_interval 10s · max_attempts 1"
        );
    }

    #[test]
    fn trigger_detail_shows_only_set_keys() {
        // A daily with just `at` omits the unset days/timezone keys entirely (ADR-0034 §5).
        assert_eq!(detail_of(r#"daily { at "09:00" }"#), "daily · at 09:00");
    }

    #[test]
    fn trigger_detail_degrades_to_bare_kind_outside_the_set() {
        // gitea is excluded by scope → bare kind; an unknown kind degrades gracefully.
        assert_eq!(detail_of(r#"gitea { }"#), "gitea");
        assert_eq!(detail_of(r#"made_up_kind { foo "bar" }"#), "made_up_kind");
    }

    #[test]
    fn none_trigger_renders_as_the_bare_kind() {
        // A `none` trigger has no settings, so both the compact label and the expanded
        // info-view detail render as the bare `"none"` (no settings row) — the braced and
        // braceless config forms are identical here (regression lock; `none` is outside
        // the expansion set).
        assert_eq!(detail_of(r#"none { }"#), "none");
        assert_eq!(label_of(r#"none { }"#), "none");
        // Braceless form loads and renders the same.
        let config = load_src(r#"service s { trigger none on_trigger { run_cmd "true" } }"#);
        let svc = config.services.iter().find(|s| s.name == "s").unwrap();
        assert_eq!(trigger_detail(svc), "none");
        assert_eq!(trigger_label(svc), "none");
    }

    /// Build a one-service config with the given `trigger <body>` and return that
    /// service's compact dashboard-row trigger label.
    fn label_of(trigger_body: &str) -> String {
        let src = format!(
            r#"service s {{ root "/repo"; trigger {trigger_body} on_trigger {{ run_cmd "true" }} }}"#
        );
        let config = load_src(&src);
        let svc = config.services.iter().find(|s| s.name == "s").unwrap();
        trigger_label(svc)
    }

    #[test]
    fn trigger_label_echoes_written_interval_unit() {
        // The cadence is the raw `every` scalar, not a seconds-normalised reformat: an
        // `every 1h` reads `interval 1h`, never `interval 3600s`.
        assert_eq!(label_of(r#"interval { every "1h" }"#), "interval 1h");
        assert_eq!(label_of(r#"interval { every "2m" }"#), "interval 2m");
        assert_eq!(label_of(r#"interval { every "30s" }"#), "interval 30s");
        // No `every` set ⇒ bare kind (the config carries no scalar to echo).
        assert_eq!(label_of(r#"interval { }"#), "interval");
    }

    #[test]
    fn trigger_label_and_detail_agree_on_interval_cadence() {
        // Both renderers read the same raw `every` scalar (ADR-0034 verbatim echo), so the
        // compact row label and the expanded info-view detail name the same cadence.
        assert_eq!(label_of(r#"interval { every "1h" }"#), "interval 1h");
        assert!(detail_of(r#"interval { every "1h" }"#).contains("every 1h"));
    }

    // ---- ADR-0028 cold reload: reload / restart / stop-edge wiring ------------

    /// A no-op per-service sink factory for tests (the default console sink).
    fn test_sink(_name: &str) -> Arc<dyn afkd_engine::log::LogSink> {
        SupervisedService::stdio_sink()
    }

    /// Write `src` to a unique temp config file and seed the model + config-of-record +
    /// chokepoint from it (the start-up build path), returning the pieces a reload test
    /// drives. The chokepoint is a plain (no-confiner) `new()`.
    fn reload_setup(
        tag: &str,
        src: &str,
    ) -> (
        std::path::PathBuf,
        DashboardModel,
        ConfigOfRecord,
        Arc<ChildProcessGroups>,
    ) {
        reload_setup_files(tag, src, &[])
    }

    /// [`reload_setup`] over an `include` graph: `src` is the root `afkd.conf`, and each
    /// `(name, text)` in `included` is written beside it.
    fn reload_setup_files(
        tag: &str,
        src: &str,
        included: &[(&str, &str)],
    ) -> (
        std::path::PathBuf,
        DashboardModel,
        ConfigOfRecord,
        Arc<ChildProcessGroups>,
    ) {
        let dir = std::env::temp_dir().join(format!("afkd-itest-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("afkd.conf");
        std::fs::write(&path, src).expect("write config");
        for (name, text) in included {
            std::fs::write(dir.join(name), text).expect("write included config");
        }
        let config = crate::load(&path).expect("config loads");
        let model = seed_dashboard(&config, &path);
        let (process_groups, services) = match build_first(&config, None, None).expect("builds") {
            FirstBuild::Ready {
                process_groups,
                services,
            } => (process_groups, services),
            FirstBuild::Refused(why) => panic!("fixture build refused: {why}"),
        };
        let recipes = services
            .iter()
            .map(|s| (s.name.clone(), s.clone()))
            .collect();
        (
            path,
            model,
            ConfigOfRecord {
                config,
                recipes,
                ..Default::default()
            },
            process_groups,
        )
    }

    /// Mark each named card as running (armed → idle), so the reconcile "running" set
    /// and the `r` routing see a live instance.
    fn mark_running(model: &mut DashboardModel, names: &[&str]) {
        for name in names {
            model.apply(
                ServiceEvent::Armed {
                    service: (*name).into(),
                },
                Instant::now(),
            );
        }
    }

    /// Count the `Insert`/`Start`/`Stop` commands on the receiver, by variant.
    fn classify(
        rx: &std::sync::mpsc::Receiver<afkd_engine::control::ControlRequest>,
    ) -> (usize, usize, usize) {
        let mut inserts = 0;
        let mut starts = 0;
        let mut stops = 0;
        for req in rx.try_iter() {
            match req.command {
                ServiceControl::Insert(_) => inserts += 1,
                ServiceControl::Start { .. } => starts += 1,
                ServiceControl::Stop(_) => stops += 1,
                // A reload issues no fire/restart/abort; ignore any of them if one ever
                // rides the same receiver.
                ServiceControl::Fire { .. }
                | ServiceControl::Restart { .. }
                | ServiceControl::AbortShutdown => {}
            }
        }
        (inserts, starts, stops)
    }

    #[test]
    fn reload_summary_emits_the_locked_strings() {
        // The C1 locked table, exact: sentence case, colon separator, no `~`/`+`/`-`.
        // A reconcile from the four category counts. `reload_summary` counts `changed`
        // (drifted replaced + adopted, run-state-agnostic), so the closure builds that
        // field; `stale` (running-only + adopted) mirrors it here since every `changed`
        // case is running, but the two are distinct fields.
        // `orphaned` and `dropped` are the two contributors to `removed`; the closure
        // takes both so cases can prove the summary counts their sum, not either alone.
        // Every adopted id here drifted while it was away, so it lands in `changed` too —
        // the overlap the summary has to subtract out.
        let recon =
            |added: usize, orphaned: usize, dropped: usize, changed: usize, adopted: usize| {
                // drifted replaced + adopted, folded in the order the engine builds them.
                let drifted: Vec<String> = (0..changed)
                    .map(|i| format!("c{i}"))
                    .chain((0..adopted).map(|i| format!("d{i}")))
                    .collect();
                Reconcile {
                    added: (0..added).map(|i| format!("a{i}")).collect(),
                    replaced: vec![],
                    orphaned: (0..orphaned).map(|i| format!("o{i}")).collect(),
                    dropped: (0..dropped).map(|i| format!("p{i}")).collect(),
                    adopted: (0..adopted).map(|i| format!("d{i}")).collect(),
                    stale: drifted.clone(),
                    changed: drifted,
                    orphan_defs: HashMap::new(),
                }
            };

        // The other adopt shape: an orphan re-added verbatim is adopted and NOT changed, so
        // `changed` is empty while `adopted` is not. The summary's changed count is a set
        // difference for exactly this case — `changed.len() - adopted.len()` would underflow.
        let verbatim_adopt = |added: usize| Reconcile {
            added: (0..added).map(|i| format!("a{i}")).collect(),
            replaced: vec![],
            orphaned: vec![],
            dropped: vec![],
            adopted: vec!["d0".to_string()],
            stale: vec![],
            changed: vec![],
            orphan_defs: HashMap::new(),
        };

        let cases: &[(Reconcile, &str)] = &[
            (recon(0, 0, 0, 0, 0), "Config reloaded: no changes"),
            (recon(0, 0, 0, 1, 0), "Config reloaded: 1 service changed"),
            (recon(0, 0, 0, 3, 0), "Config reloaded: 3 services changed"),
            (recon(2, 0, 0, 0, 0), "Config reloaded: 2 services added"),
            (recon(0, 1, 0, 0, 0), "Config reloaded: 1 service removed"),
            // Dropped-only: a not-running removed service still spells the noun (C3).
            (recon(0, 0, 1, 0, 0), "Config reloaded: 1 service removed"),
            // Orphaned + dropped both fold into `removed`: the count is their sum (C4).
            (recon(0, 1, 1, 0, 0), "Config reloaded: 2 services removed"),
            (
                recon(2, 1, 0, 1, 0),
                "Config reloaded: 2 added, 1 removed, 1 changed",
            ),
            (recon(1, 0, 0, 0, 1), "Config reloaded: 1 added, 1 adopted"),
            // A verbatim re-adopt, alone and beside an add: the adopted id is not `changed`.
            (verbatim_adopt(0), "Config reloaded: 1 service adopted"),
            (verbatim_adopt(1), "Config reloaded: 1 added, 1 adopted"),
        ];
        for (result, expected) in cases {
            let got = reload_summary(result);
            assert_eq!(&got, expected, "got {got:?}");
            // No diagnostic sigils survive in any summary (C4).
            for forbidden in ['~', '+', '-'] {
                assert!(
                    !got.contains(forbidden),
                    "summary carries {forbidden:?}: {got:?}"
                );
            }
        }
    }

    #[test]
    fn reload_success_reports_a_summary_and_swaps_the_cor() {
        let (path, mut model, cor, groups) = reload_setup(
            "reload-ok",
            r#"service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "x" } }"#,
        );
        mark_running(&mut model, &["a"]);
        let make_sink = test_sink;
        let mut rs = ReloadState {
            config_path: path.as_path(),
            process_groups: groups,
            sink_for: &make_sink,
            reporter: Arc::new(afkd_engine::report::NoopReporter),
            cor,
            pending_restart: HashSet::new(),
            pending_drop: HashSet::new(),
        };
        // Edit the body (a replace of a running service → drift), reload.
        std::fs::write(
            &path,
            r#"service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "EDITED" } }"#,
        )
        .unwrap();
        let (_sender, _rx) = control_channel();
        reload_now(&mut rs, &mut model, Some(&_sender));
        let now = Instant::now();
        // A successful reload reports a summary naming the drift.
        let flash = model
            .flash_message(now)
            .expect("a successful reload flashes");
        assert_eq!(flash, "Config reloaded: 1 service changed", "got {flash:?}");
        // The cor swapped to the edited config.
        assert!(rs.cor.config.services.iter().any(|s| s.name == "a"));
        // A running edited service is marked stale.
        assert!(model.cards.iter().find(|c| c.name == "a").unwrap().stale);
    }

    #[test]
    fn reload_noop_reports_config_unchanged() {
        let (path, mut model, cor, groups) = reload_setup(
            "reload-noop",
            r#"service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "x" } }"#,
        );
        mark_running(&mut model, &["a"]);
        let before: Vec<String> = cor.config.services.iter().map(|s| s.name.clone()).collect();
        let make_sink = test_sink;
        let mut rs = ReloadState {
            config_path: path.as_path(),
            process_groups: groups,
            sink_for: &make_sink,
            reporter: Arc::new(afkd_engine::report::NoopReporter),
            cor,
            pending_restart: HashSet::new(),
            pending_drop: HashSet::new(),
        };
        // Write the identical config back: the freshly built config equals the cor.
        std::fs::write(
            &path,
            r#"service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "x" } }"#,
        )
        .unwrap();
        let (sender, rx) = control_channel();
        reload_now(&mut rs, &mut model, Some(&sender));
        assert_eq!(
            model.flash_message(Instant::now()),
            Some("Config unchanged")
        );
        assert_eq!(classify(&rx), (0, 0, 0), "a no-op touches nothing running");
        let after: Vec<String> = rs
            .cor
            .config
            .services
            .iter()
            .map(|s| s.name.clone())
            .collect();
        assert_eq!(before, after, "the cor service set is unchanged");
    }

    /// The root of the multi-file regression-lock fixture. A realistic shape: consts and
    /// a shared agent in the root, the services spliced in from an `include`.
    const LOCK_ROOT: &str = r#"const MODEL "opus"
const REPO "/repo"

agent shared {
  timeout 1m
  worker claude { model "@{MODEL}"; skills code/review git/commit }
}

workflow helper {
  run_agent shared
}

include "services.conf"
"#;

    const LOCK_SERVICES: &str = r#"service alpha {
  work_dir "@{REPO}"
  trigger interval { every "1s" }
  run { run_workflow helper }
}

service beta {
  work_dir "@{REPO}"
  trigger interval { every "5s" }
  run { run_cmd "beta" }
}
"#;

    #[test]
    fn reload_after_a_comment_in_the_root_stales_nothing_end_to_end() {
        // Before span-blind comparison this comment pushed every line of `agent shared`
        // and of the `include` down by one, so both services drifted and the only safe
        // response was to restart the lot — the disruption the marker exists to avoid.
        let (path, mut model, cor, groups) = reload_setup_files(
            "reload-comment-lock",
            LOCK_ROOT,
            &[("services.conf", LOCK_SERVICES)],
        );
        mark_running(&mut model, &["alpha", "beta"]);
        let make_sink = test_sink;
        let mut rs = ReloadState {
            config_path: path.as_path(),
            process_groups: groups,
            sink_for: &make_sink,
            reporter: Arc::new(afkd_engine::report::NoopReporter),
            cor,
            pending_restart: HashSet::new(),
            pending_drop: HashSet::new(),
        };
        std::fs::write(&path, format!("# a note about this config\n{LOCK_ROOT}")).unwrap();

        let (sender, rx) = control_channel();
        reload_now(&mut rs, &mut model, Some(&sender));

        assert_eq!(
            model.flash_message(Instant::now()),
            Some("Config unchanged"),
            "a comment is not a change"
        );
        assert_eq!(classify(&rx), (0, 0, 0), "nothing running is touched");
        assert!(
            model.cards.iter().all(|c| !c.stale),
            "a comment marked a card stale"
        );
    }

    #[test]
    fn reload_after_respelling_a_trigger_duration_stales_nothing_end_to_end() {
        // Before this seam the opaque scalar's spelling was its identity and `alpha` drifted.
        let (path, mut model, cor, groups) = reload_setup_files(
            "reload-duration-respell",
            LOCK_ROOT,
            &[("services.conf", LOCK_SERVICES)],
        );
        mark_running(&mut model, &["alpha", "beta"]);
        let make_sink = test_sink;
        let mut rs = ReloadState {
            config_path: path.as_path(),
            process_groups: groups,
            sink_for: &make_sink,
            reporter: Arc::new(afkd_engine::report::NoopReporter),
            cor,
            pending_restart: HashSet::new(),
            pending_drop: HashSet::new(),
        };
        // The respelling lives in the included services file; the root is untouched.
        let services = path.parent().unwrap().join("services.conf");
        std::fs::write(
            &services,
            LOCK_SERVICES.replace("every \"1s\"", "every \"1000ms\""),
        )
        .unwrap();

        let (sender, rx) = control_channel();
        reload_now(&mut rs, &mut model, Some(&sender));

        assert_eq!(
            model.flash_message(Instant::now()),
            Some("Config unchanged"),
            "a respelled duration is not a change"
        );
        assert_eq!(classify(&rx), (0, 0, 0), "nothing running is touched");
        assert!(
            model.cards.iter().all(|c| !c.stale),
            "a respelled duration marked a card stale"
        );
    }

    #[test]
    fn reload_after_editing_a_shared_agent_stales_every_service_reaching_it() {
        // The other half of the same seam: a real edit to a shared agent, in the root of
        // the same `include` graph, stales exactly the service that reaches it through
        // `helper` — and leaves `beta`, which reaches nothing shared, alone.
        let (path, mut model, cor, groups) = reload_setup_files(
            "reload-agent-drift",
            LOCK_ROOT,
            &[("services.conf", LOCK_SERVICES)],
        );
        mark_running(&mut model, &["alpha", "beta"]);
        let make_sink = test_sink;
        let mut rs = ReloadState {
            config_path: path.as_path(),
            process_groups: groups,
            sink_for: &make_sink,
            reporter: Arc::new(afkd_engine::report::NoopReporter),
            cor,
            pending_restart: HashSet::new(),
            pending_drop: HashSet::new(),
        };
        // A comment *and* a real edit: the comment must not widen the blast radius.
        std::fs::write(
            &path,
            format!("# a note\n{}", LOCK_ROOT.replace("\"opus\"", "\"haiku\"")),
        )
        .unwrap();

        let (sender, rx) = control_channel();
        reload_now(&mut rs, &mut model, Some(&sender));

        let flash = model.flash_message(Instant::now()).expect("a summary");
        assert_eq!(flash, "Config reloaded: 1 service changed", "got {flash:?}");
        assert_eq!(
            classify(&rx),
            (0, 0, 0),
            "a drift issues no insert/start/stop"
        );
        let stale: Vec<&str> = model
            .cards
            .iter()
            .filter(|c| c.stale)
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(stale, vec!["alpha"], "only the agent's reader is stale");
    }

    #[test]
    fn reload_after_reordering_a_shared_agents_skills_stales_nothing_end_to_end() {
        // ADR-0017 §3, through the same real `reload_now` seam: a **reordered** `skills`
        // list on the agent `alpha` reaches is not a change. Skill order is not semantic —
        // resolve → link → grant is order-independent and shadowing is by search-root
        // precedence — so `StripSpans` sorts the list before the comparison and
        // `variant_name` before it hashes. This is the observable half of that: had only
        // one of the two sorted, the reload would say "unchanged" here while the variant
        // registry minted a different agent.
        //
        // The sibling above (`…_editing_a_shared_agent_…`) edits the same block's `model`
        // and stales `alpha`, so this row cannot pass by the fixture being unreachable.
        let (path, mut model, cor, groups) = reload_setup_files(
            "reload-skill-order-lock",
            LOCK_ROOT,
            &[("services.conf", LOCK_SERVICES)],
        );
        mark_running(&mut model, &["alpha", "beta"]);
        let make_sink = test_sink;
        let mut rs = ReloadState {
            config_path: path.as_path(),
            process_groups: groups,
            sink_for: &make_sink,
            reporter: Arc::new(afkd_engine::report::NoopReporter),
            cor,
            pending_restart: HashSet::new(),
            pending_drop: HashSet::new(),
        };
        let reordered = LOCK_ROOT.replace(
            "skills code/review git/commit",
            "skills git/commit code/review",
        );
        assert_ne!(reordered, LOCK_ROOT, "the fixture does not actually differ");
        std::fs::write(&path, &reordered).unwrap();

        let (sender, rx) = control_channel();
        reload_now(&mut rs, &mut model, Some(&sender));

        assert_eq!(
            model.flash_message(Instant::now()),
            Some("Config unchanged"),
            "a reordered skills list is not a change"
        );
        assert_eq!(classify(&rx), (0, 0, 0), "nothing running is touched");
        assert!(
            model.cards.iter().all(|c| !c.stale),
            "a reordered skills list marked a card stale"
        );
    }

    #[test]
    fn reload_stopped_drift_counts_as_changed() {
        // A single *stopped* service whose body is edited: the config differs (so not a
        // no-op) and the drift is counted run-state-agnostically → "1 service changed". The
        // `*` marker stays running-only, so the stopped card carries none. Still never the
        // byte-identical "Config unchanged" no-op, and nothing running is touched.
        let (path, mut model, cor, groups) = reload_setup(
            "reload-empty-diff",
            r#"service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "x" } }"#,
        );
        // Seeded cards start `Starting` (a running badge); settle `a` to `Stopped` so the
        // edited body lands in `replaced` and `stale` (running-only) stays empty.
        model.apply(
            ServiceEvent::Paused {
                service: "a".into(),
                paused: true,
            },
            Instant::now(),
        );
        let make_sink = test_sink;
        let mut rs = ReloadState {
            config_path: path.as_path(),
            process_groups: groups,
            sink_for: &make_sink,
            reporter: Arc::new(afkd_engine::report::NoopReporter),
            cor,
            pending_restart: HashSet::new(),
            pending_drop: HashSet::new(),
        };
        std::fs::write(
            &path,
            r#"service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "EDITED" } }"#,
        )
        .unwrap();
        let (sender, rx) = control_channel();
        reload_now(&mut rs, &mut model, Some(&sender));
        let flash = model
            .flash_message(Instant::now())
            .expect("a changed reload flashes");
        // The stopped service's body drifted → counted as changed, run-state-agnostic;
        // never the byte-identical "Config unchanged" no-op.
        assert_eq!(flash, "Config reloaded: 1 service changed", "got {flash:?}");
        assert_ne!(flash, "Config unchanged", "a changed config is not a no-op");
        assert_eq!(classify(&rx), (0, 0, 0), "stopped drift touches nothing");
        // The `*` marker is running-only: a stopped drift carries none.
        assert!(
            !model.cards.iter().find(|c| c.name == "a").unwrap().stale,
            "a stopped drift gets no `*` marker"
        );
    }

    #[test]
    fn reload_failure_keeps_last_good_and_flashes() {
        let (path, mut model, cor, groups) = reload_setup(
            "reload-bad",
            r#"service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "x" } }"#,
        );
        let make_sink = test_sink;
        let mut rs = ReloadState {
            config_path: path.as_path(),
            process_groups: groups,
            sink_for: &make_sink,
            reporter: Arc::new(afkd_engine::report::NoopReporter),
            cor,
            pending_restart: HashSet::new(),
            pending_drop: HashSet::new(),
        };
        let before: Vec<String> = rs
            .cor
            .config
            .services
            .iter()
            .map(|s| s.name.clone())
            .collect();
        // A malformed edit: an unknown trigger kind.
        std::fs::write(&path, r#"service a { trigger bogus { } }"#).unwrap();
        let (sender, rx) = control_channel();
        reload_now(&mut rs, &mut model, Some(&sender));
        let now = Instant::now();
        let flash = model.flash_message(now).expect("a failed reload flashes");
        assert!(flash.contains("reload failed"), "got {flash:?}");
        assert!(
            flash.contains("previous config still active"),
            "a failed reload states the old config stands: {flash:?}"
        );
        assert!(
            !flash.contains('—'),
            "the reload-failure flash uses a plain hyphen, not an em dash: {flash:?}"
        );
        let after: Vec<String> = rs
            .cor
            .config
            .services
            .iter()
            .map(|s| s.name.clone())
            .collect();
        assert_eq!(before, after, "the last-good cor is untouched");
        assert_eq!(
            classify(&rx),
            (0, 0, 0),
            "a failed reload touches nothing running"
        );
    }

    #[test]
    fn reload_refusing_a_new_confiner_need_keeps_last_good_and_flashes() {
        // Feedback #1 end-to-end: a no-confiner session reloaded with an edit that adds
        // an `in_sandbox` is refused at reload time — flash set, cor unchanged, nothing
        // running touched.
        let (path, mut model, cor, groups) = reload_setup(
            "reload-confiner",
            r#"service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "x" } }"#,
        );
        mark_running(&mut model, &["a"]);
        let make_sink = test_sink;
        let mut rs = ReloadState {
            config_path: path.as_path(),
            process_groups: groups,
            sink_for: &make_sink,
            reporter: Arc::new(afkd_engine::report::NoopReporter),
            cor,
            pending_restart: HashSet::new(),
            pending_drop: HashSet::new(),
        };
        std::fs::write(
            &path,
            r#"
            sandbox repo-only { network none; read_write "/repo" }
            service a {
              root "/repo"
              trigger interval { every "1s" }
              on_trigger { in_sandbox repo-only { run_cmd "x" } }
            }
            "#,
        )
        .unwrap();
        let (sender, rx) = control_channel();
        reload_now(&mut rs, &mut model, Some(&sender));
        let flash = model
            .flash_message(Instant::now())
            .expect("the confiner-presence refusal flashes");
        assert!(
            flash.contains("previous config still active"),
            "a refused reload states the old config stands: {flash:?}"
        );
        assert!(
            !flash.contains('—'),
            "the reload-refusal flash uses a plain hyphen, not an em dash: {flash:?}"
        );
        // The cor still has the original unconfined service body (no swap).
        assert_eq!(classify(&rx), (0, 0, 0), "nothing running is touched");
    }

    #[test]
    fn reload_adds_an_autostart_default_service_and_arms_it() {
        // `b` has no `autostart` key → resolves true → reload arms it, matching boot.
        let (path, mut model, cor, groups) = reload_setup(
            "reload-add",
            r#"service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "x" } }"#,
        );
        mark_running(&mut model, &["a"]);
        let make_sink = test_sink;
        let mut rs = ReloadState {
            config_path: path.as_path(),
            process_groups: groups,
            sink_for: &make_sink,
            reporter: Arc::new(afkd_engine::report::NoopReporter),
            cor,
            pending_restart: HashSet::new(),
            pending_drop: HashSet::new(),
        };
        std::fs::write(
            &path,
            r#"
            service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "x" } }
            service b { root "/repo"; trigger interval { every "2s" } on_trigger { run_cmd "y" } }
            "#,
        )
        .unwrap();
        let (sender, rx) = control_channel();
        reload_now(&mut rs, &mut model, Some(&sender));
        // One Insert AND one Start (arming b), no Stop.
        assert_eq!(classify(&rx), (1, 1, 0));
        // The new card is present, reflecting the arm (Starting), with its trigger label.
        // The async `service_armed` later settles it Idle (model reducer, tested there).
        let b = model
            .cards
            .iter()
            .find(|c| c.name == "b")
            .expect("b card added");
        assert_eq!(b.badge, Badge::Starting, "an autostart add arms on reload");
        assert_eq!(b.trigger_label, "interval 2s");
    }

    #[test]
    fn reload_adds_an_autostart_false_service_as_stopped() {
        // `b` has `autostart false` → reload parks it Stopped (Insert only), as before.
        let (path, mut model, cor, groups) = reload_setup(
            "reload-add-off",
            r#"service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "x" } }"#,
        );
        mark_running(&mut model, &["a"]);
        let make_sink = test_sink;
        let mut rs = ReloadState {
            config_path: path.as_path(),
            process_groups: groups,
            sink_for: &make_sink,
            reporter: Arc::new(afkd_engine::report::NoopReporter),
            cor,
            pending_restart: HashSet::new(),
            pending_drop: HashSet::new(),
        };
        std::fs::write(
            &path,
            r#"
            service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "x" } }
            service b { root "/repo"; autostart false; trigger interval { every "2s" } on_trigger { run_cmd "y" } }
            "#,
        )
        .unwrap();
        let (sender, rx) = control_channel();
        reload_now(&mut rs, &mut model, Some(&sender));
        // Exactly one Insert (for b), no Start/Stop.
        assert_eq!(classify(&rx), (1, 0, 0));
        // The new card is present, seeded Stopped, with its trigger label.
        let b = model
            .cards
            .iter()
            .find(|c| c.name == "b")
            .expect("b card added");
        assert_eq!(b.badge, Badge::Stopped, "autostart false parks Stopped");
        assert_eq!(b.trigger_label, "interval 2s");
    }

    #[test]
    fn reload_marks_a_removed_running_service_orphan() {
        let (path, mut model, cor, groups) = reload_setup(
            "reload-orphan",
            r#"
            service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "x" } }
            service b { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "y" } }
            "#,
        );
        mark_running(&mut model, &["a", "b"]);
        let make_sink = test_sink;
        let mut rs = ReloadState {
            config_path: path.as_path(),
            process_groups: groups,
            sink_for: &make_sink,
            reporter: Arc::new(afkd_engine::report::NoopReporter),
            cor,
            pending_restart: HashSet::new(),
            pending_drop: HashSet::new(),
        };
        std::fs::write(
            &path,
            r#"service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "x" } }"#,
        )
        .unwrap();
        let (sender, _rx) = control_channel();
        reload_now(&mut rs, &mut model, Some(&sender));
        let b = model.cards.iter().find(|c| c.name == "b").unwrap();
        assert!(b.orphan, "a removed-but-running service is flagged orphan");
        assert_eq!(b.badge, Badge::Idle, "the orphan keeps its running badge");
    }

    #[test]
    fn reload_drops_a_removed_stopped_service_card() {
        // The bug: a service removed from the config while NOT running was silently kept.
        // Now its card is dropped synchronously on apply, the flash counts it as removed,
        // and no engine command is emitted — the parked `Stopped` entry stays inert.
        // `a` sits on line 1 in both the old and new config so its `EffectiveDef` (which
        // includes the source `line`) is unchanged — only `b` differs, and it is dropped.
        let (path, mut model, cor, groups) = reload_setup(
            "reload-dropped",
            r#"service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "x" } }
service b { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "y" } }"#,
        );
        // `a` runs; settle `b` to `Stopped` (a not-running badge) so removing it is the
        // dropped case, not orphaned.
        mark_running(&mut model, &["a"]);
        model.apply(
            ServiceEvent::Paused {
                service: "b".into(),
                paused: true,
            },
            Instant::now(),
        );
        let make_sink = test_sink;
        let mut rs = ReloadState {
            config_path: path.as_path(),
            process_groups: groups,
            sink_for: &make_sink,
            reporter: Arc::new(afkd_engine::report::NoopReporter),
            cor,
            pending_restart: HashSet::new(),
            pending_drop: HashSet::new(),
        };
        std::fs::write(
            &path,
            r#"service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "x" } }"#,
        )
        .unwrap();
        let (sender, rx) = control_channel();
        reload_now(&mut rs, &mut model, Some(&sender));
        // The dropped card is gone; the untouched card remains.
        assert!(
            !model.cards.iter().any(|c| c.name == "b"),
            "the removed-and-stopped card is dropped"
        );
        assert!(
            model.cards.iter().any(|c| c.name == "a"),
            "the retained service keeps its card"
        );
        // No engine command for `b` (nor anything else) — Ctrl-R executes nothing.
        assert_eq!(classify(&rx), (0, 0, 0), "no Insert/Start/Stop is emitted");
        // The flash counts it toward `removed`, singular noun spelled — never "no changes".
        let flash = model
            .flash_message(Instant::now())
            .expect("a dropping reload flashes");
        assert_eq!(flash, "Config reloaded: 1 service removed", "got {flash:?}");
        assert_ne!(flash, "Config reloaded: no changes");
        // The drop was synchronous, not routed through the deferred stop-edge path.
        assert!(
            !rs.pending_drop.contains("b"),
            "a dropped service is never queued for a stop-edge drop"
        );
    }

    #[test]
    fn reload_multi_category_folds_dropped_into_removed() {
        // A multi-category reload: `c` added, `b` dropped (removed + stopped), `a` edited
        // while running (drift → changed). The dropped `b` sources the `removed` count in
        // the comma-joined summary, proving it folds into `removed` alongside a real join.
        let (path, mut model, cor, groups) = reload_setup(
            "reload-multi-dropped",
            r#"
            service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "x" } }
            service b { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "y" } }
            "#,
        );
        mark_running(&mut model, &["a"]);
        model.apply(
            ServiceEvent::Paused {
                service: "b".into(),
                paused: true,
            },
            Instant::now(),
        );
        let make_sink = test_sink;
        let mut rs = ReloadState {
            config_path: path.as_path(),
            process_groups: groups,
            sink_for: &make_sink,
            reporter: Arc::new(afkd_engine::report::NoopReporter),
            cor,
            pending_restart: HashSet::new(),
            pending_drop: HashSet::new(),
        };
        // Drop `b`, edit `a`'s body (running → stale/changed), add `c`.
        std::fs::write(
            &path,
            r#"
            service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "EDITED" } }
            service c { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "z" } }
            "#,
        )
        .unwrap();
        let (sender, _rx) = control_channel();
        reload_now(&mut rs, &mut model, Some(&sender));
        let flash = model
            .flash_message(Instant::now())
            .expect("a multi-category reload flashes");
        assert_eq!(
            flash, "Config reloaded: 1 added, 1 removed, 1 changed",
            "got {flash:?}"
        );
        assert!(
            !model.cards.iter().any(|c| c.name == "b"),
            "the dropped card is gone"
        );
        assert!(
            model.cards.iter().any(|c| c.name == "c"),
            "the added card is present"
        );
        let a = model.cards.iter().find(|c| c.name == "a").expect("a stays");
        assert!(a.stale, "the edited running service is marked stale");
    }

    #[test]
    fn a_returning_id_adopts_the_orphan_no_duplicate() {
        // The cor lacks `b`, but a running orphan `b` card exists; re-adding `b` adopts
        // it (orphan cleared) with no duplicate card and no Insert.
        let (path, mut model, cor, groups) = reload_setup(
            "reload-adopt",
            r#"service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "x" } }"#,
        );
        mark_running(&mut model, &["a"]);
        // Inject a running orphan `b` card (a prior reload orphaned it): add it, drive a
        // fire so its badge is a running state (Idle), then orphan it.
        model.apply(
            ServiceEvent::Added {
                service: "b".into(),
                trigger_label: "interval 1s".into(),
                trigger_detail: "interval · every 1s".into(),
                confined: false,
            },
            Instant::now(),
        );
        model.apply(
            ServiceEvent::FireStarted {
                service: "b".into(),
            },
            Instant::now(),
        );
        model.apply(
            ServiceEvent::FireOk {
                service: "b".into(),
                elapsed: Duration::ZERO,
            },
            Instant::now(),
        );
        model.apply(
            ServiceEvent::Orphaned {
                service: "b".into(),
            },
            Instant::now(),
        );
        let make_sink = test_sink;
        let mut rs = ReloadState {
            config_path: path.as_path(),
            process_groups: groups,
            sink_for: &make_sink,
            reporter: Arc::new(afkd_engine::report::NoopReporter),
            cor,
            pending_restart: HashSet::new(),
            pending_drop: HashSet::new(),
        };
        std::fs::write(
            &path,
            r#"
            service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "x" } }
            service b { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "y" } }
            "#,
        )
        .unwrap();
        let (sender, rx) = control_channel();
        reload_now(&mut rs, &mut model, Some(&sender));
        let bs: Vec<_> = model.cards.iter().filter(|c| c.name == "b").collect();
        assert_eq!(bs.len(), 1, "no duplicate card for the adopted id");
        assert!(
            !bs[0].orphan,
            "the returning id is adopted → orphan cleared"
        );
        assert_eq!(
            classify(&rx),
            (0, 0, 0),
            "an adopted id sends no Insert/Start"
        );
    }

    #[test]
    fn adopted_service_is_reported_adopted_not_changed_and_has_no_sigil() {
        // C3: an adopted-and-drifted service is reported as *adopted* only — it carries no
        // `*` — so the summary's `changed` count equals the number of `*` sigils shown.
        // Drive a reload that drifts a running `a` AND re-adopts a running orphan `b`:
        // reconcile yields stale=[a,b], adopted=[b], so changed = 1.
        let (path, mut model, cor, groups) = reload_setup(
            "reload-adopt-drift",
            r#"service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "x" } }"#,
        );
        mark_running(&mut model, &["a"]);
        // Inject a running orphan `b` (a prior reload orphaned it).
        model.apply(
            ServiceEvent::Added {
                service: "b".into(),
                trigger_label: "interval 1s".into(),
                trigger_detail: "interval · every 1s".into(),
                confined: false,
            },
            Instant::now(),
        );
        model.apply(
            ServiceEvent::FireStarted {
                service: "b".into(),
            },
            Instant::now(),
        );
        model.apply(
            ServiceEvent::FireOk {
                service: "b".into(),
                elapsed: Duration::ZERO,
            },
            Instant::now(),
        );
        model.apply(
            ServiceEvent::Orphaned {
                service: "b".into(),
            },
            Instant::now(),
        );
        let make_sink = test_sink;
        let mut rs = ReloadState {
            config_path: path.as_path(),
            process_groups: groups,
            sink_for: &make_sink,
            reporter: Arc::new(afkd_engine::report::NoopReporter),
            cor,
            pending_restart: HashSet::new(),
            pending_drop: HashSet::new(),
        };
        // Edit `a` (drift) and re-add `b` (adopt the running orphan).
        std::fs::write(
            &path,
            r#"
            service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "EDITED" } }
            service b { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "y" } }
            "#,
        )
        .unwrap();
        let (sender, _rx) = control_channel();
        reload_now(&mut rs, &mut model, Some(&sender));
        // The drifted `a` shows the sigil; the adopted `b` does not (no `*`).
        assert!(
            model.cards.iter().find(|c| c.name == "a").unwrap().stale,
            "the drifted service shows the sigil"
        );
        assert!(
            !model.cards.iter().find(|c| c.name == "b").unwrap().stale,
            "an adopted service carries no sigil"
        );
        // The summary reports `1 changed` (and the adopt), matching the lone `*`.
        let flash = model
            .flash_message(Instant::now())
            .expect("a successful reload flashes");
        assert_eq!(
            flash, "Config reloaded: 1 changed, 1 adopted",
            "got {flash:?}"
        );
        // changed count (1) == number of `*` sigils shown (1).
        let sigils = model.cards.iter().filter(|c| c.stale).count();
        assert_eq!(sigils, 1, "exactly one `*` is shown");
    }

    /// The two configs the orphan-then-re-add wiring tests reload between: `b` leaves, then
    /// returns byte-for-byte (`A_AND_B` again) or with an edited body (`A_AND_EDITED_B`).
    const WIRING_A_AND_B: &str = r#"
            service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "x" } }
            service b { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "y" } }
            "#;
    const WIRING_ONLY_A: &str = r#"
            service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "x" } }
            "#;
    const WIRING_A_AND_EDITED_B: &str = r#"
            service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "x" } }
            service b { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "EDITED" } }
            "#;

    /// Reload `WIRING_A_AND_B` → `WIRING_ONLY_A` with both services running: `b` becomes a
    /// real orphan and the cor stashes its effective def. The starting point of every
    /// re-adopt test below — the orphan card is produced by the wiring, not injected.
    fn orphaned_b(tag: &str, path: &Path, model: &mut DashboardModel, rs: &mut ReloadState<'_>) {
        mark_running(model, &["a", "b"]);
        std::fs::write(path, WIRING_ONLY_A).unwrap();
        let (sender, _rx) = control_channel();
        reload_now(rs, model, Some(&sender));
        assert!(
            model.cards.iter().find(|c| c.name == "b").unwrap().orphan,
            "{tag}: the removed running service is orphaned"
        );
        assert_eq!(
            rs.cor.orphan_defs.keys().collect::<Vec<_>>(),
            vec!["b"],
            "{tag}: the orphan's def is stashed on the cor"
        );
    }

    /// `reload_setup` plus the `ReloadState` every reload test wraps it in.
    fn reload_state<'p>(
        path: &'p Path,
        cor: ConfigOfRecord,
        groups: Arc<ChildProcessGroups>,
        sink_for: SinkFor<'p>,
    ) -> ReloadState<'p> {
        ReloadState {
            config_path: path,
            process_groups: groups,
            sink_for,
            reporter: Arc::new(afkd_engine::report::NoopReporter),
            cor,
            pending_restart: HashSet::new(),
            pending_drop: HashSet::new(),
        }
    }

    #[test]
    fn an_orphan_re_added_verbatim_is_adopted_and_drops_the_stash() {
        // The whole stash lifecycle, end to end through the reload wiring: the reload that
        // orphans `b` stashes its def (`orphaned_b`), and the reload that pastes the block
        // back verbatim adopts `b`, finds no drift, and consumes the entry.
        //
        // This is also the reload that would **panic** on a `changed.len() - adopted.len()`
        // summary: with `b` adopted and nothing changed, the subtraction underflows.
        let (path, mut model, cor, groups) = reload_setup("reload-readd-verbatim", WIRING_A_AND_B);
        let make_sink = test_sink;
        let mut rs = reload_state(&path, cor, groups, &make_sink);
        orphaned_b("verbatim", &path, &mut model, &mut rs);

        std::fs::write(&path, WIRING_A_AND_B).unwrap();
        let (sender, rx) = control_channel();
        reload_now(&mut rs, &mut model, Some(&sender));

        let b = model.cards.iter().find(|c| c.name == "b").expect("b stays");
        assert!(!b.orphan, "the returning id is adopted → orphan cleared");
        assert!(!b.stale, "a verbatim re-add drifted nothing");
        assert_eq!(
            classify(&rx),
            (0, 0, 0),
            "an adopted id sends no Insert/Start"
        );
        let flash = model
            .flash_message(Instant::now())
            .expect("a successful reload flashes");
        assert_eq!(flash, "Config reloaded: 1 service adopted", "got {flash:?}");
        assert!(
            rs.cor.orphan_defs.is_empty(),
            "the stashed def is dropped once it has been adopted"
        );
    }

    #[test]
    fn an_orphan_re_added_with_an_edit_is_reported_exactly_as_a_verbatim_one() {
        // C3, restated now that the two cases are distinguishable *inside* reconcile: an
        // adopted id is reported as adopted and nothing else. Making the sigil meaningful
        // here is a semantics change.
        let (path, mut model, cor, groups) = reload_setup("reload-readd-edited", WIRING_A_AND_B);
        let make_sink = test_sink;
        let mut rs = reload_state(&path, cor, groups, &make_sink);
        orphaned_b("edited", &path, &mut model, &mut rs);

        std::fs::write(&path, WIRING_A_AND_EDITED_B).unwrap();
        let (sender, _rx) = control_channel();
        reload_now(&mut rs, &mut model, Some(&sender));

        let b = model.cards.iter().find(|c| c.name == "b").expect("b stays");
        assert!(!b.orphan, "the returning id is adopted");
        assert!(!b.stale, "an adopted service carries no sigil (C3)");
        let flash = model
            .flash_message(Instant::now())
            .expect("a successful reload flashes");
        assert_eq!(flash, "Config reloaded: 1 service adopted", "got {flash:?}");
        assert!(rs.cor.orphan_defs.is_empty(), "adopting drops the stash");
    }

    #[test]
    fn a_stop_edge_forgets_the_dead_instances_stashed_def() {
        // The eager half of the prune: the orphan's instance drains and dies, so nothing is
        // left to adopt and the stashed baseline goes with it. A stop edge for any *other*
        // service leaves the stash alone — only orphaned ids are ever stashed.
        let (path, mut model, cor, groups) = reload_setup("reload-stash-stop-edge", WIRING_A_AND_B);
        let make_sink = test_sink;
        let mut rs = reload_state(&path, cor, groups, &make_sink);
        orphaned_b("stop-edge", &path, &mut model, &mut rs);

        let action = on_stop_edge(
            "a",
            &mut rs.cor,
            &mut rs.pending_restart,
            &mut rs.pending_drop,
        );
        assert!(matches!(action, EdgeAction::None), "no deferral for `a`");
        assert_eq!(
            rs.cor.orphan_defs.keys().collect::<Vec<_>>(),
            vec!["b"],
            "a non-orphan's stop edge forgets nothing"
        );

        let action = on_stop_edge(
            "b",
            &mut rs.cor,
            &mut rs.pending_restart,
            &mut rs.pending_drop,
        );
        assert!(matches!(action, EdgeAction::None), "no deferral for `b`");
        assert!(
            rs.cor.orphan_defs.is_empty(),
            "the dead orphan's stashed def is forgotten at the stop edge"
        );
    }

    #[test]
    fn reload_marks_stale_via_a_shared_agent_edit() {
        let (path, mut model, cor, groups) = reload_setup(
            "reload-stale",
            r#"
            agent shared { worker claude { model opus } }
            service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_agent shared } }
            service b { root "/repo"; trigger interval { every "1s" } on_trigger { run_agent shared } }
            "#,
        );
        mark_running(&mut model, &["a", "b"]);
        let make_sink = test_sink;
        let mut rs = ReloadState {
            config_path: path.as_path(),
            process_groups: groups,
            sink_for: &make_sink,
            reporter: Arc::new(afkd_engine::report::NoopReporter),
            cor,
            pending_restart: HashSet::new(),
            pending_drop: HashSet::new(),
        };
        std::fs::write(
            &path,
            r#"
            agent shared { worker claude { model sonnet } }
            service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_agent shared } }
            service b { root "/repo"; trigger interval { every "1s" } on_trigger { run_agent shared } }
            "#,
        )
        .unwrap();
        let (sender, _rx) = control_channel();
        reload_now(&mut rs, &mut model, Some(&sender));
        assert!(model.cards.iter().find(|c| c.name == "a").unwrap().stale);
        assert!(model.cards.iter().find(|c| c.name == "b").unwrap().stale);
    }

    #[test]
    fn reload_outcomes_are_distinguishable() {
        // Drive a success, a no-op, and a parse error against the same fixture; the three
        // flash strings are pairwise distinct and each names its outcome family.
        let original = r#"service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "x" } }"#;
        let make_sink = test_sink;

        let flash_for = |tag: &str, edit: &str| -> String {
            let (path, mut model, cor, groups) = reload_setup(tag, original);
            mark_running(&mut model, &["a"]);
            let mut rs = ReloadState {
                config_path: path.as_path(),
                process_groups: groups,
                sink_for: &make_sink,
                reporter: Arc::new(afkd_engine::report::NoopReporter),
                cor,
                pending_restart: HashSet::new(),
                pending_drop: HashSet::new(),
            };
            std::fs::write(&path, edit).unwrap();
            let (sender, _rx) = control_channel();
            reload_now(&mut rs, &mut model, Some(&sender));
            model
                .flash_message(Instant::now())
                .expect("every outcome flashes")
                .to_string()
        };

        let success = flash_for(
            "distinct-ok",
            r#"service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "EDITED" } }"#,
        );
        let noop = flash_for("distinct-noop", original);
        let error = flash_for("distinct-bad", r#"service a { trigger bogus { } }"#);

        assert!(success.starts_with("Config reloaded"), "got {success:?}");
        assert_eq!(noop, "Config unchanged");
        assert!(error.contains("reload failed"), "got {error:?}");
        assert_ne!(success, noop);
        assert_ne!(success, error);
        assert_ne!(noop, error);
    }

    #[test]
    fn restart_a_running_service_stops_then_starts_from_current_cor_at_the_edge() {
        let (path, mut model, cor, groups) = reload_setup(
            "restart-run",
            r#"service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "x" } }"#,
        );
        mark_running(&mut model, &["a"]); // selection defaults to row 0 = a
        let make_sink = test_sink;
        let mut rs = ReloadState {
            config_path: path.as_path(),
            process_groups: groups,
            sink_for: &make_sink,
            reporter: Arc::new(afkd_engine::report::NoopReporter),
            cor,
            pending_restart: HashSet::new(),
            pending_drop: HashSet::new(),
        };
        let (sender, rx) = control_channel();
        // `r` on the running selected service → Stop + a pending restart.
        restart_selected(&mut rs, &mut model, Some(&sender));
        assert_eq!(
            classify(&rx),
            (0, 0, 1),
            "a running restart sends exactly one Stop"
        );
        assert!(rs.pending_restart.contains("a"));

        // A `Ctrl-R` lands mid-drain, swapping the cor recipe; the edge then binds the NEWEST
        // recipe (read from the current cor, not a snapshot).
        std::fs::write(
            &path,
            r#"service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "EDITED" } }"#,
        )
        .unwrap();
        let (reload_sender, _reload_rx) = control_channel();
        reload_now(&mut rs, &mut model, Some(&reload_sender));

        // Now the stop edge fires: it re-arms from the current cor recipe.
        let action = on_stop_edge(
            "a",
            &mut rs.cor,
            &mut rs.pending_restart,
            &mut rs.pending_drop,
        );
        match action {
            EdgeAction::StartFrom(recipe) => assert_eq!(recipe.name, "a"),
            _ => panic!("a pending restart must yield StartFrom at the edge"),
        }
        assert!(!rs.pending_restart.contains("a"), "the deferral fires once");
    }

    #[test]
    fn restart_an_orphan_is_stop_and_drop() {
        let (path, mut model, cor, groups) = reload_setup(
            "restart-orphan",
            r#"service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "x" } }"#,
        );
        mark_running(&mut model, &["a"]);
        model.apply(
            ServiceEvent::Orphaned {
                service: "a".into(),
            },
            Instant::now(),
        );
        let make_sink = test_sink;
        let mut rs = ReloadState {
            config_path: path.as_path(),
            process_groups: groups,
            sink_for: &make_sink,
            reporter: Arc::new(afkd_engine::report::NoopReporter),
            cor,
            pending_restart: HashSet::new(),
            pending_drop: HashSet::new(),
        };
        let (sender, rx) = control_channel();
        restart_selected(&mut rs, &mut model, Some(&sender));
        assert_eq!(classify(&rx), (0, 0, 1), "an orphan restart sends one Stop");
        assert!(rs.pending_drop.contains("a"));
        // At the edge the card is dropped and NO Start is sent.
        let action = on_stop_edge(
            "a",
            &mut rs.cor,
            &mut rs.pending_restart,
            &mut rs.pending_drop,
        );
        assert!(matches!(action, EdgeAction::DropCard));
        apply_edge_action("a".into(), action, &mut model, Some(&sender));
        assert!(
            model.cards.iter().all(|c| c.name != "a"),
            "the orphan card is dropped"
        );
        assert_eq!(
            classify(&rx),
            (0, 0, 0),
            "no Start is sent for a dropped orphan"
        );
    }

    #[test]
    fn a_second_restart_on_a_stopping_service_is_a_gated_no_op() {
        let (path, mut model, cor, groups) = reload_setup(
            "restart-double",
            r#"service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "x" } }"#,
        );
        mark_running(&mut model, &["a"]);
        let make_sink = test_sink;
        let mut rs = ReloadState {
            config_path: path.as_path(),
            process_groups: groups,
            sink_for: &make_sink,
            reporter: Arc::new(afkd_engine::report::NoopReporter),
            cor,
            pending_restart: HashSet::new(),
            pending_drop: HashSet::new(),
        };
        let (sender, _rx) = control_channel();
        // The first `r` (Idle) enqueues once and paints the optimistic `Stopping` badge.
        restart_selected(&mut rs, &mut model, Some(&sender));
        restart_selected(&mut rs, &mut model, Some(&sender));
        assert_eq!(
            rs.pending_restart.len(),
            1,
            "the second press on a Stopping card adds nothing"
        );
    }

    #[test]
    fn restart_spam_converges_to_a_single_stop_then_start() {
        // The app-side concurrency-audit lock (docs/concurrency-audit-service-lifecycle.md
        // sec. g): a `r` on a running service, then a burst of `r`/`s`/`x` spam while it is
        // `Stopping`, converges to exactly one Stop then one Start. No key issues a control
        // the engine would drop (still Stopping), and the pending set is consumed exactly
        // once at the stop edge — so the app never re-arms before the engine's `Stopped`.
        let (path, mut model, cor, groups) = reload_setup(
            "restart-converge",
            r#"service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "x" } }"#,
        );
        mark_running(&mut model, &["a"]); // Idle, selected (row 0)
        let make_sink = test_sink;
        let mut rs = ReloadState {
            config_path: path.as_path(),
            process_groups: groups,
            sink_for: &make_sink,
            reporter: Arc::new(afkd_engine::report::NoopReporter),
            cor,
            pending_restart: HashSet::new(),
            pending_drop: HashSet::new(),
        };
        let (sender, rx) = control_channel();

        // The first `r` on the Idle service: one Stop, a pending restart, the optimistic
        // `Stopping` badge (which every subsequent key now gates against).
        restart_selected(&mut rs, &mut model, Some(&sender));
        assert_eq!(
            classify(&rx),
            (0, 0, 1),
            "the running restart sends one Stop"
        );
        assert_eq!(
            rs.pending_restart.len(),
            1,
            "one pending restart is recorded"
        );
        assert!(rs.pending_restart.contains("a"));
        assert_eq!(
            model.selected_card().map(|c| c.badge),
            Some(Badge::Stopping),
            "the optimistic Stopping badge is painted",
        );

        // Spam `r`/`s`/`x` while the card is `Stopping`: every one is a gated no-op — no
        // second Stop, no premature Start, and `pending_restart` does not grow.
        for _ in 0..5 {
            restart_selected(&mut rs, &mut model, Some(&sender));
            send_control(Some(&sender), &mut model, true, None); // `s`: can't start while Stopping
            send_control(Some(&sender), &mut model, false, None); // `x`: can't stop while Stopping
        }
        assert_eq!(
            classify(&rx),
            (0, 0, 0),
            "no control is issued while the service is Stopping",
        );
        assert_eq!(
            rs.pending_restart.len(),
            1,
            "the spam adds nothing to the pending set",
        );
        assert_eq!(
            model.selected_card().map(|c| c.badge),
            Some(Badge::Stopping),
            "the badge stays Stopping through the spam",
        );

        // The engine's `Stopped` finally lands: the stop edge consumes the pending restart
        // exactly once and re-arms onto the current cor recipe.
        let action = on_stop_edge(
            "a",
            &mut rs.cor,
            &mut rs.pending_restart,
            &mut rs.pending_drop,
        );
        assert!(
            matches!(action, EdgeAction::StartFrom(_)),
            "a pending restart yields StartFrom at the edge",
        );
        apply_edge_action("a".into(), action, &mut model, Some(&sender));
        assert_eq!(
            classify(&rx),
            (0, 1, 0),
            "the deferred re-arm sends exactly one Start",
        );
        assert!(
            rs.pending_restart.is_empty(),
            "the pending restart is consumed once at the edge",
        );
        assert_eq!(
            model.selected_card().map(|c| c.badge),
            Some(Badge::Starting),
            "the optimistic Starting badge is painted at the edge",
        );

        // The engine's `Armed` settles the terminal Idle; both pending sets are empty, and
        // the channel carried exactly one Stop then one Start over the whole burst.
        model.apply(
            ServiceEvent::Armed {
                service: "a".into(),
            },
            Instant::now(),
        );
        assert_eq!(
            model.selected_card().map(|c| c.badge),
            Some(Badge::Idle),
            "Armed settles the card back to Idle",
        );
        assert!(rs.pending_restart.is_empty() && rs.pending_drop.is_empty());
    }

    #[test]
    fn restart_on_a_stopping_service_is_a_no_op() {
        let (path, mut model, cor, groups) = reload_setup(
            "restart-stopping-noop",
            r#"service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "x" } }"#,
        );
        mark_running(&mut model, &["a"]); // Idle, selected (row 0)
        model.apply(
            ServiceEvent::Stopping {
                service: "a".into(),
            },
            Instant::now(),
        );
        let make_sink = test_sink;
        let mut rs = ReloadState {
            config_path: path.as_path(),
            process_groups: groups,
            sink_for: &make_sink,
            reporter: Arc::new(afkd_engine::report::NoopReporter),
            cor,
            pending_restart: HashSet::new(),
            pending_drop: HashSet::new(),
        };
        let (sender, rx) = control_channel();
        restart_selected(&mut rs, &mut model, Some(&sender));
        assert_eq!(
            classify(&rx),
            (0, 0, 0),
            "`r` on a Stopping service sends nothing (no second Stop)"
        );
        assert!(rs.pending_restart.is_empty() && rs.pending_drop.is_empty());
    }

    #[test]
    fn restart_on_a_starting_service_is_a_no_op() {
        let (path, mut model, cor, groups) = reload_setup(
            "restart-starting-noop",
            r#"service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "x" } }"#,
        );
        model.apply(
            ServiceEvent::Starting {
                service: "a".into(),
            },
            Instant::now(),
        );
        let make_sink = test_sink;
        let mut rs = ReloadState {
            config_path: path.as_path(),
            process_groups: groups,
            sink_for: &make_sink,
            reporter: Arc::new(afkd_engine::report::NoopReporter),
            cor,
            pending_restart: HashSet::new(),
            pending_drop: HashSet::new(),
        };
        let (sender, rx) = control_channel();
        restart_selected(&mut rs, &mut model, Some(&sender));
        assert_eq!(
            classify(&rx),
            (0, 0, 0),
            "`r` on a Starting service sends nothing"
        );
        assert!(rs.pending_restart.is_empty() && rs.pending_drop.is_empty());
    }

    #[test]
    fn restart_on_a_transitional_orphan_is_a_no_op() {
        let (path, mut model, cor, groups) = reload_setup(
            "restart-transitional-orphan",
            r#"service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "x" } }"#,
        );
        mark_running(&mut model, &["a"]);
        model.apply(
            ServiceEvent::Orphaned {
                service: "a".into(),
            },
            Instant::now(),
        );
        model.apply(
            ServiceEvent::Stopping {
                service: "a".into(),
            },
            Instant::now(),
        );
        let make_sink = test_sink;
        let mut rs = ReloadState {
            config_path: path.as_path(),
            process_groups: groups,
            sink_for: &make_sink,
            reporter: Arc::new(afkd_engine::report::NoopReporter),
            cor,
            pending_restart: HashSet::new(),
            pending_drop: HashSet::new(),
        };
        let (sender, rx) = control_channel();
        // Transitional wins over the orphan stop-and-drop: no Stop, no pending_drop.
        restart_selected(&mut rs, &mut model, Some(&sender));
        assert_eq!(
            classify(&rx),
            (0, 0, 0),
            "a transitional orphan sends nothing"
        );
        assert!(rs.pending_drop.is_empty());
    }

    #[test]
    fn restart_on_a_stopped_service_starts_from_current_recipe() {
        let (path, mut model, cor, groups) = reload_setup(
            "restart-stopped-start",
            r#"service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "x" } }"#,
        );
        mark_running(&mut model, &["a"]);
        model.apply(
            ServiceEvent::Paused {
                service: "a".into(),
                paused: true,
            },
            Instant::now(),
        );
        let make_sink = test_sink;
        let mut rs = ReloadState {
            config_path: path.as_path(),
            process_groups: groups,
            sink_for: &make_sink,
            reporter: Arc::new(afkd_engine::report::NoopReporter),
            cor,
            pending_restart: HashSet::new(),
            pending_drop: HashSet::new(),
        };
        let (sender, rx) = control_channel();
        restart_selected(&mut rs, &mut model, Some(&sender));
        assert_eq!(
            classify(&rx),
            (0, 1, 0),
            "`r` on a Stopped service sends exactly one Start"
        );
        assert_eq!(
            model.selected_card().map(|c| c.badge),
            Some(Badge::Starting),
            "the optimistic Starting badge is painted"
        );
    }

    #[test]
    fn reload_and_restart_are_inert_while_quitting() {
        let (path, mut model, cor, groups) = reload_setup(
            "quitting-inert",
            r#"service a { root "/repo"; trigger interval { every "1s" } on_trigger { run_cmd "x" } }"#,
        );
        mark_running(&mut model, &["a"]);
        let make_sink = test_sink;
        let mut rs = ReloadState {
            config_path: path.as_path(),
            process_groups: groups,
            sink_for: &make_sink,
            reporter: Arc::new(afkd_engine::report::NoopReporter),
            cor,
            pending_restart: HashSet::new(),
            pending_drop: HashSet::new(),
        };
        let inbox = Arc::new(InterruptInbox::new());
        let (sender, rx) = control_channel();
        begin_quit(&mut model, &inbox);
        dispatch_control(
            Ok(Control::Reload),
            &mut model,
            Some(&sender),
            &inbox,
            Some(&mut rs),
        );
        dispatch_control(
            Ok(Control::RestartSelected),
            &mut model,
            Some(&sender),
            &inbox,
            Some(&mut rs),
        );
        assert_eq!(
            classify(&rx),
            (0, 0, 0),
            "reload/restart are inert while quitting"
        );
        assert!(rs.pending_restart.is_empty() && rs.pending_drop.is_empty());
    }
}
