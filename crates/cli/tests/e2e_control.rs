//! End-to-end **one-shot control verb** tests (ADR-0079 §2a): `afk start|stop|restart|run
//! <service>` and `afk stop --abandon <service>` driven as a real process against a real
//! daemon over a real socket, and what a run reads of a verb that drains it,
//! `afkd.is_stopping()`. The password-gated endpoint is driven with an `afk queue` set too.
//!
//! The sibling of `e2e_top.rs`, minus the PTY: these verbs have no terminal, so the
//! observables are the process's own stdout/stderr, its exit code, and the daemon's own
//! transcript (`<state dir>/daemon.log`, ADR-0065) — which records every control it is
//! handed **before** it acts, so the log is also how "no command was sent at all" is proved.
//!
//! ## The two waits, and why the suite overrides the second
//!
//! A control verb holds the daemon to two deadlines: **accept** (5s — something about this
//! service must arrive) and **settle** (30s — the terminal edge, matching the daemon's own
//! `CONTROL_ACK_WAIT`). The abandon case deliberately outruns the settle one — a `stop` onto
//! a drain that cannot finish — so it shortens it with `AFKD_CONTROL_SETTLE_MS` on the child
//! rather than paying 30 seconds of wall clock. That is the `AFKD_FAKE_NOW` idiom: a
//! test-only knob, set on the child only, so a parallel test cannot race the axis.

use std::time::Duration;

use crate::common::*;

/// A generous bounded budget for every on-disk / process wait, matching `e2e_top.rs`: a
/// never-satisfied predicate fails loudly well before the test binary's own timeout.
const BUDGET: Duration = Duration::from_secs(10);

/// The service every fixture names — **qualified**, as the daemon really knows one, so the
/// name survives the argv, the wire and the daemon log in one piece. It is `develop` in the
/// `lunchbox` package, which every fixture below writes.
const SVC: &str = "lunchbox.develop";

/// The stock `lunchbox` package: `develop` on an hour-long interval, so it arms, settles idle
/// and never runs inside a test.
const DEVELOP: &str = r#"import "afkd"; import "svc:interval"
develop :: service(interval) {
  every 1h

  on_run proc(run: afkd.Run) {
    $ true
  }
}
"#;

/// A `lunchbox` package whose `develop` wedges its first run in a 30s `sleep`, with a
/// statement after the wedge: the wedge is an `sh()` call, so a killed step does not fault
/// the run on its own, and only a cancelled token keeps the run from touching `after.marker`
/// once the step returns.
const WEDGED_THEN_MORE: &str = r#"import "afkd"; import "svc:interval"
develop :: service(interval) {
  every 100ms

  on_run proc(run: afkd.Run) {
    match sh("test ! -f started.marker") {
      Ok(_) => {
        _ = sh("touch started.marker; sleep 30")
        $ touch after.marker
      }
      Err(_) => { }
    }
  }
}
"#;

/// A `lunchbox` package whose hand-run `develop` polls five times an hour apart, checking
/// `afkd.is_stopping()` before each poll, and appends each read to `seen.txt`. A poll writes its
/// read before it touches `polling.marker`, so a verb sent once the marker exists comes after
/// that read; the next read follows an hour's `time.sleep` only a drain can cut short. `on_stop`
/// appends its own read.
const POLLER: &str = r#"import "afkd"; import "std:bool"; import "std:int"; import "std:time"; import "svc:manual"
develop :: service(manual) {
  on_run proc(run: afkd.Run) {
    for i in 0..<5 {
      if afkd.is_stopping() {
        $ echo poll #{int.to_str(i)} stopping >> seen.txt
        break
      }
      $ echo poll #{int.to_str(i)} #{bool.to_str(afkd.is_stopping())} >> seen.txt
      $ touch polling.marker
      time.sleep(1h)
    }
  }

  on_stop proc() {
    $ echo on_stop #{bool.to_str(afkd.is_stopping())} >> seen.txt
  }
}
"#;

/// The entry's `daemon { }` block binding a TCP endpoint on `port` behind `password "s3cret"`.
fn gated_block(port: u16) -> String {
    format!("daemon {{\n  listen   \"127.0.0.1:{port}\"\n  password \"s3cret\"\n}}\n")
}

/// A `ticker` service for the `lunchbox` package that touches `marker` every 100ms, so a
/// reload that changes the marker changes the step and nothing else.
fn ticker(marker: &str) -> String {
    format!(
        "ticker :: service(interval) {{\n  every 100ms\n\n  on_run proc(run: afkd.Run) {{\n    \
         $ touch {marker}\n  }}\n}}\n"
    )
}

/// The five service verbs as the operator types them, swept by the cases that must hold for
/// every one: four are a single word, and `abandon` is `stop` with its flag (ADR-0083 §1.4).
const CONTROL_VERBS: [&[&str]; 5] = [
    &["start"],
    &["stop"],
    &["restart"],
    &["run"],
    &["stop", "--abandon"],
];

/// Starts a daemon on a fresh home holding `main` and the `lunchbox` package `lunchbox`
/// ([`dir_with_tree`]), and waits for its control socket. The prologue of every case below.
fn daemon_with(main: &str, lunchbox: &str) -> (tempfile::TempDir, Daemon) {
    let dir = dir_with_tree(main, &[("lunchbox", lunchbox)]);
    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );
    (dir, daemon)
}

