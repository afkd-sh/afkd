//! End-to-end **`afk status`** tests (ADR-0059, ADR-0079 §2b): the report driven as a real
//! process against a real daemon, over the local snapshot file and over a real TCP bind.
//!
//! The sibling of `e2e_control.rs` — same two-home prologue, same `daemon_with` /
//! `free_loopback_port` / `wait_for_log` barriers, no PTY: `status` has no terminal, so the
//! observables are the process's own stdout/stderr and its exit code.
//!
//! ## Why the fixture runs exactly once, then stops
//!
//! The remote report's `runs` count must not move between the barrier and the assertion, and a
//! repeating trigger cannot give that: `runs` increments on *every completed run*, and the
//! guarded-`on_run` idiom (`match sh("test ! -f …marker") { Ok(_) => … }`) only makes the run's
//! **work** one-shot, not the count. Between the barrier clearing and the daemon serving the
//! document there is an `afkd` spawn, a config load, a TCP connect, the handshake and the whole
//! backfill burst — hundreds of milliseconds, several more runs on a short interval. So the fixture
//! arms an `every 1h` interval (which settles idle and never runs on its own) and is run **once**
//! by `afk run`; the next run is an hour out, which freezes `runs 1`, `fail 0` and the `run …`
//! figure across the read.

use std::time::Duration;

use crate::common::*;

/// A generous bounded budget for every on-disk / process wait, matching `e2e_control.rs`: a
/// never-satisfied predicate fails loudly well before the test binary's own timeout.
const BUDGET: Duration = Duration::from_secs(10);

/// The service the fixtures run — **qualified**, as the daemon really knows one, so the
/// name survives the argv, the wire and the report in one piece.
const SVC: &str = "lunchbox.develop";

/// The second service: parked, so the report has to carry a service that never ran beside
/// one that did.
const PARKED: &str = "lunchbox.parked";

/// Starts a daemon on a fresh home holding the tree `main` + `packages` ([`dir_with_tree`]), and
/// waits for its control socket.
fn daemon_with(main: &str, packages: &[(&str, &str)]) -> (tempfile::TempDir, Daemon) {
    let dir = dir_with_tree(main, packages);
    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );
    (dir, daemon)
}

