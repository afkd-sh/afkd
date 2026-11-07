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
//! `CONTROL_ACK_WAIT`). The abandon case deliberately outruns the settle one — a `stop` onto
//! a drain that cannot finish — so it shortens it with `AFKD_CONTROL_SETTLE_MS` on the child
//! rather than paying 30 seconds of wall clock. That is the `AFKD_FAKE_NOW` idiom: a
//! test-only knob, set on the child only, so a parallel test cannot race the axis.

use std::time::Duration;

use common::*;

mod common;

/// A generous bounded budget for every on-disk / process wait, matching `e2e_top.rs`: a
/// never-satisfied predicate fails loudly well before the test binary's own timeout.
const BUDGET: Duration = Duration::from_secs(10);

/// The service every fixture names — **qualified**, as the daemon really knows one, so the
/// name survives the argv, the wire and the daemon log in one piece. It is `develop` in the
/// `lunchbox` package, which every fixture below writes.
const SVC: &str = "lunchbox.develop";

/// The stock `lunchbox` package: `develop` on an hour-long interval, so it arms, settles idle
/// and never runs inside a test.
const DEVELOP: &str = r#"import "afkd"; import "service:interval"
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
const WEDGED_THEN_MORE: &str = r#"import "afkd"; import "service:interval"
develop :: service(interval) {
  every 100ms

  on_run proc(run: afkd.Run) {
    if sh("test ! -f started.marker").error == nil {
      r := sh("touch started.marker; sleep 30")
      $ touch after.marker
    }
  }
}
"#;

