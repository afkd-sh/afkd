//! End-to-end **one-shot control verb** tests (ADR-0079 §2a): `afkd start|stop|restart|run
//! <service>` and `afkd stop --abandon <service>` driven as a real process against a real
//! daemon over a real socket.
//!
//! The sibling of `e2e_top.rs`, minus the PTY: these verbs have no terminal, so the
//! observables are the process's own stdout/stderr, its exit code, and the daemon's own
//! transcript (`<state dir>/daemon.log`, ADR-0065) — which records every control it is
//! handed **before** it acts, so the log is also how "no command was sent at all" is proved.
//!
//! ## The two waits, and why the suite overrides them
//!
//! A control verb holds the daemon to two deadlines: **accept** (5s — something about this
//! service must arrive) and **settle** (30s — the terminal edge, matching the daemon's own
//! `CONTROL_ACK_WAIT`). Three cases below deliberately outrun the settle one — a `start`
//! whose `init` is a long `sleep`, a `stop` onto a drain that cannot finish, and a `restart`
//! of a wedged-busy service — so they shorten it with `AFKD_CONTROL_SETTLE_MS` on the child
//! rather than each paying 30 seconds of wall clock. The restart case shortens
//! `AFKD_CONTROL_ACCEPT_MS` alongside it, because the frame it is really about is the
//! *accept* one. That is the `AFKD_FAKE_NOW` idiom: a test-only knob, set on the child only,
//! so a parallel test cannot race the axis.

mod common;

use std::time::Duration;

use common::*;

/// A generous bounded budget for every on-disk / process wait, matching `e2e_top.rs`: a
/// never-satisfied predicate fails loudly well before the test binary's own timeout.
const BUDGET: Duration = Duration::from_secs(10);

/// The service every fixture names — **qualified**, as the daemon really knows one, so the
/// name survives the argv, the wire and the daemon log in one piece.
const SVC: &str = "lunchbox::develop";

/// The five service verbs as the operator types them, swept by the cases that must hold for
/// every one: four are a single word, and `abandon` is `stop` with its flag (ADR-0083 §1.4).
const CONTROL_VERBS: [&[&str]; 5] = [
    &["start"],
    &["stop"],
    &["restart"],
    &["run"],
    &["stop", "--abandon"],
];

/// Start a daemon on a fresh home holding `config`, and wait for its control socket. The
/// prologue of every case below.
fn daemon_with(config: &str) -> (tempfile::TempDir, Daemon) {
    let dir = v1::dir_with_config(config);
    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );
    (dir, daemon)
}

/// Run one control verb against the daemon in `dir` and return `(exit code, stdout,
/// stderr)`. Each invocation is its own process — that *is* the surface under test.
fn control(dir: &std::path::Path, args: &[&str]) -> (Option<i32>, String, String) {
    control_with_env(dir, args, &[])
}

/// [`control`], with extra environment on the child — the two wait overrides, and a
/// `HOME` the caller has already seeded (the TCP cases run the client from a *second*
/// home, so its config carries only `top { }`).
fn control_with_env(
    dir: &std::path::Path,
    args: &[&str],
    env: &[(&str, &str)],
) -> (Option<i32>, String, String) {
    let out = run_subcommand_args_with_env(dir, args, env);
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).trim_end().to_string(),
        String::from_utf8_lossy(&out.stderr).trim_end().to_string(),
    )
}

/// The daemon's transcript so far.
fn log(dir: &std::path::Path) -> String {
    std::fs::read_to_string(daemon_log(dir)).unwrap_or_default()
}

