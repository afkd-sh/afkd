//! End-to-end **`afkd status`** tests (ADR-0059, ADR-0079 §2b): the report driven as a real
//! process against a real daemon, over the local snapshot file and over a real TCP bind.
//!
//! The sibling of `e2e_control.rs` — same two-home prologue, same `daemon_with` /
//! `free_loopback_port` / `wait_for_log` barriers, no PTY: `status` has no terminal, so the
//! observables are the process's own stdout/stderr and its exit code.
//!
//! ## Why the fixture runs exactly once, then stops
//!
//! The remote report's `runs` count must not move between the barrier and the assertion,
//! and a repeating trigger cannot give that: `runs` increments on *every completed run*,
//! and the guarded-`on_run` idiom (`if sh("test ! -f …marker").error == nil`) only makes the
//! run's **work** one-shot, not the count. Between the barrier clearing and the daemon serving the
//! document there is an `afkd` spawn, a config load, a TCP connect, the handshake and the
//! whole backfill burst — hundreds of milliseconds, several more runs on a short interval.
//! So the fixture arms an `every 1h` interval (which settles idle and never runs on its
//! own) and is run **once** by `afkd run`; the next run is an hour out, which freezes
//! `runs 1`, `fail 0` and the `run …` figure across the read.

use std::time::Duration;

use common::*;

mod common;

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
const LUNCHBOX: &str = r#"import "afkd"; import "service:interval"; import "service:manual"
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

#[test]
fn a_remote_status_reports_the_daemons_own_document() {
    let port = free_loopback_port();
    let (dir, daemon) = one_run_daemon(port);
    run_service_once(dir.path());

    // A second home: no config beyond a placeholder service, no daemon, no status.json — so
    // every figure below can only have crossed the wire.
    let client = client_home(None);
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
        "import \"afkd\"; import \"service:manual\"\ndevelop :: service(manual) {{\n  on_run \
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