/// Runs one control verb against the daemon in `dir` and returns `(exit code, stdout,
/// stderr)`. Each invocation is its own process — that *is* the surface under test.
fn control(dir: &std::path::Path, args: &[&str]) -> (Option<i32>, String, String) {
    control_with_env(dir, args, &[])
}

/// [`control`], with extra environment on the child — the two wait overrides, and a
/// `HOME` the caller has already seeded (the TCP cases run the client from a *second*
/// home, a [`client_home`]).
fn control_with_env(
    dir: &std::path::Path,
    args: &[&str],
    env: &[(&str, &str)],
) -> (Option<i32>, String, String) {
    let out = run_subcommand_args_with_env(dir, args, env);
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).trim_end().to_owned(),
        String::from_utf8_lossy(&out.stderr).trim_end().to_owned(),
    )
}

/// The daemon's transcript so far.
fn log(dir: &std::path::Path) -> String {
    std::fs::read_to_string(daemon_log(dir)).unwrap_or_default()
}

/// Polls the daemon's transcript until `needle` appears, up to [`BUDGET`] — the daemon-side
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

/// A daemon whose stderr is **streamed**, for the case whose `lunchbox` package is wedged by
/// construction (a `sleep` in a run), and wait for its control socket.
fn wedged_daemon_with(lunchbox: &str) -> (tempfile::TempDir, StreamingDaemon) {
    let dir = dir_with_tree("", &[("lunchbox", lunchbox)]);
    let daemon = spawn_headless_streaming(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );
    (dir, daemon)
}

/// Drains the daemon and asserts it exited cleanly — the teardown every case ends with, so a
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

// --- against a live local daemon -----------------------------------------------------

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
    let (dir, daemon) = daemon_with("", DEVELOP);
    assert!(
        wait_for_log(dir.path(), "service lunchbox.develop: armed"),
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
        wait_for_log(dir.path(), "service lunchbox.develop: armed"),
        "log=\n{}",
        log(dir.path())
    );

    drain(daemon);
}