/// Runs one `afkd` invocation from `dir` and returns `(exit code, stdout, stderr)`. Each
/// invocation is its own process — that *is* the surface under test.
fn afkd(dir: &std::path::Path, args: &[&str]) -> (Option<i32>, String, String) {
    let out = run_subcommand_args_with_env(dir, args, &[]);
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

/// Polls the daemon's transcript until `needle` appears, up to [`BUDGET`].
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

/// Polls the daemon's own `status.json` until `needle` appears in it, up to [`BUDGET`] — the
/// barrier that proves the *fold* landed, not merely that the run was accepted.
fn wait_for_status(dir: &std::path::Path, needle: &str) -> bool {
    let path = state_dir(dir).join("status.json");
    let deadline = std::time::Instant::now() + BUDGET;
    loop {
        if std::fs::read_to_string(&path)
            .unwrap_or_default()
            .contains(needle)
        {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A free loopback port, taken by binding `:0` and releasing it (the `e2e_top.rs` idiom).
fn free_loopback_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
    let port = listener.local_addr().expect("local_addr").port();
    drop(listener);
    port
}

/// The `lunchbox` package every fixture runs: one autostart service `develop` on an
/// hour-long interval (so it arms, settles idle and never runs by itself), and one parked
/// manual service. The 50ms sleep in `develop`'s `on_run` is load-bearing for one column —
/// `run …` only prints when the folded busy time is non-zero, and a bare `$ true` can fold a
/// 0ms run.
const LUNCHBOX: &str = r#"import "afkd"; import "svc:interval"; import "svc:manual"
develop :: service(interval) {
  every 1h

  on_run proc(run: afkd.Run) {
    $ sleep 0.05
  }
}

parked :: service(manual) {
  autostart false

  on_run proc(run: afkd.Run) {
    $ true
  }
}
"#;

/// The entry's `daemon { }` block binding the TCP endpoint on `port` behind `password`
/// (`nil` or a quoted secret).
fn daemon_block(port: u16, password: &str) -> String {
    format!("daemon {{\n  listen   \"127.0.0.1:{port}\"\n  password {password}\n}}\n")
}

/// The one-run fixture: [`LUNCHBOX`] behind a TCP endpoint. The literal `password nil` is
/// the endpoint's explicit auth opt-out (ADR-0060 §6): without it a TCP `listen` is
/// fail-closed and never binds at all.
fn one_run_daemon(port: u16) -> (tempfile::TempDir, Daemon) {
    daemon_with(&daemon_block(port, "nil"), &[("lunchbox", LUNCHBOX)])
}

/// Brings the one-run fixture to its quiesced state: armed, ran exactly once, folded. The
/// prologue of the report case below.
fn run_service_once(dir: &std::path::Path) {
    assert!(
        wait_for_log(dir, "tcp endpoint bound"),
        "the daemon never bound its TCP endpoint; log=\n{}",
        log(dir)
    );
    assert!(
        wait_for_log(dir, &format!("service {SVC}: armed")),
        "the service never armed; log=\n{}",
        log(dir)
    );

    // The control verb that landed in `807bd77`, over the local socket: a run at a
    // parked-armed service is admitted at once. Its exit 0 is asserted, so a *declined* run
    // fails here rather than silently leaving `runs 0` for the report to trip over.
    let (code, out, err) = afkd(dir, &["run", SVC]);
    assert_eq!(code, Some(0), "the run was declined; stdout={out}\n{err}");
    assert!(
        wait_for_status(dir, r#""runs": 1"#),
        "the run never folded into the snapshot; status.json=\n{}",
        std::fs::read_to_string(state_dir(dir).join("status.json")).unwrap_or_default()
    );
}

/// Drains the daemon and asserts it exited cleanly — the teardown every case ends with.
fn drain(daemon: Daemon) {
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly after the status reads; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

// --- a remote report off a real TCP bind -----------------------------------------------

/// The whole feature in one invocation: `afk @127.0.0.1:<port> status`, run from a
/// **second** home (so nothing it prints can have come off a local file), exits 0 and prints
/// the daemon's own report — the endpoint and the daemon's real pid in the header, one line
/// per configured service, and the same columns the local report carries, including a
/// `runs`/`fail` pair a run actually incremented.
#[test]
fn a_remote_status_reports_the_daemons_own_document() {
    let port = free_loopback_port();
    let (dir, daemon) = one_run_daemon(port);
    run_service_once(dir.path());

    // A second home: no config beyond a placeholder service, no daemon, no status.json — so
    // every figure below can only have crossed the wire.
    let client = client_home();
    let endpoint = format!("127.0.0.1:{port}");
    let (code, out, err) = afkd(client.path(), &[&format!("@{endpoint}"), "status"]);
    assert_eq!(code, Some(0), "a reachable daemon exits 0; stderr=\n{err}");

    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 3, "one header + two services; stdout=\n{out}");
    // The header names the endpoint, the daemon's real child pid, an uptime, and the
    // run-wide usage clause a local report also carries.
    let header = lines[0];
    assert!(
        header.starts_with(&format!(
            "afkd@{endpoint}: running (pid {}, up ",
            daemon.id()
        )),
        "the header must name the endpoint and the daemon's own pid: {header:?}"
    );
    assert!(
        header.contains(" tok · $"),
        "the header lost its usage clause: {header:?}"
    );

    // The run service: every column the local report prints, by name — with a `runs`
    // count the run above actually moved, not a floor.
    let ran = lines
        .iter()
        .find(|l| l.contains(SVC))
        .unwrap_or_else(|| panic!("the service that ran is missing; stdout=\n{out}"));
    assert!(ran.contains("idle"), "{ran:?}");
    assert!(
        ran.contains("runs 1") && ran.contains("fail 0"),
        "the counters must be the daemon's own, exact: {ran:?}"
    );
    assert!(ran.contains("run "), "the run-time column: {ran:?}");
    assert!(
        ran.contains("last ok "),
        "the last-run outcome and age: {ran:?}"
    );

    // …and the parked one is reported too, with the counters it truthfully has.
    let parked = lines
        .iter()
        .find(|l| l.contains(PARKED))
        .unwrap_or_else(|| panic!("the parked service is missing; stdout=\n{out}"));
    assert!(parked.contains("stopped"), "{parked:?}");
    assert!(
        parked.contains("runs 0") && parked.contains("fail 0"),
        "{parked:?}"
    );

    drain(daemon);
}

// --- a busy service's run in flight ----------------------------------------------------

/// The token after `word ` on a status line: `run` in `run 41m03s  this run 41m03s` reads
/// the first, `this run` the second.
fn duration_after<'a>(line: &'a str, word: &str) -> Option<&'a str> {
    line.split("  ")
        .find_map(|segment| segment.strip_prefix(word)?.strip_prefix(' '))
}

/// A busy service's line follows its total with how long its run in flight has gone, and the
/// figure goes once the run ends. The run wedges on a FIFO, so it is genuinely in flight when
/// the report is read. A first run's total is that run alone, and both figures are rendered off
/// one `now`, so the two agree exactly.
#[test]
fn a_busy_service_reports_its_run_in_flight_and_drops_it_once_idle() {
    use std::os::unix::ffi::OsStrExt;

    let home = tempfile::TempDir::new().expect("tempdir");
    let fifo = home.path().join("wedge.fifo");
    let cpath = std::ffi::CString::new(fifo.as_os_str().as_bytes()).expect("fifo path");
    assert_eq!(
        // SAFETY: `cpath` is a NUL-terminated `CString` that lives across the call, and
        // `mkfifo` only reads it.
        unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) },
        0,
        "mkfifo failed"
    );
    let package = format!(
        "import \"afkd\"; import \"svc:manual\"\ndevelop :: service(manual) {{\n  on_run \
         proc(run: afkd.Run) {{\n    $ cat {}\n  }}\n}}\n",
        fifo.display()
    );
    let (dir, daemon) = daemon_with("", &[("lunchbox", &package)]);
    let dir = dir.path();
    assert!(
        wait_for_log(dir, &format!("service {SVC}: armed")),
        "the service never armed; log=\n{}",
        log(dir)
    );
    let (code, out, err) = afkd(dir, &["run", SVC]);
    assert_eq!(code, Some(0), "the run was declined; stdout={out}\n{err}");
    assert!(
        wait_for_status(dir, r#""state": "busy""#),
        "the run never went busy; status.json=\n{}",
        std::fs::read_to_string(state_dir(dir).join("status.json")).unwrap_or_default()
    );

    let (code, out, err) = afkd(dir, &["status"]);
    assert_eq!(code, Some(0), "a running daemon exits 0; stderr=\n{err}");
    let busy = out
        .lines()
        .find(|l| l.contains(SVC))
        .unwrap_or_else(|| panic!("the service line is missing; stdout=\n{out}"));
    assert!(busy.contains("busy"), "{busy:?}");
    let total = duration_after(busy, "run").unwrap_or_else(|| panic!("no total: {busy:?}"));
    let current =
        duration_after(busy, "this run").unwrap_or_else(|| panic!("no run in flight: {busy:?}"));
    assert_eq!(total, current, "a first run is the whole total: {busy:?}");

    drop(
        std::fs::OpenOptions::new()
            .write(true)
            .open(&fifo)
            .expect("open the FIFO write end to release the wedge"),
    );
    assert!(
        wait_for_status(dir, r#""runs": 1"#),
        "the run never folded into the snapshot; status.json=\n{}",
        std::fs::read_to_string(state_dir(dir).join("status.json")).unwrap_or_default()
    );
    let (code, out, err) = afkd(dir, &["status"]);
    assert_eq!(code, Some(0), "a running daemon exits 0; stderr=\n{err}");
    let idle = out
        .lines()
        .find(|l| l.contains(SVC))
        .unwrap_or_else(|| panic!("the service line is missing; stdout=\n{out}"));
    assert!(idle.contains("idle"), "{idle:?}");
    assert!(duration_after(idle, "run").is_some(), "{idle:?}");
    assert!(
        !idle.contains("this run"),
        "an idle line kept a run in flight: {idle:?}"
    );

    drain(daemon);
}

// --- a lifecycle call on a name the daemon has no service by ---------------------------

/// A run's four lifecycle calls on a computed name the daemon has no service by. Each returns
/// `nil` once, guarded by a marker so later runs return at once, and each waits, so its
/// verdict is in before the run writes its line.
const PROBER: &str = r##"import "afkd"; import "svc:interval"; import "std:bool"; import "std:fs"

prober :: service(interval) {
  every 200ms

  on_run proc(run: afkd.Run) {
    if fs.is_file("probed") {
      return
    }
    _ = fs.write_file("probed", "1")
    who := "nosuch"
    _ = fs.append_file("probe.log", "stop: #{bool.to_str(worked(afkd.stop("#{who}", wait=true)))}\n")
    _ = fs.append_file("probe.log", "start: #{bool.to_str(worked(afkd.start("#{who}", wait=true)))}\n")
    _ = fs.append_file("probe.log", "restart: #{bool.to_str(worked(afkd.restart("#{who}", wait=true)))}\n")
    _ = fs.append_file("probe.log", "run: #{bool.to_str(worked(afkd.run("#{who}", wait=true)))}\n")
  }
}

// Whether a daemon call worked.
worked :: proc(r: result[nil, afkd.Daemon_Error]) -> bool {
  match r {
    Ok() => true
    Err(_) => false
  }
}
"##;

/// `prober`'s `runs` in the daemon's `status.json`, or 0 while it has none.
fn prober_runs(dir: &std::path::Path) -> u64 {
    let text = std::fs::read_to_string(state_dir(dir).join("status.json")).unwrap_or_default();
    let Ok(status) = serde_json::from_str::<serde_json::Value>(&text) else {
        return 0;
    };
    status["services"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|s| s["name"] == "prober")
        .and_then(|s| s["runs"].as_u64())
        .unwrap_or(0)
}

/// `afkd.stop`, `start`, `restart` and `run` of a name the daemon has no service by are a
/// no-op returning `nil`: the daemon logs no state for the name, and neither `afk status`
/// nor `status.json` grows a row for it.
#[test]
fn a_runs_lifecycle_calls_on_a_name_the_daemon_has_no_service_by_add_no_row() {
    let dir = dir_with_config(PROBER);
    let daemon = spawn_headless(dir.path(), &[]);
    let dir = dir.path();
    let probe = dir.join("probe.log");
    let deadline = std::time::Instant::now() + BUDGET;
    let lines = loop {
        let body = std::fs::read_to_string(&probe).unwrap_or_default();
        let lines: Vec<String> = body.lines().map(str::to_owned).collect();
        if lines.len() >= 4 || std::time::Instant::now() >= deadline {
            break lines;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(
        lines,
        ["stop: true", "start: true", "restart: true", "run: true"],
        "each call returns nil; log=\n{}",
        log(dir)
    );

    // A second run has folded after the first one's calls, and a stop's report comes before
    // its answer, so anything the calls reported is in the snapshot by now.
    let deadline = std::time::Instant::now() + BUDGET;
    while prober_runs(dir) < 2 {
        assert!(
            std::time::Instant::now() < deadline,
            "prober never ran twice; status.json=\n{}",
            std::fs::read_to_string(state_dir(dir).join("status.json")).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let (code, out, err) = afkd(dir, &["status"]);
    assert_eq!(code, Some(0), "a running daemon exits 0; stderr=\n{err}");
    let rows: Vec<&str> = out.lines().skip(1).collect();
    assert_eq!(rows.len(), 1, "one header + prober alone; stdout=\n{out}");
    assert!(rows[0].contains("prober"), "{out}");
    assert!(!out.contains("nosuch"), "{out}");

    let status: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(state_dir(dir).join("status.json")).unwrap())
            .unwrap();
    let names: Vec<&str> = status["services"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["name"].as_str())
        .collect();
    assert_eq!(names, ["prober"], "{status}");

    let transcript = log(dir);
    assert!(
        transcript.contains("service prober: armed"),
        "the positive control: {transcript}"
    );
    assert!(
        !transcript.contains("service nosuch"),
        "the daemon logged a state for a name it has no service by: {transcript}"
    );

    drain(daemon);
}

// --- an orphan's stop drops its row --------------------------------------------------

/// [`LUNCHBOX`] without `develop`: the package a reload swaps in to orphan it.
const PARKED_ONLY: &str = r#"import "afkd"; import "svc:manual"
parked :: service(manual) {
  autostart false

  on_run proc(run: afkd.Run) {
    $ true
  }
}
"#;

/// A service a reload removed while it was armed stays listed while it runs, and leaves both
/// `afk status` and `status.json` once a stop drops it, as it leaves top: the drop is logged
/// only after its row is gone, so the reads straight after the log line need no wait.
#[test]
fn a_stopped_orphan_leaves_status_once_it_is_dropped() {
    let (dir, daemon) = daemon_with("", &[("lunchbox", LUNCHBOX)]);
    let dir = dir.path();
    assert!(
        wait_for_log(dir, &format!("service {SVC}: armed")),
        "the service never armed; log=\n{}",
        log(dir)
    );

    write_tree(dir, "", &[("lunchbox", PARKED_ONLY)]);
    let (code, out, err) = afkd(dir, &["reload"]);
    assert_eq!(code, Some(0), "the reload was refused; stdout={out}\n{err}");
    assert!(
        wait_for_log(
            dir,
            &format!("service `{SVC}` removed from config; leaving its running instance")
        ),
        "the reload never orphaned the service; log=\n{}",
        log(dir)
    );
    let (code, out, err) = afkd(dir, &["status"]);
    assert_eq!(code, Some(0), "a running daemon exits 0; stderr=\n{err}");
    assert!(
        out.lines().any(|l| l.contains(SVC)),
        "a running orphan is still listed; stdout=\n{out}"
    );

    let (code, out, err) = afkd(dir, &["stop", SVC]);
    assert_eq!(code, Some(0), "the stop was refused; stdout={out}\n{err}");
    assert!(
        wait_for_log(dir, &format!("service {SVC}: dropped (orphan stopped)")),
        "the stopped orphan was never dropped; log=\n{}",
        log(dir)
    );

    let text = std::fs::read_to_string(state_dir(dir).join("status.json")).expect("status.json");
    let status: serde_json::Value = serde_json::from_str(&text).expect("status json");
    let names: Vec<&str> = status["services"]
        .as_array()
        .expect("a services list")
        .iter()
        .filter_map(|s| s["name"].as_str())
        .collect();
    assert_eq!(names, [PARKED], "{status}");
    let (code, out, err) = afkd(dir, &["status"]);
    assert_eq!(code, Some(0), "a running daemon exits 0; stderr=\n{err}");
    assert!(
        !out.contains(SVC),
        "the dropped orphan is still listed; stdout=\n{out}"
    );
    assert!(
        out.lines().any(|l| l.contains(PARKED)),
        "the configured service is still listed; stdout=\n{out}"
    );

    drain(daemon);
}