/// Poll the daemon's transcript until `needle` appears, up to [`BUDGET`] — the daemon-side
/// barrier `e2e_top.rs` uses, so a case never races the daemon's own progress.
fn wait_for_log(dir: &std::path::Path, needle: &str) -> bool {
    let deadline = std::time::Instant::now() + BUDGET;
    loop {
        if log(dir).contains(needle) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// `afkd status`'s whole report, for a failure message.
fn status_text(dir: &std::path::Path) -> String {
    String::from_utf8_lossy(&run_subcommand(dir, "status").stdout).to_string()
}

/// Poll `afkd status` until [`SVC`]'s line carries `state`, up to [`BUDGET`] — the
/// coarse-state barrier, and the one surface that reads the same fold a reconnecting `afkd
/// top` client seeds its board from. Polled rather than read once because the status file is
/// written by the daemon's own reporter, which runs *after* the control frame the transcript
/// records.
fn wait_for_status(dir: &std::path::Path, state: &str) -> bool {
    let deadline = std::time::Instant::now() + BUDGET;
    loop {
        if status_text(dir)
            .lines()
            .any(|l| l.contains(SVC) && l.contains(state))
        {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A daemon whose stderr is **streamed**, for the two cases whose fixture is wedged by
/// construction (a `sleep` in `init` or in a run): their teardown has to force the quit,
/// and the second interrupt is gated on the daemon's own drain notice so the two arrive as
/// distinct events rather than coalescing.
fn wedged_daemon_with(config: &str) -> (tempfile::TempDir, StreamingDaemon) {
    let dir = v1::dir_with_config(config);
    let daemon = spawn_headless_streaming(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );
    (dir, daemon)
}

/// Force-quit a wedged daemon and assert the escalation landed: a first interrupt begins
/// the drain it cannot finish, a second forces it, exit 130.
fn force_quit(daemon: StreamingDaemon) {
    daemon.signal(libc::SIGINT);
    assert!(
        daemon.wait_for_stderr_line(DRAIN_NOTICE, BUDGET),
        "the first interrupt never began the drain"
    );
    daemon.signal(libc::SIGINT);
    assert_eq!(
        daemon.reap(BUDGET).status.code(),
        Some(130),
        "the forced quit exits 130"
    );
}

/// Drain the daemon and assert it exited cleanly — the teardown every case ends with, so a
/// verb that wedged the daemon is caught here rather than leaking into the next test.
fn drain(daemon: Daemon) {
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly after the control verbs; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

// --- Against a live local daemon ------------------------------------------------

/// The round trip an operator actually types: stop a running service, stop it again, start
/// it back. Three properties in one, because they only mean anything together:
///
/// 1. the stop **worked** — the line says so, the exit is 0, and the daemon recorded the
///    control it was handed (`control from client #N: stop <svc>`, ADR-0065);
/// 2. the second stop is **idempotent** — `already stopped`, exit 0, as in any service
///    manager, and *not* a failure just because the daemon did nothing;
/// 3. the start brings it back, so the stop was a park and not a wedge.
#[test]
fn control_stop_start_round_trips_against_a_live_daemon() {
    let (dir, daemon) = daemon_with(
        r#"
        service lunchbox::develop {
          trigger interval { every 1h }
          run { run_cmd "true" }
        }
        "#,
    );
    assert!(
        wait_for_log(dir.path(), "service lunchbox::develop: armed"),
        "the service never armed; log=\n{}",
        log(dir.path())
    );

    let (code, out, err) = control(dir.path(), &["stop", SVC]);
    assert_eq!(
        code,
        Some(0),
        "a stop of a running service exits 0; stderr=\n{err}"
    );
    assert_eq!(out, format!("{SVC}: stopped"));
    assert!(
        log(dir.path()).contains(&format!("control from client #0: stop {SVC}")),
        "the daemon did not record the control it was handed; log=\n{}",
        log(dir.path())
    );

    let (code, out, err) = control(dir.path(), &["stop", SVC]);
    assert_eq!(
        code,
        Some(0),
        "a repeated stop is idempotent; stderr=\n{err}"
    );
    assert_eq!(out, format!("{SVC}: already stopped"));

    let (code, out, err) = control(dir.path(), &["start", SVC]);
    assert_eq!(code, Some(0), "the start re-arms it; stderr=\n{err}");
    assert_eq!(out, format!("{SVC}: armed"));
    // …and the daemon agrees, on its own transcript — not only on the client's word.
    assert!(
        wait_for_log(dir.path(), "service lunchbox::develop: armed"),
        "log=\n{}",
        log(dir.path())
    );

    drain(daemon);
}

/// The honesty leg, and the reason `start` settles on `ServiceArmed` rather than on the
/// admission the daemon emits first: a service whose `init` faults **never** emits `armed`.
///
/// Both legs, so the failure is not a permanently-red artefact: the `init`'s precondition is
/// then created and the same command exits 0.
#[test]
fn control_start_of_a_faulting_init_exits_one_with_the_fault_text() {
    let (dir, daemon) = daemon_with(
        r#"
        service lunchbox::develop {
          autostart false
          trigger interval { every 1h }
          init { run_cmd "test -f ready" }
          run { run_cmd "true" }
        }
        "#,
    );
    assert!(
        wait_for_log(dir.path(), "loaded:"),
        "the daemon never finished loading; log=\n{}",
        log(dir.path())
    );

    let (code, out, err) = control(dir.path(), &["start", SVC]);
    assert_eq!(
        code,
        Some(1),
        "a start whose init faults must not report success; stdout=\n{out}\nstderr=\n{err}"
    );
    assert!(
        err.starts_with(&format!("{SVC}: init faulted - ")) && err.contains("test -f ready"),
        "the line must carry the fault's own text, naming what failed; stderr=\n{err}"
    );
    assert!(
        out.is_empty(),
        "a failure says nothing on stdout; stdout=\n{out}"
    );

    // The park has to have joined the crashed thread before a re-`start` is admissible —
    // the daemon announces the same crash a second time on that edge.
    assert!(
        wait_for_log(dir.path(), "service lunchbox::develop: crashed"),
        "log=\n{}",
        log(dir.path())
    );
    std::fs::write(dir.path().join("ready"), b"").expect("create the init's precondition");
    let deadline = std::time::Instant::now() + BUDGET;
    let armed = loop {
        let (code, out, _) = control(dir.path(), &["start", SVC]);
        if code == Some(0) {
            break out;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the fixed service never re-armed; log=\n{}",
            log(dir.path())
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(armed, format!("{SVC}: armed"));

    drain(daemon);
}

/// The leg that proves the daemon-side widening (`host::awaited_service` now covers
/// `run`/`abandon`): a run at a parked service is a supervisor no-op that emits **no event
/// at all**. Without an ack for those two verbs nothing would carry that decline to the
/// client, and a scripted `afkd run` would sit out its whole accept deadline and report a
/// daemon that never answered — for a command the daemon consciously refused.
///
/// So the assertion is as much about the **latency** as the text: the invocation must come
/// back well inside the 5s accept wait, which it can only do if a frame arrived.
#[test]
fn control_run_at_a_stopped_service_declines_promptly() {
    let (dir, daemon) = daemon_with(
        r#"
        service lunchbox::develop {
          autostart false
          trigger none {}
          run { run_cmd "true" }
        }
        "#,
    );
    assert!(
        wait_for_log(dir.path(), "loaded:"),
        "the daemon never finished loading; log=\n{}",
        log(dir.path())
    );

    let started = std::time::Instant::now();
    let (code, out, err) = control(dir.path(), &["run", SVC]);
    let elapsed = started.elapsed();
    assert_eq!(code, Some(1), "a declined run is a failure; stdout=\n{out}");
    assert_eq!(
        err,
        format!("{SVC}: the daemon did not run it (state: stopped)"),
        "the line names the verb and the state it was declined from"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "the decline took {elapsed:?} — that is the accept deadline expiring, not an answer"
    );
    // The daemon did receive and act on it: this is a decline, not a command that never
    // arrived (which is what the unknown-service case below asserts instead).
    assert!(
        log(dir.path()).contains(&format!("control from client #0: run {SVC}")),
        "log=\n{}",
        log(dir.path())
    );

    drain(daemon);
}

/// A `start` whose `init` outlives the settle wait. The daemon **admitted** the command —
/// `rearm` reported the un-pause and spawned the thread — so reporting a failure (or a
/// daemon that did not answer) would be a lie; the honest report is that it is starting and
/// `init` has not finished, exit 0.
///
/// Driven with a wait override rather than a 30s `init`, and the daemon's own transcript is
/// asserted to have the `start` on it, so the exit-0 is not passing through some path that
/// never reached the daemon at all.
#[test]
fn control_start_of_a_slow_init_reports_in_flight_and_exits_zero() {
    let (dir, daemon) = wedged_daemon_with(
        r#"
        service lunchbox::develop {
          autostart false
          trigger interval { every 1h }
          init { run_cmd "sleep 45" }
          run { run_cmd "true" }
        }
        "#,
    );
    assert!(
        wait_for_log(dir.path(), "loaded:"),
        "the daemon never finished loading; log=\n{}",
        log(dir.path())
    );

    let (code, out, err) = control_with_env(
        dir.path(),
        &["start", SVC],
        &[("AFKD_CONTROL_SETTLE_MS", "1500")],
    );
    assert_eq!(
        code,
        Some(0),
        "a daemon that admitted the arm has not failed; stderr=\n{err}"
    );
    assert_eq!(out, format!("{SVC}: starting - init has not finished"));
    assert!(
        log(dir.path()).contains(&format!("control from client #0: start {SVC}")),
        "the daemon really was handed the start; log=\n{}",
        log(dir.path())
    );

    // The arm is parked in its `sleep 45`, so the graceful drain cannot complete.
    force_quit(daemon);
}

/// A `restart` of a **live, busy** service — the composite this change's engine and client
/// halves only satisfy together. The drain arm now announces `ServiceStopping` at the token
/// flip, so a live restart is held to the **accept** deadline like a `stop` rather than
/// skipping it as `Drains`, and it is `classify_event`'s `Stop | Restart, ServiceStopping`
/// arm that admits it. With the run wedged on a sentinel the drain cannot finish, so that
/// announcement is the *only* frame inside the accept window — drop it and this verb reads
/// `the daemon did not answer` at exit 1 for a command the daemon plainly took.
///
/// A *second* restart onto that same drain is the other half of the same move: that arm is
/// still silent, so it keeps the `Drains` cell the live one gave up. Both are asserted here
/// because they are the two sides of one edit — take the drain cell away from both and the
/// joining restart is the one that starts lying.
///
/// Both waits are shortened, and the case then walks the whole restart on the daemon's own
/// coarse state — `stopping` for the drain, `starting` for the re-arm's `init`, `armed` once
/// it returns — read off `afkd status`, the surface a reconnecting client's snapshot seed
/// shares its fold's vocabulary with.
#[test]
fn control_restart_of_a_live_service_reports_in_flight_and_exits_zero() {
    let (dir, daemon) = daemon_with(
        r#"
        service lunchbox::develop {
          trigger interval { every 100ms }
          init { run_cmd "until [ -f GO_INIT ]; do sleep 0.05; done" }
          run {
            if run_cmd "test ! -f started.marker" {
              run_cmd "touch started.marker"
              run_cmd "until [ -f GO_RUN ]; do sleep 0.05; done"
            }
          }
        }
        "#,
    );
    // Present at boot, so the boot `init` passes at once and the service really arms; the
    // first run then wedges on the absent `GO_RUN`, which is what keeps the drain below
    // from finishing inside the accept window.
    std::fs::write(dir.path().join("GO_INIT"), b"").expect("create the GO_INIT sentinel");
    assert!(
        wait_for(&dir.path().join("started.marker"), BUDGET),
        "the wedging run never started; log=\n{}",
        log(dir.path())
    );
    // Removed now, so the **re-arm**'s `init` blocks once the drain does land.
    std::fs::remove_file(dir.path().join("GO_INIT")).expect("hold the re-arm's init");

    let (code, out, err) = control_with_env(
        dir.path(),
        &["restart", SVC],
        &[
            ("AFKD_CONTROL_ACCEPT_MS", "1500"),
            ("AFKD_CONTROL_SETTLE_MS", "1500"),
        ],
    );
    assert_eq!(
        code,
        Some(0),
        "a daemon that announced its drain has not failed; stderr=\n{err}"
    );
    assert_eq!(out, format!("{SVC}: restarting - not armed yet"));
    assert!(
        log(dir.path()).contains(&format!("control from client #0: restart {SVC}")),
        "the daemon really was handed the restart; log=\n{}",
        log(dir.path())
    );

    // The drain is still in flight — the run is parked on `GO_RUN` — and the coarse state
    // says so. Before this change it read `busy` for the whole window.
    assert!(
        wait_for_status(dir.path(), "stopping"),
        "the restart's drain never reached the coarse state; last status:\n{}",
        status_text(dir.path())
    );

    // A *second* restart, landing on that same in-flight drain: the supervisor's
    // `Restarting` arm only extends its waiters and announces nothing — the re-announce this
    // change removed — so this one has no prompt frame of its own and keeps the `Drains` cell,
    // exactly as the joining `stop` below does. Under an accept deadline it would read `the
    // daemon did not answer` at exit 1 for a command the daemon took, which is the trap the
    // *live* restart's move to `Prompt` opens.
    let (code, out, err) = control_with_env(
        dir.path(),
        &["restart", SVC],
        &[
            ("AFKD_CONTROL_ACCEPT_MS", "1500"),
            ("AFKD_CONTROL_SETTLE_MS", "1500"),
        ],
    );
    assert_eq!(
        code,
        Some(0),
        "joining an in-flight restart is not a failure; stderr=\n{err}"
    );
    assert_eq!(out, format!("{SVC}: restarting - not armed yet"));
    assert_eq!(
        log(dir.path())
            .matches(&format!("control from client #1: restart {SVC}"))
            .count(),
        1,
        "the second restart reached the daemon on its own connection; log=\n{}",
        log(dir.path())
    );

    // Release the run: the join lands, `finish_stop` re-arms, and the re-arm's `init`
    // blocks — so the same surface holds `starting` rather than dropping to `idle`.
    std::fs::write(dir.path().join("GO_RUN"), b"").expect("release the wedged run");
    assert!(
        wait_for_status(dir.path(), "starting"),
        "the re-arm's init never reached the coarse state; last status:\n{}",
        status_text(dir.path())
    );

    // …and `init` returning is what finally lands `idle`, on the engine's own `armed` edge.
    std::fs::write(dir.path().join("GO_INIT"), b"").expect("release the re-arm's init");
    assert!(
        wait_for_status(dir.path(), "idle"),
        "the re-armed service never settled; last status:\n{}",
        status_text(dir.path())
    );

    drain(daemon);
}

/// A second `stop` landing on an in-flight drain. The supervisor joins it to the waiters
/// already parked there and emits **nothing** until the join, so this verb has no prompt
/// frame to wait for at all — the accept deadline is skipped for it, and the report is the
/// drain in flight, exit 0. (Under an accept deadline it would read `the daemon did not
/// answer` and exit 1, for a command the daemon accepted.)
#[test]
fn control_stop_onto_an_in_flight_drain_reports_draining_and_exits_zero() {
    let (dir, daemon) = wedged_daemon_with(
        r#"
        service lunchbox::develop {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f started.marker" {
              run_cmd "touch started.marker"
              run_cmd "sleep 30"
            }
          }
        }
        "#,
    );
    assert!(
        wait_for(&dir.path().join("started.marker"), BUDGET),
        "the wedged run never started; log=\n{}",
        log(dir.path())
    );

    // The first stop begins a drain that cannot finish inside the settle wait: the run is
    // parked in a `sleep 30`.
    let (code, out, err) = control_with_env(
        dir.path(),
        &["stop", SVC],
        &[("AFKD_CONTROL_SETTLE_MS", "1500")],
    );
    assert_eq!(code, Some(0), "the drain was accepted; stderr=\n{err}");
    assert_eq!(out, format!("{SVC}: draining a run in flight"));

    // The second one joins that same drain — the case with no frame of its own to hear.
    let (code, out, err) = control_with_env(
        dir.path(),
        &["stop", SVC],
        &[("AFKD_CONTROL_SETTLE_MS", "1500")],
    );
    assert_eq!(
        code,
        Some(0),
        "joining an in-flight drain is not a failure; stderr=\n{err}"
    );
    assert_eq!(out, format!("{SVC}: draining a run in flight"));
    assert_eq!(
        log(dir.path())
            .matches(&format!("control from client #1: stop {SVC}"))
            .count(),
        1,
        "the second stop reached the daemon on its own connection; log=\n{}",
        log(dir.path())
    );

    // The run is parked in a `sleep 30`, so the graceful drain cannot complete.
    force_quit(daemon);
}

/// `afkd stop --abandon` — the verb `afkd force` was — settles a service wedged in a stop:
/// the first `stop` parks behind a run that cannot finish, and the abandon is what ends it.
/// Read off the client (exit 0, the one `abandoned` line) and off the daemon's transcript,
/// which records the command under its wire label `abandon` before it acts.
#[test]
fn control_stop_abandon_settles_a_wedged_stop() {
    let (dir, daemon) = wedged_daemon_with(
        r#"
        service lunchbox::develop {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f started.marker" {
              run_cmd "touch started.marker"
              run_cmd "sleep 30"
            }
          }
        }
        "#,
    );
    assert!(
        wait_for(&dir.path().join("started.marker"), BUDGET),
        "the wedged run never started; log=\n{}",
        log(dir.path())
    );

    // The stop that wedges: its drain is parked behind the `sleep 30`.
    let (code, out, err) = control_with_env(
        dir.path(),
        &["stop", SVC],
        &[("AFKD_CONTROL_SETTLE_MS", "1500")],
    );
    assert_eq!(code, Some(0), "the drain was accepted; stderr=\n{err}");
    assert_eq!(out, format!("{SVC}: draining a run in flight"));

    let (code, out, err) = control(dir.path(), &["stop", "--abandon", SVC]);
    assert_eq!(
        code,
        Some(0),
        "the abandon settled the stop; stderr=\n{err}"
    );
    assert_eq!(out, format!("{SVC}: abandoned"));
    assert!(
        log(dir.path()).contains(&format!("control from client #1: abandon {SVC}")),
        "the daemon recorded the abandon under its wire label; log=\n{}",
        log(dir.path())
    );

    // Not `force_quit`: the abandon killed the run's process group and settled the service,
    // so nothing is wedged any more and a single interrupt drains the daemon cleanly — the
    // teardown is itself the proof the stop is no longer stuck.
    daemon.signal(libc::SIGINT);
    assert_eq!(
        daemon.reap(BUDGET).status.code(),
        Some(0),
        "an abandoned service no longer holds the drain"
    );
}

// --- An unknown service never reaches the daemon --------------------------------

/// A mistyped name is caught **client-side**, against the attach snapshot, and no command
/// frame is written at all. That is load-bearing rather than a nicety: the supervisor
/// answers a control naming an unknown service with a plain `NoOp` — and, for a stop, a
/// `service_paused(true)` too — so on the wire a typo is indistinguishable from "already
/// stopped", and a client that skipped the check would report success for a service that
/// does not exist.
///
/// Proved on the daemon's own transcript, which records every control **before** it acts:
/// absence there is proof nothing was sent. Non-vacuously — the same log is asserted to
/// carry this client's `attached` record, so an empty or unwritten log cannot pass it.
#[test]
fn control_of_an_unknown_service_never_reaches_the_daemon() {
    let (dir, daemon) = daemon_with(
        r#"
        service lunchbox::develop {
          trigger interval { every 1h }
          run { run_cmd "true" }
        }
        "#,
    );
    assert!(
        wait_for_log(dir.path(), "service lunchbox::develop: armed"),
        "log=\n{}",
        log(dir.path())
    );

    let (code, out, err) = control(dir.path(), &["stop", "lunchbox::nope"]);
    assert_eq!(
        code,
        Some(1),
        "an unknown service is a failure; stdout=\n{out}"
    );
    assert!(
        err.contains("lunchbox::nope")
            && err.contains(&socket_path(dir.path()).display().to_string()),
        "the refusal names both the service and the endpoint it asked; stderr=\n{err}"
    );

    let transcript = log(dir.path());
    assert!(
        transcript.contains("client #0: attached"),
        "the client did attach, so the absence below is meaningful; log=\n{transcript}"
    );
    assert!(
        !transcript.contains("control from client"),
        "a command frame reached the daemon for a service that does not exist; \
         log=\n{transcript}"
    );

    drain(daemon);
}

// --- ADR-0047 #8: a base name addresses the whole instance family ---------------------

/// How many controls the transcript records for exactly `command`, from any client (each
/// invocation is its own process, so each takes the next client number). Line-**exact** on
/// the tail, so `stop <base>` is never satisfied by the `stop <base>.1` record whose text
/// contains it — the whole point of counting rather than `contains`.
fn controls_for(dir: &std::path::Path, command: &str) -> usize {
    let tail = format!(": {command}");
    log(dir)
        .lines()
        .filter(|line| line.contains("control from client #") && line.trim_end().ends_with(&tail))
        .count()
}

/// The card's fix, end to end against a real daemon: with `instances 2` live as
/// `lunchbox::develop.0` and `.1` (lang-v2 §12.5), the **authored** name — which no live
/// service carries — reaches both copies, one line each, in family order, exit 0; and a
/// **suffixed** name reaches that copy alone, leaving copy 0 untouched.
///
/// Both halves are read off the daemon's own transcript as well as the client's stdout: the
/// log records every control **before** it acts, so it is what proves two commands were
/// really sent for one operand, and that the second invocation sent only one — and that
/// none was ever sent for the bare authored name.
#[test]
fn control_of_a_base_reaches_every_copy_and_a_copy_name_reaches_one() {
    let (dir, daemon) = daemon_with(
        r#"
        service lunchbox::develop {
          instances 2
          trigger interval { every 1h }
          run { run_cmd "true" }
        }
        "#,
    );
    let copy0 = format!("{SVC}.0");
    let copy1 = format!("{SVC}.1");
    for name in [&copy0, &copy1] {
        assert!(
            wait_for_log(dir.path(), &format!("service {name}: armed")),
            "{name} never armed; log=\n{}",
            log(dir.path())
        );
    }

    // A verb every copy declines: one **failure** line per copy, still in family order,
    // still on stderr, and exit 1 — the family's report is the whole invocation's.
    let (code, out, err) = control(dir.path(), &["stop", "--abandon", SVC]);
    assert_eq!(code, Some(1), "a declined family exits 1; stdout=\n{out}");
    assert_eq!(
        err.lines().count(),
        2,
        "one line per copy, not one for the invocation; stderr=\n{err}"
    );
    assert!(
        err.lines().next().is_some_and(|l| l.starts_with(&copy0))
            && err.lines().nth(1).is_some_and(|l| l.starts_with(&copy1)),
        "the copies are reported in family order; stderr=\n{err}"
    );
    assert!(out.is_empty(), "no copy succeeded; stdout=\n{out}");

    // The authored name: one command per copy, one line per copy, in family order.
    let (code, out, err) = control(dir.path(), &["stop", SVC]);
    assert_eq!(
        code,
        Some(0),
        "stopping a whole family exits 0; stderr=\n{err}"
    );
    assert_eq!(out, format!("{copy0}: stopped\n{copy1}: stopped"));
    assert_eq!(controls_for(dir.path(), &format!("stop {copy0}")), 1);
    assert_eq!(controls_for(dir.path(), &format!("stop {copy1}")), 1);
    assert_eq!(
        controls_for(dir.path(), &format!("stop {SVC}")),
        0,
        "the bare name names no live service, so it is never sent; log=\n{}",
        log(dir.path())
    );

    // …and the family comes back together too.
    let (code, out, err) = control(dir.path(), &["start", SVC]);
    assert_eq!(code, Some(0), "the family re-arms; stderr=\n{err}");
    assert_eq!(out, format!("{copy0}: armed\n{copy1}: armed"));

    // The copy: exactly one line, and copy 0 is never named.
    let stops_of_copy0 = controls_for(dir.path(), &format!("stop {copy0}"));
    let (code, out, err) = control(dir.path(), &["stop", &copy1]);
    assert_eq!(code, Some(0), "stopping one copy exits 0; stderr=\n{err}");
    assert_eq!(out, format!("{copy1}: stopped"));
    assert_eq!(
        controls_for(dir.path(), &format!("stop {copy0}")),
        stops_of_copy0,
        "a suffixed operand must not reach copy 0; log=\n{}",
        log(dir.path())
    );
    assert!(
        status_text(dir.path())
            .lines()
            .any(|l| l.contains(&copy0) && l.contains("idle")),
        "copy 0 kept running; status=\n{}",
        status_text(dir.path())
    );

    drain(daemon);
}

// --- names fold case --------------------------------------------------

/// A case rename is cosmetic to the operator verbs: `afkd stop afkd::develop` acts on a
/// running `service Afkd::Develop` and reports it under the **daemon's** spelling, because
/// the frame is minted from the snapshot's name rather than from what was typed — which is
/// what keeps the supervisor's byte-exact `services.get_mut` finding it.
///
/// The sibling half is a negative: a name that folds to nothing live is still refused
/// client-side with **no** frame written. Proved on the daemon's own transcript, and
/// non-vacuously — the same log is asserted to carry this client's `attached` record, so an
/// empty or unwritten log cannot pass it.
#[test]
fn control_folds_the_operands_case_and_still_refuses_a_name_that_folds_to_nothing() {
    let (dir, daemon) = daemon_with(
        r#"
        service Afkd::Develop {
          trigger interval { every 1h }
          run { run_cmd "true" }
        }
        "#,
    );
    assert!(
        wait_for_log(dir.path(), "service Afkd::Develop: armed"),
        "log=\n{}",
        log(dir.path())
    );

    // Typed lowercase, acted on and reported as the daemon spells it.
    let (code, out, err) = control(dir.path(), &["stop", "afkd::develop"]);
    assert_eq!(
        code,
        Some(0),
        "the fold reaches the service; stderr=\n{err}"
    );
    assert_eq!(out, "Afkd::Develop: stopped");
    assert_eq!(
        controls_for(dir.path(), "stop Afkd::Develop"),
        1,
        "the frame must carry the daemon's spelling; log=\n{}",
        log(dir.path())
    );
    assert_eq!(
        controls_for(dir.path(), "stop afkd::develop"),
        0,
        "no frame may carry the typed spelling; log=\n{}",
        log(dir.path())
    );

    // …and shouted, it comes back the same way.
    let (code, out, err) = control(dir.path(), &["start", "AFKD::DEVELOP"]);
    assert_eq!(code, Some(0), "the family re-arms; stderr=\n{err}");
    assert_eq!(out, "Afkd::Develop: armed");

    // The negative: a name that folds to no live service is refused client-side, and the
    // refusal quotes what the operator typed.
    let before = log(dir.path()).matches("control from client").count();
    let (code, out, err) = control(dir.path(), &["stop", "Afkd::nope"]);
    assert_eq!(code, Some(1), "an unknown service fails; stdout=\n{out}");
    assert!(
        err.contains("Afkd::nope"),
        "the refusal names the service as typed; stderr=\n{err}"
    );
    let transcript = log(dir.path());
    assert!(
        transcript.contains("attached"),
        "the client did attach, so the count below is meaningful; log=\n{transcript}"
    );
    assert_eq!(
        transcript.matches("control from client").count(),
        before,
        "a command frame reached the daemon for a name that folds to nothing; \
         log=\n{transcript}"
    );

    drain(daemon);
}

// --- No daemon reachable ---------------------------------------------------------

/// With nothing listening, **every** verb refuses with the same line `afkd top` prints —
/// the same `AttachError::unreachable`, naming the resolved socket path and how to start a
/// daemon. Swept over all five so a verb cannot quietly grow its own wording.
#[test]
fn every_control_verb_with_no_daemon_exits_one_with_the_pointer() {
    let dir = v1::dir_with_config(
        r#"
        service lunchbox::develop {
          trigger interval { every 1h }
          run { run_cmd "true" }
        }
        "#,
    );
    let expected = socket_path(dir.path());

    for typed in CONTROL_VERBS {
        let verb = typed.join(" ");
        let (code, out, err) = control(dir.path(), &[typed, &[SVC]].concat());
        assert_eq!(
            code,
            Some(1),
            "`afkd {verb}` with no daemon; stdout=\n{out}"
        );
        assert!(
            err.contains("no afkd daemon reachable")
                && err.contains("start one with `afkd`")
                && err.contains(&expected.display().to_string()),
            "`afkd {verb}` must print the same pointer `afkd top` does, naming the socket \
             it resolved; stderr=\n{err}"
        );
        assert!(
            err.starts_with(&format!("afkd {verb}: ")),
            "a diagnostic about the invocation names the verb; stderr=\n{err}"
        );
    }
}

/// The TCP end of the same refusal: an `@host` target reaches the dial and names the
/// **address**, not the socket path. The address is a bare IPv6 out of RFC 3849's
/// documentation prefix for the reason `e2e_top.rs` states — it is never routed, needs no
/// resolver, and cannot meet a real daemon (a `0.0.0.0:8788` listener on this host answers
/// on every local address, `127.x` included).
#[test]
fn a_control_verb_at_an_unreachable_target_names_the_tcp_address() {
    let dir = v1::dir_with_config(
        r#"
        service lunchbox::develop {
          trigger interval { every 1h }
          run { run_cmd "true" }
        }
        "#,
    );

    let (code, out, err) = control(dir.path(), &["@2001:db8::1", "stop", SVC]);
    assert_eq!(
        code,
        Some(1),
        "an unreachable target fails at connect; stdout=\n{out}"
    );
    assert!(
        err.contains("no afkd daemon reachable at [2001:db8::1]:8788"),
        "the target reaches the dial with its default port; stderr=\n{err}"
    );
    assert!(
        err.contains("`bind` endpoint"),
        "a TCP miss points at the daemon's `bind` block, not at `afkd`; stderr=\n{err}"
    );
    assert!(
        !err.contains("refusing unrecognized input"),
        "the selector is accepted on a control verb; stderr=\n{err}"
    );
}

// --- A password-gated TCP endpoint -----------------------------------------------

/// A free loopback port, taken by binding `:0` and releasing it (the `e2e_top.rs` idiom).
fn free_loopback_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
    let port = listener.local_addr().expect("local_addr").port();
    drop(listener);
    port
}

/// The two-home TCP pattern: a daemon behind a password-gated `bind` endpoint, and a client
/// run from a **second** home whose config carries only `top { password }` — so the password
/// can only have come from config, and the client's own state directory holds no daemon at
/// all. The verb succeeds over TCP and never prompts.
#[test]
fn control_over_a_gated_tcp_endpoint_uses_the_stored_password() {
    let port = free_loopback_port();
    let (dir, daemon) = daemon_with(&format!(
        r#"
        bind {{
          listen "127.0.0.1:{port}"
          password "s3cret"
        }}
        service lunchbox::develop {{
          trigger interval {{ every 1h }}
          run {{ run_cmd "true" }}
        }}
        "#
    ));
    assert!(
        wait_for_log(dir.path(), "tcp endpoint bound"),
        "the daemon never bound its TCP endpoint; log=\n{}",
        log(dir.path())
    );

    let client = v1::dir_with_config("top {\n  password \"s3cret\"\n}\n");
    let target = format!("@127.0.0.1:{port}");
    let (code, out, err) = control(client.path(), &[&target, "stop", SVC]);
    assert_eq!(code, Some(0), "the gated stop succeeds; stderr=\n{err}");
    assert_eq!(out, format!("{SVC}: stopped"));
    assert!(
        !out.contains("Password") && !err.contains("Password"),
        "a stored password must never prompt; stdout=\n{out}\nstderr=\n{err}"
    );
    // The remote daemon really did it — read off its own transcript, not the client's word.
    assert!(
        wait_for_log(dir.path(), &format!("control from client #0: stop {SVC}")),
        "log=\n{}",
        log(dir.path())
    );

    drain(daemon);
}

/// The same endpoint from a home with **no** stored password and no stdin. The daemon
/// challenges, the prompt reads EOF (an empty answer), and the verb exits 1 naming the
/// endpoint and the config key to set — rather than redialling with an empty password and
/// reporting the daemon's generic reject, and rather than hanging on a terminal that is not
/// there. The bounded reap is what proves it never hangs.
#[test]
fn control_over_a_gated_endpoint_with_no_password_exits_one_naming_it() {
    let port = free_loopback_port();
    let (dir, daemon) = daemon_with(&format!(
        r#"
        bind {{
          listen "127.0.0.1:{port}"
          password "s3cret"
        }}
        service lunchbox::develop {{
          trigger interval {{ every 1h }}
          run {{ run_cmd "true" }}
        }}
        "#
    ));
    assert!(
        wait_for_log(dir.path(), "tcp endpoint bound"),
        "the daemon never bound its TCP endpoint; log=\n{}",
        log(dir.path())
    );

    // A client home with no `top { password }` at all, and stdin on /dev/null.
    let client = v1::dir_with_config(
        "service placeholder {\n  trigger none {}\n  run { run_cmd \"true\" }\n}\n",
    );
    let endpoint = format!("127.0.0.1:{port}");
    let mut cmd = std::process::Command::new(bin_path());
    clear_layout_env(&mut cmd)
        .current_dir(client.path())
        .env("HOME", client.path())
        .args([&format!("@{endpoint}"), "stop", SVC])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let child = Daemon::new(cmd.spawn().expect("spawn afkd stop"));
    // Bounded: a client that parked on a prompt it can never answer is killed here and the
    // test fails loudly rather than hanging the binary.
    let out = wait_or_kill(child, BUDGET);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "a gated endpoint with no password fails; stderr=\n{err}"
    );
    assert!(
        err.contains(&endpoint) && err.contains("top { password }"),
        "the refusal names the endpoint and the key to set; stderr=\n{err}"
    );
    // The daemon was never handed the command — the challenge came first.
    assert!(
        !log(dir.path()).contains("control from client"),
        "log=\n{}",
        log(dir.path())
    );

    drain(daemon);
}

// --- Usage / grammar at the real binary ------------------------------------------

/// The two grammar refusals, at the binary rather than at the parser: a verb with no
/// service is a usage line and exit **2** (a control verb has to be told which service),
/// and a surplus positional refuses naming the offender. Neither reaches a daemon — there
/// is none here — so a refusal that fell through to the attach would exit 1 and be caught.
#[test]
fn a_control_verb_refuses_a_missing_or_surplus_service() {
    let dir = v1::dir_with_config(
        r#"
        service lunchbox::develop {
          trigger interval { every 1h }
          run { run_cmd "true" }
        }
        "#,
    );

    for typed in CONTROL_VERBS {
        let verb = typed.join(" ");
        let (code, out, err) = control(dir.path(), typed);
        assert_eq!(
            code,
            Some(2),
            "`afkd {verb}` with no service; stdout=\n{out}"
        );
        assert_eq!(
            err,
            format!("afkd: {verb} needs a service: afkd {verb} SERVICE (as the daemon names it)")
        );
    }

    let (code, _, err) = control(dir.path(), &["stop", SVC, "lunchbox::staging"]);
    assert_eq!(
        code,
        Some(2),
        "a second positional is a usage error; stderr=\n{err}"
    );
    assert_eq!(
        err, "afkd: refusing unrecognized input: lunchbox::staging",
        "the surplus is named, with no `→` hint (that belongs to `top`'s retired positional)"
    );
}

/// The selector is position-free on a control verb too: both orders are the same
/// invocation, proved by driving both against **one** live daemon and asserting they
/// produce the same observable outcome rather than two hand-written expectations.
#[test]
fn a_control_verbs_target_reads_the_same_either_side_of_the_verb() {
    let port = free_loopback_port();
    let (dir, daemon) = daemon_with(&format!(
        r#"
        bind {{
          listen "127.0.0.1:{port}"
          password "s3cret"
        }}
        service lunchbox::develop {{
          autostart false
          trigger interval {{ every 1h }}
          run {{ run_cmd "true" }}
        }}
        "#
    ));
    assert!(
        wait_for_log(dir.path(), "tcp endpoint bound"),
        "the daemon never bound its TCP endpoint; log=\n{}",
        log(dir.path())
    );

    let client = v1::dir_with_config("top {\n  password \"s3cret\"\n}\n");
    let target = format!("@127.0.0.1:{port}");
    // The service is parked, so a stop is the idempotent case — repeatable, and identical
    // whichever order the two arguments were typed in.
    let before = control(client.path(), &[&target, "stop", SVC]);
    let after = control(client.path(), &["stop", SVC, &target]);
    assert_eq!(
        before, after,
        "`afkd @host stop svc` and `afkd stop svc @host` are not the same invocation"
    );
    assert_eq!(before.0, Some(0));
    assert_eq!(before.1, format!("{SVC}: already stopped"));

    drain(daemon);
}

// --- The sixth verb: `afkd reload` (ADR-0079 §2a amendment) ----------------------------

/// One reload, asked over both transports, must read the same either side of the wire — so
/// the two `(code, stdout, stderr)` triples are compared to **each other** rather than to
/// two hand-written strings, and only then is the shared text pinned.
///
/// The remote half runs from a *second* home carrying only `top { password }`, the two-home
/// TCP pattern above: the client's own state directory holds no daemon at all, so a `reload`
/// that quietly fell back to the local socket would have nothing to reach.
///
/// "It reached the daemon" is read off the daemon's own transcript (ADR-0065), which records
/// each control **before** it acts — never off the client's word.
#[test]
fn reload_reads_the_same_either_side_of_the_wire() {
    let port = free_loopback_port();
    let (dir, daemon) = daemon_with(&format!(
        r#"
        bind {{
          listen "127.0.0.1:{port}"
          password "s3cret"
        }}
        service lunchbox::develop {{
          trigger interval {{ every 1h }}
          run {{ run_cmd "true" }}
        }}
        "#
    ));
    assert!(
        wait_for_log(dir.path(), "tcp endpoint bound"),
        "the daemon never bound its TCP endpoint; log=\n{}",
        log(dir.path())
    );

    let client = v1::dir_with_config("top {\n  password \"s3cret\"\n}\n");
    let target = format!("@127.0.0.1:{port}");
    let local = control(dir.path(), &["reload"]);
    let remote = control(client.path(), &[&target, "reload"]);

    assert_eq!(
        local, remote,
        "`afkd reload` and `afkd @host reload` are not the same command"
    );
    assert_eq!(
        local.0,
        Some(0),
        "a clean reload exits 0; stderr=\n{}",
        local.2
    );
    assert_eq!(
        local.1, "Config reloaded (no changes)",
        "the no-change wording is the daemon's own, printed verbatim"
    );
    assert_eq!(local.2, "", "a successful reload says nothing on stderr");
    assert!(
        !local.1.contains("Password") && !local.2.contains("Password"),
        "a stored password must never prompt; {local:?}"
    );
    // Two reloads reached the daemon, one per client — read off its transcript, which
    // records the control it was handed before it acted on it.
    for client_id in [0, 1] {
        assert!(
            wait_for_log(
                dir.path(),
                &format!("control from client #{client_id}: reload")
            ),
            "the daemon was not handed both reloads; log=\n{}",
            log(dir.path())
        );
    }

    drain(daemon);
}

/// A config that loads with a **warning** and changes nothing for it: the stock service plus
/// an `include` glob matching nothing in the config's own directory — which exists and is
/// listable, so the directive is an `EmptyIncludeGlob` warning rather than a read fault.
const WARNED_SERVICE: &str = r#"
        include "*.none"
        service lunchbox::develop {
          trigger interval { every 1h }
          run { run_cmd "true" }
        }
"#;

/// Split a verb's stderr into lines, for the exactly-once assertions below.
fn stderr_lines(err: &str) -> Vec<&str> {
    err.lines().filter(|l| !l.is_empty()).collect()
}

/// The config's warnings belong to the config commands and the run, not to every verb that
/// reads `afkd.conf` for its `top { }` defaults. Run from the daemon's own home — so the
/// client reads the very file that warns — `status`, `queue`, `runs` and `restart` each exit
/// as they always have with no `*.none` line on stderr, while `reload` prints the warning
/// exactly once, on stderr, ahead of its unchanged verdict line on stdout.
#[test]
fn client_verbs_leave_the_local_configs_warnings_to_the_config_commands() {
    let (dir, daemon) = daemon_with(WARNED_SERVICE);
    assert!(
        wait_for_log(dir.path(), "loaded:"),
        "the daemon never finished loading; log=\n{}",
        log(dir.path())
    );

    for (args, want) in [
        (&["status"][..], Some(0)),
        (&["queue"][..], Some(1)),
        (&["runs", SVC][..], Some(1)),
        (&["restart", SVC][..], Some(0)),
    ] {
        let (code, out, err) = control(dir.path(), args);
        assert_eq!(code, want, "{args:?}: stdout=\n{out}\nstderr=\n{err}");
        assert!(
            !err.contains("*.none"),
            "{args:?} printed the local config's warning; stderr=\n{err}"
        );
    }
    // Nothing precedes the one diagnostic `runs` and `queue` do print: no run, no lanes.
    let (_, _, err) = control(dir.path(), &["runs", SVC]);
    assert_eq!(
        stderr_lines(&err),
        vec![format!(
            "afkd runs: no run corpus at {}",
            runs_root(dir.path()).display()
        )
        .as_str()],
        "stderr=\n{err}"
    );
    let (_, _, err) = control(dir.path(), &["queue"]);
    assert_eq!(
        stderr_lines(&err),
        vec![format!(
            "afkd queue: the daemon at {} has no queues",
            socket_path(dir.path()).display()
        )
        .as_str()],
        "stderr=\n{err}"
    );

    let (code, out, err) = control(dir.path(), &["reload"]);
    assert_eq!(
        code,
        Some(0),
        "a warned reload still applies; stderr=\n{err}"
    );
    assert_eq!(
        out, "Config reloaded (no changes)",
        "stdout is the verdict alone"
    );
    let lines = stderr_lines(&err);
    assert_eq!(
        lines.len(),
        1,
        "the warning prints exactly once; stderr=\n{err}"
    );
    assert!(
        lines[0].contains("*.none")
            && lines[0].starts_with(&format!("{}:", v1::main_conf(dir.path()).display())),
        "the warning names the config's own file; stderr=\n{err}"
    );

    // The applied arm carries them too: an edit that adds a service reconciles and swaps the
    // config, and its verdict comes out beside the same one warning.
    std::fs::write(
        v1::main_conf(dir.path()),
        format!(
            "{WARNED_SERVICE}\nservice lunchbox::review {{\n  trigger interval {{ every 1h }}\n  \
             run {{ run_cmd \"true\" }}\n}}\n"
        ),
    )
    .expect("add a service to the config");
    let (code, out, err) = control(dir.path(), &["reload"]);
    assert_eq!(code, Some(0), "stderr=\n{err}");
    assert!(
        out.starts_with("Config reloaded: 1 added"),
        "stdout=\n{out}"
    );
    let lines = stderr_lines(&err);
    assert_eq!(
        lines.len(),
        1,
        "the warning prints exactly once; stderr=\n{err}"
    );
    assert!(lines[0].contains("*.none"), "stderr=\n{err}");

    drain(daemon);
}

/// A reload's warnings are the **daemon's**, about the file on its own disk. The two-home TCP
/// pattern makes the two files differ: the daemon's config warns, the client's (`top {
/// password }` only) does not — so the one warning `afkd @host reload` prints can only have
/// crossed the wire, and it names the daemon's `afkd.conf`, never the client's.
#[test]
fn a_remote_reload_prints_the_daemons_warnings_not_the_clients() {
    let port = free_loopback_port();
    let (dir, daemon) = daemon_with(&format!(
        r#"
        bind {{
          listen "127.0.0.1:{port}"
          password "s3cret"
        }}
        {WARNED_SERVICE}
        "#
    ));
    assert!(
        wait_for_log(dir.path(), "tcp endpoint bound"),
        "the daemon never bound its TCP endpoint; log=\n{}",
        log(dir.path())
    );

    let client = v1::dir_with_config("top {\n  password \"s3cret\"\n}\n");
    let target = format!("@127.0.0.1:{port}");
    let (code, out, err) = control(client.path(), &[&target, "reload"]);
    assert_eq!(code, Some(0), "stderr=\n{err}");
    assert_eq!(out, "Config reloaded (no changes)");
    let lines = stderr_lines(&err);
    assert_eq!(
        lines.len(),
        1,
        "the daemon's warning prints exactly once; stderr=\n{err}"
    );
    assert!(
        lines[0].contains("*.none")
            && lines[0].starts_with(&format!("{}:", v1::main_conf(dir.path()).display())),
        "the warning names the daemon's file; stderr=\n{err}"
    );
    assert!(
        !err.contains(&client.path().display().to_string()),
        "nothing about the client's own home; stderr=\n{err}"
    );

    drain(daemon);
}

/// The property this verb exists for. A daemon running a valid config, whose config
/// file is then overwritten with a tree that does not parse. The reload cannot build, the
/// daemon keeps the last-good config, and the command exits **1** carrying the loader's own
/// diagnostic — where `SIGHUP` could only ever exit 0, having returned the moment the signal
/// was delivered.
///
/// The last-good guarantee is asserted too: the daemon still drains cleanly afterwards, so
/// the rejected reload left a running supervisor and not a wreck.
#[test]
fn reload_of_a_broken_config_exits_one_with_the_fault() {
    let (dir, daemon) = daemon_with(
        r#"
        service lunchbox::develop {
          trigger interval { every 1h }
          run { run_cmd "true" }
        }
        "#,
    );
    assert!(
        wait_for_log(dir.path(), "loaded:"),
        "the daemon never finished loading; log=\n{}",
        log(dir.path())
    );

    std::fs::write(
        v1::main_conf(dir.path()),
        "service lunchbox::develop { this is not valid afkd config",
    )
    .expect("rewrite the config to a malformed tree");

    let (code, out, err) = control(dir.path(), &["reload"]);
    assert_eq!(
        code,
        Some(1),
        "a config that did not build must not exit 0; stdout=\n{out}\nstderr=\n{err}"
    );
    assert_eq!(
        out, "",
        "a failed reload says nothing on stdout — a `$(afkd reload)` must capture nothing"
    );
    assert!(
        err.starts_with("Reload failed: ") && err.contains("line 1"),
        "the loader's own diagnostic reaches the operator; stderr=\n{err}"
    );
    assert!(
        err.ends_with("- previous config still active"),
        "the line says which config is running; stderr=\n{err}"
    );
    // Last-good really is still active: the daemon it left behind drains cleanly.
    drain(daemon);
}

/// `reload` takes no positional, so a value after it is the ordinary
/// surplus refusal — exit **2**, naming the offender, with no `→` hint (that belongs to
/// `top`'s retired positional). No daemon is running here, so a refusal that fell through to
/// the attach would exit 1 and be caught.
#[test]
fn reload_refuses_a_surplus_positional() {
    let dir = v1::dir_with_config(
        r#"
        service lunchbox::develop {
          trigger interval { every 1h }
          run { run_cmd "true" }
        }
        "#,
    );

    let (code, out, err) = control(dir.path(), &["reload", "extra"]);
    assert_eq!(
        code,
        Some(2),
        "a surplus positional is a usage error; stdout=\n{out}"
    );
    assert_eq!(err, "afkd: refusing unrecognized input: extra");
    // The plausible mistake, refused the same way: `reload` acts on the config the *daemon*
    // holds, so naming one here cannot mean anything.
    let (code, _, err) = control(dir.path(), &["reload", "other.conf"]);
    assert_eq!(code, Some(2), "stderr=\n{err}");
    assert_eq!(err, "afkd: refusing unrecognized input: other.conf");
}

/// A **draining** daemon refuses `reload` like every other operator verb
/// (it would otherwise kick off a reconcile against a supervisor that is winding down), and
/// the client reports that refusal in the daemon's own words with exit 1 — not a timeout,
/// and certainly not a success.
///
/// The escalation is open-coded rather than run through `force_quit`, which owns the first
/// interrupt itself: here the first one has to land before the command is sent.
#[test]
fn reload_at_a_draining_daemon_exits_one_naming_the_shutdown() {
    let (dir, daemon) = wedged_daemon_with(
        r#"
        service lunchbox::develop {
          trigger interval { every 1h }
          run { run_cmd "sh -c 'sleep 45'" }
        }
        "#,
    );
    assert!(
        wait_for_log(dir.path(), "loaded:"),
        "the daemon never finished loading; log=\n{}",
        log(dir.path())
    );
    // Wedge it: a run that cannot finish, so the first interrupt starts a drain that parks.
    let (code, _, err) = control(dir.path(), &["run", SVC]);
    assert_eq!(code, Some(0), "the run was accepted; stderr=\n{err}");

    daemon.signal(libc::SIGINT);
    assert!(
        daemon.wait_for_stderr_line(DRAIN_NOTICE, BUDGET),
        "the interrupt never began the drain"
    );

    let (code, out, err) = control(dir.path(), &["reload"]);
    assert_eq!(
        code,
        Some(1),
        "a refused reload is a failure; stdout=\n{out}\nstderr=\n{err}"
    );
    assert_eq!(out, "", "a refusal says nothing on stdout");
    assert_eq!(
        err, "afkd reload: The daemon is shutting down",
        "the daemon's own refusal text, prefixed as a statement about the invocation"
    );

    daemon.signal(libc::SIGINT);
    assert_eq!(
        daemon.reap(BUDGET).status.code(),
        Some(130),
        "the forced quit exits 130"
    );
}