/// The honesty leg, and the reason `start` settles on `ServiceArmed` rather than on the
/// admission the daemon emits first: a service whose `on_start` faults **never** emits `armed`.
/// The dashboard suite's `top_s_recovers_a_service_that_crashed_on_init` (`e2e_top.rs`) pins
/// the same case for `[s]`, which must not look like it worked against a failing `on_start`,
/// and the CLI verb is held to it too.
///
/// Both legs, so the failure is not a permanently-red artefact: the `on_start`'s precondition
/// is then created and the same command exits 0.
#[test]
fn control_start_of_a_faulting_init_exits_one_with_the_fault_text() {
    let (dir, daemon) = daemon_with(
        "",
        r#"import "afkd"; import "svc:interval"
develop :: service(interval) {
  every     1h
  autostart false

  on_start proc() {
    $ test -f ready
  }

  on_run proc(run: afkd.Run) {
    $ true
  }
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
        "a start whose on_start faults must not report success; stdout=\n{out}\nstderr=\n{err}"
    );
    assert!(
        err.starts_with(&format!("{SVC}: on_start faulted - ")) && err.contains("test -f ready"),
        "the line must carry the fault's own text, naming what failed; stderr=\n{err}"
    );
    assert!(
        out.is_empty(),
        "a failure says nothing on stdout; stdout=\n{out}"
    );

    // The park has to have joined the crashed thread before a re-`start` is admissible —
    // the daemon announces the same crash a second time on that edge.
    assert!(
        wait_for_log(dir.path(), "service lunchbox.develop: crashed"),
        "log=\n{}",
        log(dir.path())
    );
    std::fs::write(dir.path().join("ready"), b"").expect("create the on_start's precondition");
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

/// A plain `stop` drains: the run in flight runs on to its end. `afk stop --abandon` is the
/// hard cut — it kills the run's process group **and** cancels the run, so the statement
/// after the killed step never runs, rather than the rest of the run carrying on after the
/// operator cut it. The reclaim, well inside the wedge's 30s, proves the group died.
#[test]
fn control_stop_abandon_cuts_the_rest_of_a_draining_run() {
    let (dir, daemon) = wedged_daemon_with(WEDGED_THEN_MORE);
    assert!(
        wait_for(&dir.path().join("started.marker"), BUDGET),
        "the wedged run never started; log=\n{}",
        log(dir.path())
    );

    let (code, out, err) = control_with_env(
        dir.path(),
        &["stop", SVC],
        &[("AFKD_CONTROL_SETTLE_MS", "1500")],
    );
    assert_eq!(code, Some(0), "the drain was accepted; stderr=\n{err}");
    assert_eq!(out, format!("{SVC}: draining a run in flight"));

    let (code, out, err) = control(dir.path(), &["stop", "--abandon", SVC]);
    assert_eq!(code, Some(0), "the abandon was accepted; stderr=\n{err}");
    assert_eq!(out, format!("{SVC}: abandoned"));
    assert!(
        wait_for_log(dir.path(), &format!("service {SVC}: stopped")),
        "the leaked thread exited and its join reclaimed the service; log=\n{}",
        log(dir.path())
    );
    assert!(
        !dir.path().join("after.marker").exists(),
        "the abandon cut the run: the statement after the killed step never ran; log=\n{}",
        log(dir.path())
    );

    daemon.signal(libc::SIGINT);
    assert_eq!(
        daemon.reap(BUDGET).status.code(),
        Some(0),
        "an abandoned service no longer holds the drain"
    );
}

/// `afkd.is_stopping()` is `false` until a drain reaches the run, and `true` from then on,
/// whichever of a stop, a restart and a quit drains it. Each leg runs [`POLLER`]'s `develop`
/// by hand, waits for its first poll, and drains it: the first poll read `false` before the
/// verb was sent, the poll the drain woke reads `true` and ends the loop rather than running
/// the three polls left, and `on_stop` reads `true` too. The quit leg's first poll also shows
/// that the run after a restart reads `false` again.
#[test]
fn afkd_is_stopping_turns_true_when_a_stop_a_restart_or_a_quit_drains_the_run() {
    let (dir, daemon) = daemon_with("", POLLER);
    assert!(
        wait_for_log(dir.path(), "service lunchbox.develop: armed"),
        "the service never armed; log=\n{}",
        log(dir.path())
    );
    let marker = dir.path().join("polling.marker");
    let seen = dir.path().join("seen.txt");
    let leg = ["poll 0 false", "poll 1 stopping", "on_stop true"];
    // Run `develop`, and wait until its first poll has read `false` and written it down.
    let first_poll = || {
        let _ = std::fs::remove_file(&marker);
        let (code, _, err) = control(dir.path(), &["run", SVC]);
        assert_eq!(code, Some(0), "the run was delivered; stderr=\n{err}");
        assert!(
            wait_for(&marker, BUDGET),
            "the run never polled; log=\n{}",
            log(dir.path())
        );
    };
    // Wait for `seen.txt` to hold `legs` legs' lines, and hold it to those and no more.
    let assert_seen = |legs: usize| {
        let want = leg.repeat(legs);
        let deadline = std::time::Instant::now() + BUDGET;
        let mut lines = Vec::new();
        while lines.len() < want.len() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
            let text = std::fs::read_to_string(&seen).unwrap_or_default();
            lines = text.lines().map(str::to_owned).collect();
        }
        assert_eq!(lines, want, "log=\n{}", log(dir.path()));
    };

    first_poll();
    let (code, _, err) = control(dir.path(), &["stop", SVC]);
    assert_eq!(code, Some(0), "the stop drained the run; stderr=\n{err}");
    assert_seen(1);
    let (code, _, err) = control(dir.path(), &["start", SVC]);
    assert_eq!(code, Some(0), "the start re-armed it; stderr=\n{err}");

    first_poll();
    let (code, _, err) = control(dir.path(), &["restart", SVC]);
    assert_eq!(
        code,
        Some(0),
        "the restart drained and re-armed it; stderr=\n{err}"
    );
    assert_seen(2);

    first_poll();
    drain(daemon);
    assert_seen(3);
}

// --- no daemon reachable --------------------------------------------------------------

/// With nothing listening, **every** verb refuses with the same line `afk top` prints —
/// the same `AttachError::unreachable`, naming the resolved socket path and how to start a
/// daemon. Swept over all five so a verb cannot quietly grow its own wording.
#[test]
fn every_control_verb_with_no_daemon_exits_one_with_the_pointer() {
    let dir = dir_with_tree("", &[("lunchbox", DEVELOP)]);
    let expected = socket_path(dir.path());

    for typed in CONTROL_VERBS {
        let verb = typed.join(" ");
        let (code, out, err) = control(dir.path(), &[typed, &[SVC]].concat());
        assert_eq!(code, Some(1), "`afk {verb}` with no daemon; stdout=\n{out}");
        assert!(
            err.contains("no afkd daemon reachable")
                && err.contains("start one with `afkd`")
                && err.contains(&expected.display().to_string()),
            "`afk {verb}` must print the same pointer `afk top` does, naming the socket \
             it resolved; stderr=\n{err}"
        );
        assert!(
            err.starts_with(&format!("afk {verb}: ")),
            "a diagnostic about the invocation names the verb; stderr=\n{err}"
        );
    }
}

// --- a password-gated TCP endpoint ----------------------------------------------------

/// A free loopback port, taken by binding `:0` and releasing it (the `e2e_top.rs` idiom).
fn free_loopback_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
    let port = listener.local_addr().expect("local_addr").port();
    drop(listener);
    port
}