/// The entry's `daemon { }` block binding a TCP endpoint on `port` behind `password "s3cret"`.
fn gated_block(port: u16) -> String {
    format!("daemon {{\n  listen   \"127.0.0.1:{port}\"\n  password \"s3cret\"\n}}\n")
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
///
/// Both legs, so the failure is not a permanently-red artefact: the `on_start`'s precondition
/// is then created and the same command exits 0.
#[test]
fn control_start_of_a_faulting_init_exits_one_with_the_fault_text() {
    let (dir, daemon) = daemon_with(
        "",
        r#"import "afkd"; import "service:interval"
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

/// A plain `stop` drains: the run in flight runs on to its end. `afkd stop --abandon` is the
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

// --- no daemon reachable --------------------------------------------------------------

/// With nothing listening, **every** verb refuses with the same line `afkd top` prints —
/// the same `AttachError::unreachable`, naming the resolved socket path and how to start a
/// daemon. Swept over all five so a verb cannot quietly grow its own wording.
#[test]
fn every_control_verb_with_no_daemon_exits_one_with_the_pointer() {
    let dir = dir_with_tree("", &[("lunchbox", DEVELOP)]);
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

// --- a password-gated TCP endpoint ----------------------------------------------------

/// A free loopback port, taken by binding `:0` and releasing it (the `e2e_top.rs` idiom).
fn free_loopback_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
    let port = listener.local_addr().expect("local_addr").port();
    drop(listener);
    port
}

/// The two-home TCP pattern: a daemon behind a password-gated `listen` endpoint, and a client
/// run from a **second** home whose `top.afkd` carries only `password` — so the password
/// can only have come from config, and the client's own state directory holds no daemon at
/// all. The verb succeeds over TCP and never prompts.
#[test]
fn control_over_a_gated_tcp_endpoint_uses_the_stored_password() {
    let port = free_loopback_port();
    let (dir, daemon) = daemon_with(&gated_block(port), DEVELOP);
    assert!(
        wait_for_log(dir.path(), "tcp endpoint bound"),
        "the daemon never bound its TCP endpoint; log=\n{}",
        log(dir.path())
    );

    let client = client_home(Some("s3cret"));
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
    let (dir, daemon) = daemon_with(&gated_block(port), DEVELOP);
    assert!(
        wait_for_log(dir.path(), "tcp endpoint bound"),
        "the daemon never bound its TCP endpoint; log=\n{}",
        log(dir.path())
    );

    // A client home with no `top.afkd` password at all, and stdin on /dev/null.
    let client = client_home(None);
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
        // The key hint is production text, still spelled the v1 way.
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

// --- A daemon call on another machine's daemon (lang-v2 §14.3, §14.4) -------------------

/// `say`, which prints a daemon call's error as `[service] message`, or `nil`, and the `main`
/// of a script whose body is `body`.
fn remote_script(body: &str) -> String {
    format!(
        "import \"afkd\"\n\nsay :: proc(err: afkd.Daemon_Error?) {{\n  if err != nil {{\n    $ echo [#{{err.service}}] #{{err.message}}\n  }} else {{\n    $ echo nil\n  }}\n}}\n\nmain :: proc() {{\n{body}}}\n"
    )
}

/// Runs the script `src` by hand from `home`, as `afkd FILE`, with stdin on /dev/null and
/// bounded by [`BUDGET`]: a call that prompted or hung is killed and fails the case.
fn run_script(home: &std::path::Path, src: &str) -> std::process::Output {
    let script = home.join("work").join("remote.afkd");
    std::fs::create_dir_all(script.parent().expect("has a parent")).expect("mk the work dir");
    std::fs::write(&script, src).expect("write the script");
    let mut cmd = std::process::Command::new(bin_path());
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
/// two-home TCP pattern of [`control_over_a_gated_tcp_endpoint_uses_the_stored_password`]:
/// the script writes no password, so the one it sent can only be its home's `top.afkd`'s. The
/// remote daemon's own log records the stop, and the CLI then finds the service stopped there.
#[test]
fn a_script_stops_a_service_on_a_gated_daemon_with_the_stored_password() {
    let port = free_loopback_port();
    let (dir, daemon) = daemon_with(&gated_block(port), DEVELOP);
    assert!(
        wait_for_log(dir.path(), "tcp endpoint bound"),
        "the daemon never bound its TCP endpoint; log=\n{}",
        log(dir.path())
    );

    let client = client_home(Some("s3cret"));
    let src = remote_script(&format!(
        "  orion := afkd.connect(\"127.0.0.1:{port}\")\n  say(afkd.stop(\"{SVC}\", ~daemon=orion, ~timeout=10s))\n"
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
        "a stored password never prompts; stderr=\n{stderr}"
    );
    assert!(logged_a_stop(dir.path()), "log=\n{}", log(dir.path()));
    let target = format!("@127.0.0.1:{port}");
    let (code, out, err) = control(client.path(), &[&target, "stop", SVC]);
    assert_eq!(code, Some(0), "stderr=\n{err}");
    assert_eq!(out, format!("{SVC}: already stopped"));

    drain(daemon);
}

/// The same call from a service's code, on the daemon of the first home: that daemon reads
/// the password from its own home's `top.afkd` when the call runs, and the remote daemon's
/// log records the stop.
#[test]
fn a_service_stops_a_service_on_another_daemon_with_the_stored_password() {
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
        "import \"afkd\"; import \"service:manual\"\nimport \"std:fs\"\n\ncaller :: service(manual) {{\n  on_run proc(run: afkd.Run) {{\n    orion := afkd.connect(\"127.0.0.1:{port}\")\n    r := afkd.stop(\"{SVC}\", ~daemon=orion, ~timeout=10s)\n    said := \"nil\"\n    if r != nil {{\n      said = \"[#{{r.service}}] #{{r.message}}\"\n    }}\n    _ = fs.write_file(\"{}\", said)\n  }}\n}}\n",
        result.display()
    );
    std::fs::create_dir_all(config_dir(home.path())).expect("mk the config dir");
    std::fs::write(daemon_afkd(home.path()), caller).expect("write the config");
    write_sibling(home.path(), "top.afkd", "password \"s3cret\"\n");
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

/// From a home with no `top.afkd`, a call to the gated daemon is an `afkd.Daemon_Error`
/// naming the endpoint and the file to set its `password` in, never a prompt and never a
/// hang: the bounded reap proves it. A wrong password is the daemon's refusal, and a port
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

    let client = client_home(None);
    let free = free_loopback_port();
    let src = remote_script(&format!(
        "  orion := afkd.connect(\"127.0.0.1:{port}\")\n  say(afkd.stop(\"{SVC}\", ~daemon=orion))\n  say(afkd.reload(~daemon=orion))\n  say(afkd.stop(\"{SVC}\", ~daemon=afkd.connect(\"127.0.0.1:{port}\", ~password=\"wrong 秘密\")))\n  say(afkd.set_capacity(\"heavy\", 1, ~daemon=afkd.connect(\"127.0.0.1:{free}\")))\n"
    ));
    let started = std::time::Instant::now();
    let out = run_script(client.path(), &src);
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");
    let top = config_dir(client.path()).join("top.afkd");
    let endpoint = format!("127.0.0.1:{port}");
    let challenged = format!(
        "the daemon at {endpoint} requires a password - set `password` in {}",
        top.display()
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

// --- The sixth verb: `afkd reload` (ADR-0079 §2a amendment) ----------------------------

/// One reload, asked over both transports, must read the same either side of the
/// wire — so the two `(code, stdout, stderr)` triples are compared to **each other** rather
/// than to two hand-written strings, and only then is the shared text pinned.
///
/// The remote half runs from a *second* home carrying only a `top.afkd` password, the two-home
/// TCP pattern above: the client's own state directory holds no daemon at all, so a `reload`
/// that quietly fell back to the local socket would have nothing to reach. Both invocations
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

    let client = client_home(Some("s3cret"));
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
        local.1, "Config reloaded · no changes",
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

/// A file of `main` that loads with a **warning** and changes nothing for it: `stray.afkd`,
/// written beside the stock tree, declares the lane `stray_lane` at capacity 0, which warns
/// that the lane is paused (lang-v2 §18.3). Its `daemon.afkd`-relative path is where the
/// warning lands.
const STRAY: &str = "stray.afkd";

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

/// The config's warnings belong to the config commands and the run, not to every verb that
/// reads the config dir for its `top.afkd` defaults. Run from the daemon's own home — so the
/// client reads the very tree that warns — `status`, `queue`, `runs` and `restart` each exit
/// as they always have with no `stray` line on stderr (`queue` listing the declared lane the
/// warning is about), while `reload` prints the warning exactly once, on stderr, ahead of its
/// unchanged verdict line on stdout.
#[test]
fn client_verbs_leave_the_local_configs_warnings_to_the_config_commands() {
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
            "{args:?} printed the local config's warning; stderr=\n{err}"
        );
    }
    // Nothing precedes the one diagnostic `runs` prints: no run.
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
    // `queue` lists the paused lane nothing runs on, since the daemon declares it, and says
    // nothing on stderr.
    let (_, out, err) = control(dir.path(), &["queue"]);
    assert_eq!(out, "stray_lane  capacity 0");
    assert!(stderr_lines(&err).is_empty(), "stderr=\n{err}");

    let (code, out, err) = control(dir.path(), &["reload"]);
    assert_eq!(
        code,
        Some(0),
        "a warned reload still applies; stderr=\n{err}"
    );
    assert_eq!(
        out, "Config reloaded · no changes",
        "stdout is the verdict alone"
    );
    let lines = stderr_lines(&err);
    assert_eq!(
        lines.len(),
        1,
        "the warning prints exactly once; stderr=\n{err}"
    );
    assert!(
        lines[0].contains("queue \"stray_lane\" is paused")
            && lines[0].starts_with(&format!("{STRAY}:")),
        "the warning names the tree's own file; stderr=\n{err}"
    );

    // The applied arm carries them too: an edit that adds a service reconciles and swaps the
    // config, and its verdict comes out beside the same one warning.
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
    let lines = stderr_lines(&err);
    assert_eq!(
        lines.len(),
        1,
        "the warning prints exactly once; stderr=\n{err}"
    );
    assert!(
        lines[0].contains("queue \"stray_lane\" is paused"),
        "stderr=\n{err}"
    );

    drain(daemon);
}

/// `afkd reload` on a terminal prints the daemon's warning as any diagnostic is printed there,
/// `warning:` bold yellow, and on a dumb terminal as the pipe above gets it.
#[test]
fn reload_colours_the_daemons_warnings_on_a_terminal() {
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

    let run = run_with_stderr_on_pty_with_env(dir.path(), &["reload"], &[("TERM", "xterm")]);
    let raw = String::from_utf8_lossy(&run.raw);
    assert_eq!(
        run.code,
        Some(0),
        "a warned reload still applies; raw={raw:?}"
    );
    assert_eq!(run.stdout.trim_end(), "Config reloaded · no changes");
    assert!(
        raw.contains("\x1b[1m\x1b[33mwarning:\x1b[0m"),
        "the warning's severity is bold yellow; raw={raw:?}"
    );
    assert!(
        run.screen.contains("queue \"stray_lane\" is paused"),
        "screen=\n{}",
        run.screen
    );

    let run = run_with_stderr_on_pty_with_env(dir.path(), &["reload"], &[("TERM", "dumb")]);
    let raw = String::from_utf8_lossy(&run.raw);
    assert_eq!(run.code, Some(0), "raw={raw:?}");
    assert!(
        !raw.contains('\x1b'),
        "a dumb terminal gets no escape; raw={raw:?}"
    );
    assert!(
        raw.contains("queue \"stray_lane\" is paused"),
        "raw={raw:?}"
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
    let (dir, daemon) = daemon_with("", DEVELOP);
    assert!(
        wait_for_log(dir.path(), "loaded:"),
        "the daemon never finished loading; log=\n{}",
        log(dir.path())
    );

    std::fs::write(
        daemon_afkd(dir.path()),
        "import \"service:interval\"\n\nimport \"lunchbox\"\n\ndevelop :: service(interval) {\n  every 1h\n",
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
        err.starts_with("Reload failed · daemon.afkd:") && err.contains(": error: "),
        "the loader's own diagnostic reaches the operator; stderr=\n{err}"
    );
    assert!(
        err.ends_with(" · previous config still active"),
        "the line says which config is running; stderr=\n{err}"
    );
    // Last-good really is still active: the daemon it left behind drains cleanly.
    drain(daemon);
}