/// The two-home TCP pattern: a daemon behind a password-gated `listen` endpoint, and a client
/// run from a **second** home whose state directory holds no daemon at all, answering the
/// daemon's challenge with the password piped on its stdin. Each verb prompts exactly once, on
/// stderr, and succeeds over TCP, its stdout the one line a `$(…)` capture wants.
#[test]
fn a_verb_over_a_gated_tcp_endpoint_reads_a_piped_password() {
    let port = free_loopback_port();
    let (dir, daemon) = daemon_with(
        &gated_block(port),
        &format!("{DEVELOP}\nheavy :: queue {{ capacity 1 }}\n"),
    );
    assert!(
        wait_for_log(dir.path(), "tcp endpoint bound"),
        "the daemon never bound its TCP endpoint; log=\n{}",
        log(dir.path())
    );

    let client = client_home();
    let target = format!("@127.0.0.1:{port}");
    // The verb as typed, the line it prints, and the daemon's record of it. The record's
    // client number is deliberately not matched.
    for (args, printed, recorded) in [
        (
            &["stop", SVC][..],
            format!("{SVC}: stopped"),
            format!(": stop {SVC}"),
        ),
        (
            &["queue", "lunchbox.heavy", "2"][..],
            "lunchbox.heavy: capacity 2".to_owned(),
            ": queue lunchbox.heavy capacity 2".to_owned(),
        ),
    ] {
        let piped = run_with_stdin(
            client.path(),
            &[&[target.as_str()], args].concat(),
            b"s3cret\n",
        );
        let (out, err) = (
            String::from_utf8_lossy(&piped.stdout).trim_end().to_owned(),
            String::from_utf8_lossy(&piped.stderr),
        );
        assert_eq!(
            piped.status.code(),
            Some(0),
            "the gated {args:?} succeeds; stdout=\n{out}\nstderr=\n{err}"
        );
        assert_eq!(out, printed, "the prompt must not land on stdout");
        assert_eq!(
            err.matches("Password:").count(),
            1,
            "{args:?}: the challenge prompts exactly once; stderr=\n{err}"
        );
        // The remote daemon really did it — read off its own transcript, not the client's word.
        assert!(
            wait_for_log(dir.path(), &recorded),
            "{args:?} never crossed the gate; log=\n{}",
            log(dir.path())
        );
    }

    drain(daemon);
}

/// The same endpoint with no stdin to answer from. The daemon challenges, the prompt reads EOF
/// (an empty answer), and the verb exits 1 naming the endpoint and how to give a password —
/// rather than redialling with an empty password and
/// reporting the daemon's generic reject, and rather than hanging on a terminal that is not
/// there. The bounded reap is what proves it never hangs.
#[test]
fn control_over_a_gated_endpoint_with_no_password_exits_one_naming_it() {
    let port = free_loopback_port();
    let (dir, daemon) = daemon_with(&gated_block(port), DEVELOP);
    assert!(
        wait_for_log(dir.path(), "tcp endpoint bound"),
        "the daemon never bound its TCP endpoint; log=\n{}",
        log(dir.path())
    );

    // A client home, and stdin on /dev/null.
    let client = client_home();
    let endpoint = format!("127.0.0.1:{port}");
    let mut cmd = std::process::Command::new(afk_path());
    clear_layout_env(&mut cmd)
        .current_dir(client.path())
        .env("HOME", client.path())
        .args([&format!("@{endpoint}"), "stop", SVC])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let child = Daemon::new(cmd.spawn().expect("spawn afk stop"));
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
        err.contains(&format!(
            "{endpoint} requires a password - type it at the prompt or pipe it on stdin"
        )),
        "the refusal names the endpoint and how to give a password; stderr=\n{err}"
    );
    // The daemon was never handed the command — the challenge came first.
    assert!(
        !log(dir.path()).contains("control from client"),
        "log=\n{}",
        log(dir.path())
    );

    drain(daemon);
}

// --- A daemon call on another machine's daemon (reference §14.6, §14.7) -------------------

/// `say`, which prints a daemon call's error as `[service] message`, or `nil`, and the `main`
/// of a script whose body is `body`.
fn remote_script(body: &str) -> String {
    format!(
        "import \"afkd\"\n\nsay :: proc(r: result[nil, afkd.Daemon_Error]) {{\n  match r {{\n    Ok() => $ echo nil\n    Err(err) => $ echo [#{{err.service}}] #{{err.message}}\n  }}\n}}\n\nmain :: proc() {{\n{body}}}\n"
    )
}

/// Runs the script `src` by hand from `home`, as `afkd FILE`, with stdin on /dev/null and
/// bounded by [`BUDGET`]: a call that prompted or hung is killed and fails the case.
fn run_script(home: &std::path::Path, src: &str) -> std::process::Output {
    let script = home.join("work").join("remote.afk");
    std::fs::create_dir_all(script.parent().expect("has a parent")).expect("mk the work dir");
    std::fs::write(&script, src).expect("write the script");
    let mut cmd = std::process::Command::new(afk_path());
    clear_layout_env(&mut cmd)
        .current_dir(home)
        .envs(home_env(home))
        .arg(&script)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    wait_or_kill(Daemon::new(cmd.spawn().expect("spawn the script")), BUDGET)
}

/// Whether the daemon in `dir` logged a control `stop` of [`SVC`] from any client.
fn logged_a_stop(dir: &std::path::Path) -> bool {
    let stop = format!(": stop {SVC}");
    log(dir)
        .lines()
        .any(|line| line.contains("control from client #") && line.ends_with(&stop))
}

/// A script in one home stops a service on a password-gated daemon of another home, the
/// two-home TCP pattern of [`a_verb_over_a_gated_tcp_endpoint_reads_a_piped_password`]: the
/// script writes the password in its `afkd.connect`, the only one a call dials with, and its
/// stdin is closed, so nothing could have been prompted for. The remote daemon's own log records
/// the stop, and the CLI then finds the service stopped there.
#[test]
fn a_script_stops_a_service_on_a_gated_daemon_with_the_password_it_writes() {
    let port = free_loopback_port();
    let (dir, daemon) = daemon_with(&gated_block(port), DEVELOP);
    assert!(
        wait_for_log(dir.path(), "tcp endpoint bound"),
        "the daemon never bound its TCP endpoint; log=\n{}",
        log(dir.path())
    );

    let client = client_home();
    let src = remote_script(&format!(
        "  orion := afkd.connect(\"127.0.0.1:{port}\", password=\"s3cret\")\n  say(afkd.stop(\"{SVC}\", wait=true, daemon=orion, timeout=10s))\n"
    ));
    let out = run_script(client.path(), &src);
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");
    assert_eq!(stdout, "nil\n", "stderr=\n{stderr}");
    assert!(
        !stdout.contains("Password") && !stderr.contains("Password"),
        "a written password never prompts; stderr=\n{stderr}"
    );
    assert!(logged_a_stop(dir.path()), "log=\n{}", log(dir.path()));
    let target = format!("@127.0.0.1:{port}");
    let piped = run_with_stdin(client.path(), &[&target, "stop", SVC], b"s3cret\n");
    assert_eq!(
        piped.status.code(),
        Some(0),
        "stderr=\n{}",
        String::from_utf8_lossy(&piped.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&piped.stdout).trim_end(),
        format!("{SVC}: already stopped")
    );

    drain(daemon);
}

/// The same call from a service's code, on the daemon of the first home: the service writes
/// the password in its `afkd.connect`, and the remote daemon's log records the stop.
#[test]
fn a_service_stops_a_service_on_another_daemon_with_the_password_it_writes() {
    let port = free_loopback_port();
    let (remote, remote_daemon) = daemon_with(&gated_block(port), DEVELOP);
    assert!(
        wait_for_log(remote.path(), "tcp endpoint bound"),
        "the daemon never bound its TCP endpoint; log=\n{}",
        log(remote.path())
    );

    let home = tempfile::TempDir::new().expect("tempdir");
    let result = home.path().join("result.txt");
    let caller = format!(
        "import \"afkd\"; import \"svc:manual\"\nimport \"std:fs\"\n\ncaller :: service(manual) {{\n  on_run proc(run: afkd.Run) {{\n    orion := afkd.connect(\"127.0.0.1:{port}\", password=\"s3cret\")\n    said := match afkd.stop(\"{SVC}\", wait=true, daemon=orion, timeout=10s) {{\n      Ok() => \"nil\"\n      Err(r) => \"[#{{r.service}}] #{{r.message}}\"\n    }}\n    _ = fs.write_file(\"{}\", said)\n  }}\n}}\n",
        result.display()
    );
    std::fs::create_dir_all(config_dir(home.path())).expect("mk the config dir");
    std::fs::write(daemon_afk(home.path()), caller).expect("write the config");
    let local_daemon = spawn_headless(home.path(), &[]);
    assert!(
        wait_for(&socket_path(home.path()), BUDGET),
        "the calling daemon never bound its control socket; log=\n{}",
        log(home.path())
    );
    let (code, _, err) = control(home.path(), &["run", "caller"]);
    assert_eq!(code, Some(0), "stderr=\n{err}");
    assert!(
        wait_for(&result, BUDGET),
        "the caller never wrote its result; log=\n{}",
        log(home.path())
    );
    assert_eq!(
        std::fs::read_to_string(&result).expect("read the result"),
        "nil"
    );
    assert!(logged_a_stop(remote.path()), "log=\n{}", log(remote.path()));

    drain(local_daemon);
    drain(remote_daemon);
}

/// A call that writes no password to the gated daemon is an `afkd.Daemon_Error` naming the
/// endpoint and how to write one, never a prompt and never a hang: the bounded reap proves
/// it. A wrong password is the daemon's refusal, and a port
/// nobody listens on names the endpoint too. The daemon is never handed a command.
#[test]
fn a_daemon_call_with_no_password_names_the_endpoint_and_never_prompts() {
    let port = free_loopback_port();
    let (dir, daemon) = daemon_with(&gated_block(port), DEVELOP);
    assert!(
        wait_for_log(dir.path(), "tcp endpoint bound"),
        "the daemon never bound its TCP endpoint; log=\n{}",
        log(dir.path())
    );

    let client = client_home();
    let free = free_loopback_port();
    let src = remote_script(&format!(
        "  orion := afkd.connect(\"127.0.0.1:{port}\")\n  say(afkd.stop(\"{SVC}\", wait=true, daemon=orion))\n  say(afkd.reload(daemon=orion))\n  say(afkd.stop(\"{SVC}\", wait=true, daemon=afkd.connect(\"127.0.0.1:{port}\", password=\"wrong 秘密\")))\n  say(afkd.set_capacity(\"heavy\", 1, daemon=afkd.connect(\"127.0.0.1:{free}\")))\n"
    ));
    let started = std::time::Instant::now();
    let out = run_script(client.path(), &src);
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");
    let endpoint = format!("127.0.0.1:{port}");
    let challenged = format!(
        "the daemon at {endpoint} requires a password - write one in afkd.connect(…, password=…)"
    );
    assert_eq!(
        stdout.lines().collect::<Vec<_>>(),
        [
            format!("[{SVC}] afkd.stop: {challenged}"),
            format!("[] afkd.reload: {challenged}"),
            format!(
                "[{SVC}] afkd.stop: the daemon at {endpoint} refused the connection: \
                 authentication failed"
            ),
            format!(
                "[] afkd.set_capacity: no afkd daemon reachable at 127.0.0.1:{free} - does the \
                 daemon's config set `daemon {{ listen }}`?"
            ),
        ],
        "stderr=\n{stderr}"
    );
    assert!(
        started.elapsed() < BUDGET,
        "the calls returned within their bound"
    );
    assert!(
        !stdout.contains("Password") && !stderr.contains("Password"),
        "a call never prompts; stderr=\n{stderr}"
    );
    assert!(
        !stdout.contains("wrong 秘密") && !stderr.contains("wrong 秘密"),
        "the password shows nowhere; stdout=\n{stdout}"
    );
    assert!(
        !log(dir.path()).contains("control from client"),
        "log=\n{}",
        log(dir.path())
    );

    drain(daemon);
}

// --- The sixth verb: `afk reload` (ADR-0079 §2c) --------------------------------------

/// One reload, asked over both transports, must read the same either side of the
/// wire — so the two `(code, stdout, stderr)` triples are compared to **each other** rather
/// than to two hand-written strings, and only then is the shared text pinned.
///
/// The remote half runs from a *second* home with the password piped on its stdin, the
/// two-home TCP pattern above: the client's own state directory holds no daemon at all, so a
/// `reload` that quietly fell back to the local socket would have nothing to reach. The remote
/// stderr is the local one behind the prompt's one `Password: ` line, so that line is checked
/// and stripped before the two are compared. Both invocations
/// reload the **unchanged** config, the no-change case: nothing is wrong, so it is
/// exit 0 and the line is still `Config reloaded · no changes`.
///
/// "It reached the daemon" is read off the daemon's own transcript (ADR-0065), which records
/// each control **before** it acts — never off the client's word.
#[test]
fn reload_reads_the_same_either_side_of_the_wire() {
    let port = free_loopback_port();
    let (dir, daemon) = daemon_with(&gated_block(port), DEVELOP);
    assert!(
        wait_for_log(dir.path(), "tcp endpoint bound"),
        "the daemon never bound its TCP endpoint; log=\n{}",
        log(dir.path())
    );

    let client = client_home();
    let target = format!("@127.0.0.1:{port}");
    let local = control(dir.path(), &["reload"]);
    let piped = run_with_stdin(client.path(), &[&target, "reload"], b"s3cret\n");
    let remote_err = String::from_utf8_lossy(&piped.stderr);
    let remote_err = remote_err
        .strip_prefix("Password: \n")
        .unwrap_or_else(|| panic!("the remote reload prompts first; stderr=\n{remote_err}"));
    let remote = (
        piped.status.code(),
        String::from_utf8_lossy(&piped.stdout).trim_end().to_owned(),
        remote_err.trim_end().to_owned(),
    );

    assert_eq!(
        local, remote,
        "`afk reload` and `afk @host reload` are not the same command"
    );
    assert_eq!(
        local.0,
        Some(0),
        "a clean reload exits 0; stderr=\n{}",
        local.2
    );
    assert_eq!(
        local.1, "Config reloaded · no changes",
        "the no-change wording is the daemon's own, printed verbatim"
    );
    assert_eq!(local.2, "", "a successful reload says nothing on stderr");
    assert!(
        !local.1.contains("Password") && !local.2.contains("Password"),
        "the local socket never prompts; {local:?}"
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

/// A file of `main` that breaks a lint rule and changes nothing for it: `stray.afk`, written
/// beside the stock tree, declares the lane `stray_lane` at capacity 0, the `paused-queue`
/// finding of `afk lint` (reference §16.4).
const STRAY: &str = "stray.afk";

/// Plants [`STRAY`] in the config dir of `dir`.
fn plant_stray(dir: &std::path::Path) {
    write_sibling(
        dir,
        STRAY,
        "// 監視: a lane nothing runs on yet\nstray_lane :: queue { capacity 0 }\n",
    );
}

/// Splits a verb's stderr into lines, for the exactly-once assertions below.
fn stderr_lines(err: &str) -> Vec<&str> {
    err.lines().filter(|l| !l.is_empty()).collect()
}

/// A lint finding is `afk lint`'s alone: no verb prints it, and neither does the daemon's
/// load. Run from the daemon's own home, so the client reads the very tree that holds a
/// paused lane, `status`, `queue`, `runs` and `restart` each exit as they always have with no
/// `stray` line on stderr (`queue` listing the declared lane), and `reload` prints its verdict
/// with an empty stderr, on the no-change arm and on the applied one. The daemon's own stderr,
/// across its start and both reloads, holds no word of the lane being paused.
#[test]
fn a_paused_lane_prints_no_warning_on_any_verb() {
    let dir = dir_with_tree("", &[("lunchbox", DEVELOP)]);
    plant_stray(dir.path());
    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );
    assert!(
        wait_for_log(dir.path(), "loaded:"),
        "the daemon never finished loading; log=\n{}",
        log(dir.path())
    );

    for (args, want) in [
        (&["status"][..], Some(0)),
        (&["queue"][..], Some(0)),
        (&["runs", SVC][..], Some(1)),
        (&["restart", SVC][..], Some(0)),
    ] {
        let (code, out, err) = control(dir.path(), args);
        assert_eq!(code, want, "{args:?}: stdout=\n{out}\nstderr=\n{err}");
        assert!(
            !err.contains("stray"),
            "{args:?} printed the local config's finding; stderr=\n{err}"
        );
    }
    // Nothing precedes the one diagnostic `runs` prints: no run.
    let (_, _, err) = control(dir.path(), &["runs", SVC]);
    assert_eq!(
        stderr_lines(&err),
        vec![format!(
            "afk runs: no run corpus at {}",
            runs_root(dir.path()).display()
        )
        .as_str()],
        "stderr=\n{err}"
    );
    // `queue` lists the paused lane nothing runs on, since the daemon declares it, and says
    // nothing on stderr.
    let (_, out, err) = control(dir.path(), &["queue"]);
    assert_eq!(out, "stray_lane  capacity 0");
    assert!(stderr_lines(&err).is_empty(), "stderr=\n{err}");

    let (code, out, err) = control(dir.path(), &["reload"]);
    assert_eq!(code, Some(0), "stderr=\n{err}");
    assert_eq!(out, "Config reloaded · no changes");
    assert_eq!(err, "", "a no-change reload prints no warning");

    // The applied arm: an edit that adds a service reconciles and swaps the config.
    write_tree(
        dir.path(),
        "",
        &[(
            "lunchbox",
            &format!(
                "{DEVELOP}\nreview :: service(interval) {{\n  every 1h\n\n  \
                 on_run proc(run: afkd.Run) {{\n    $ true\n  }}\n}}\n"
            ),
        )],
    );
    let (code, out, err) = control(dir.path(), &["reload"]);
    assert_eq!(code, Some(0), "stderr=\n{err}");
    assert!(
        out.starts_with("Config reloaded · 1 added"),
        "stdout=\n{out}"
    );
    assert_eq!(err, "", "an applied reload prints no warning");

    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    let daemon_err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{daemon_err}");
    assert!(
        daemon_err.contains("Config reloaded · 1 added"),
        "the daemon's stderr is the one its reloads narrate on:\n{daemon_err}"
    );
    assert!(
        !daemon_err.contains("is paused") && !daemon_err.contains("warning"),
        "the daemon's loads print no warning:\n{daemon_err}"
    );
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
    let (dir, daemon) = daemon_with("", DEVELOP);
    assert!(
        wait_for_log(dir.path(), "loaded:"),
        "the daemon never finished loading; log=\n{}",
        log(dir.path())
    );

    std::fs::write(
        daemon_afk(dir.path()),
        "import \"svc:interval\"\n\nimport \"lunchbox\"\n\ndevelop :: service(interval) {\n  every 1h\n",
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
        "a failed reload says nothing on stdout — a `$(afk reload)` must capture nothing"
    );
    assert!(
        err.starts_with("Reload failed · daemon.afk:") && err.contains(": error: "),
        "the loader's own diagnostic reaches the operator; stderr=\n{err}"
    );
    assert!(
        err.ends_with(" · previous config still active"),
        "the line says which config is running; stderr=\n{err}"
    );
    // Last-good really is still active: the daemon it left behind drains cleanly.
    drain(daemon);
}

/// A stopped service that one reload drops and a later reload adds back with a changed step
/// arms that step as the reload adds it back, with no `start` from anyone. The drop leaves the
/// supervisor's parked entry behind, so the re-add has to replace its recipe: the old step's
/// marker never comes back, and the new step's comes on every beat.
#[test]
fn a_service_a_reload_drops_and_adds_back_runs_its_new_step() {
    let (dir, daemon) = daemon_with("", &format!("{DEVELOP}\n{}", ticker("tick.marker")));
    let (old_step, new_step) = (
        dir.path().join("tick.marker"),
        dir.path().join("tock.marker"),
    );
    assert!(
        wait_for(&old_step, BUDGET),
        "the first step never ran; log=\n{}",
        log(dir.path())
    );

    let (code, out, err) = control(dir.path(), &["stop", "lunchbox.ticker"]);
    assert_eq!(code, Some(0), "the stop exits 0; stderr=\n{err}");
    assert_eq!(out, "lunchbox.ticker: stopped");
    // The stop settled on the joined thread, so no run is left that could touch it again.
    std::fs::remove_file(&old_step).expect("remove the first step's marker");

    write_tree(dir.path(), "", &[("lunchbox", DEVELOP)]);
    let (code, out, err) = control(dir.path(), &["reload"]);
    assert_eq!(code, Some(0), "the dropping reload exits 0; stderr=\n{err}");
    assert!(
        out.starts_with("Config reloaded · 1 removed"),
        "the reload drops the stopped service; stdout=\n{out}"
    );

    write_tree(
        dir.path(),
        "",
        &[("lunchbox", &format!("{DEVELOP}\n{}", ticker("tock.marker")))],
    );
    let (code, out, err) = control(dir.path(), &["reload"]);
    assert_eq!(
        code,
        Some(0),
        "the re-adding reload exits 0; stderr=\n{err}"
    );
    assert!(
        out.starts_with("Config reloaded · 1 added"),
        "the reload adds the service back; stdout=\n{out}"
    );

    // The reload armed it as it added it back: two beats of the new step, so the old one had
    // a beat of its own to show up in.
    for beat in 1..=2 {
        assert!(
            wait_for(&new_step, BUDGET),
            "beat {beat} of the new step never ran; log=\n{}",
            log(dir.path())
        );
        std::fs::remove_file(&new_step).expect("remove the new step's marker");
    }
    assert!(
        !old_step.exists(),
        "the re-added service ran the step it had before the drop"
    );

    drain(daemon);
}

/// A `holder` service for the `lunchbox` package whose run touches `started.marker` and holds
/// until `release.marker` exists, on a 100ms beat, so a re-arm shows as a fresh
/// `started.marker` within a second of the release.
const HOLDER: &str = r#"
holder :: service(interval) {
  every 100ms

  on_run proc(run: afkd.Run) {
    _ = sh("touch started.marker; while [ ! -f release.marker ]; do sleep 0.05; done")
  }
}
"#;

/// A restart of an orphan is the stop `s` is: a reload removes `holder` while its run holds,
/// and `afk restart` on the orphan drains it rather than re-arming it. While its run holds,
/// `afk status` still lists it; once the run ends it is dropped, never armed again, and gone
/// from `afk status` and from the attach snapshot every client reads, so a second restart
/// finds no such service.
#[test]
fn restarting_an_orphan_stops_it_and_never_arms_it_again() {
    const HELD: &str = "lunchbox.holder";
    let (dir, daemon) = daemon_with("", &format!("{DEVELOP}{HOLDER}"));
    let (started, release) = (
        dir.path().join("started.marker"),
        dir.path().join("release.marker"),
    );
    assert!(
        wait_for_log(dir.path(), &format!("service {HELD}: armed")) && wait_for(&started, BUDGET),
        "the held run never started; log=\n{}",
        log(dir.path())
    );
    let (code, out, err) = control(dir.path(), &["status"]);
    assert_eq!(code, Some(0), "stderr=\n{err}");
    assert!(
        out.contains(HELD),
        "status lists the service; stdout=\n{out}"
    );

    write_tree(dir.path(), "", &[("lunchbox", DEVELOP)]);
    let (code, out, err) = control(dir.path(), &["reload"]);
    assert_eq!(code, Some(0), "the reload exits 0; stderr=\n{err}");
    assert!(
        out.starts_with("Config reloaded · 1 orphaned"),
        "the reload leaves the held run an orphan; stdout=\n{out}"
    );
    assert!(
        wait_for_log(
            dir.path(),
            &format!("service `{HELD}` removed from config; leaving its running instance")
        ),
        "the reload never reported the orphan; log=\n{}",
        log(dir.path())
    );
    let (code, out, err) = control(dir.path(), &["status"]);
    assert_eq!(code, Some(0), "stderr=\n{err}");
    assert!(
        out.contains(HELD),
        "status still lists the running orphan; stdout=\n{out}"
    );

    let (code, out, err) = control_with_env(
        dir.path(),
        &["restart", HELD],
        &[("AFKD_CONTROL_SETTLE_MS", "300")],
    );
    assert_eq!(code, Some(0), "the drain was accepted; stderr=\n{err}");
    assert_eq!(out, format!("{HELD}: draining a run in flight"));

    std::fs::remove_file(&started).expect("remove the held run's marker");
    std::fs::write(&release, "").expect("release the held run");
    assert!(
        wait_for_log(
            dir.path(),
            &format!("service {HELD}: dropped (orphan stopped)")
        ),
        "the stopped orphan was never dropped; log=\n{}",
        log(dir.path())
    );
    // The drop is logged only after its row is gone, so this read needs no wait.
    let (code, out, err) = control(dir.path(), &["status"]);
    assert_eq!(code, Some(0), "stderr=\n{err}");
    assert!(
        !out.contains(HELD) && out.contains(SVC),
        "status drops the orphan alone; stdout=\n{out}"
    );

    // Ten beats, any one of which a re-armed service would run on.
    std::thread::sleep(Duration::from_secs(1));
    assert!(
        !started.exists(),
        "the orphan ran again after its restart; log=\n{}",
        log(dir.path())
    );
    assert_eq!(
        log(dir.path())
            .matches(&format!("service {HELD}: armed"))
            .count(),
        1,
        "the orphan was armed again; log=\n{}",
        log(dir.path())
    );
    let (code, _, err) = control(dir.path(), &["restart", HELD]);
    assert_eq!(
        code,
        Some(1),
        "the dropped orphan is no service; stderr=\n{err}"
    );
    assert!(
        err.contains(&format!("no service named {HELD}")),
        "stderr=\n{err}"
    );

    drain(daemon);
}
