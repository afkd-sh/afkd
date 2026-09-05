//! End-to-end **`afkd status`** tests (ADR-0059, ADR-0079 §2b): the report driven as a real
//! process against a real daemon, over the local snapshot file and over a real TCP bind.
//!
//! The sibling of `e2e_control.rs` — same two-home prologue, same `daemon_with` /
//! `free_loopback_port` / `wait_for_log` barriers, no PTY: `status` has no terminal, so the
//! observables are the process's own stdout/stderr and its exit code.
//!
//! ## Why the fixture fires exactly once, then stops
//!
//! The remote report's `fires` count must not move between the barrier and the assertion,
//! and a repeating trigger cannot give that: `fires` increments on *every completed fire*,
//! and the guarded-`run` idiom (`if run_cmd "test ! -f …marker"`) only makes the fire's
//! **work** one-shot, not the count. Between the barrier clearing and the daemon serving the
//! document there is an `afkd` spawn, a config load, a TCP connect, the handshake and the
//! whole backfill burst — hundreds of milliseconds, several more fires on a short interval.
//! So the fixture arms an `every 1h` interval (which settles idle and never fires on its
//! own) and is fired **once** by `afkd fire`; the next fire is an hour out, which freezes
//! `fires 1`, `fail 0` and the `run …` figure across the read.

mod common;

use std::time::Duration;

use common::*;

/// A generous bounded budget for every on-disk / process wait, matching `e2e_control.rs`: a
/// never-satisfied predicate fails loudly well before the test binary's own timeout.
const BUDGET: Duration = Duration::from_secs(10);

/// The service the fixtures fire — **qualified**, as the daemon really knows one, so the
/// name survives the argv, the wire and the report in one piece.
const SVC: &str = "lunchbox::develop";

/// The second service: parked, so the report has to carry a service that never ran beside
/// one that did.
const PARKED: &str = "lunchbox::parked";

/// Start a daemon on a fresh home holding `config`, and wait for its control socket.
fn daemon_with(config: &str) -> (tempfile::TempDir, Daemon) {
    let dir = dir_with_config(config);
    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );
    (dir, daemon)
}

/// Run one `afkd` invocation from `dir` and return `(exit code, stdout, stderr)`. Each
/// invocation is its own process — that *is* the surface under test.
fn afkd(dir: &std::path::Path, args: &[&str]) -> (Option<i32>, String, String) {
    let out = run_subcommand_args_with_env(dir, args, &[]);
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

/// Poll the daemon's transcript until `needle` appears, up to [`BUDGET`].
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

/// Poll the daemon's own `status.json` until `needle` appears in it, up to [`BUDGET`] — the
/// barrier that proves the *fold* landed, not merely that the fire was accepted.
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

/// The one-fire fixture: a TCP endpoint, one autostart service on an hour-long interval (so
/// it arms, settles idle and never fires by itself), and one parked service. The 50ms sleep
/// in the `run` is load-bearing for one column — `run …` only prints when the folded busy
/// time is non-zero, and a bare `run_cmd "true"` can fold a 0ms fire. The bare-word
/// `password none` is the endpoint's explicit auth opt-out (ADR-0060 §6): without it a TCP
/// `bind` is fail-closed and never binds at all. The gated cases below carry a real one.
fn one_fire_config(port: u16) -> String {
    format!(
        r#"
        bind {{
          listen "127.0.0.1:{port}"
          password none
        }}
        service {SVC} {{
          trigger interval {{ every 1h }}
          run {{ run_cmd "sh -c 'sleep 0.05'" }}
        }}
        service {PARKED} {{
          autostart false
          trigger none {{}}
          run {{ run_cmd "true" }}
        }}
        "#
    )
}

/// Bring the one-fire fixture to its quiesced state: armed, fired exactly once, folded. The
/// prologue of the three report cases below.
fn fire_once(dir: &std::path::Path) {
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

    // The control verb that landed in `807bd77`, over the local socket: a fire at a
    // parked-armed service is admitted at once. Its exit 0 is asserted, so a *declined* fire
    // fails here rather than silently leaving `fires 0` for the report to trip over.
    let (code, out, err) = afkd(dir, &["fire", SVC]);
    assert_eq!(code, Some(0), "the fire was declined; stdout={out}\n{err}");
    assert!(
        wait_for_status(dir, r#""fires": 1"#),
        "the fire never folded into the snapshot; status.json=\n{}",
        std::fs::read_to_string(state_dir(dir).join("status.json")).unwrap_or_default()
    );
}

/// Drain the daemon and assert it exited cleanly — the teardown every case ends with.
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

// --- A remote report off a real TCP bind ------------------------------------------

#[test]
fn a_remote_status_reports_the_daemons_own_document() {
    let port = free_loopback_port();
    let (dir, daemon) = daemon_with(&one_fire_config(port));
    fire_once(dir.path());

    // A second home: no config beyond a placeholder service, no daemon, no status.json — so
    // every figure below can only have crossed the wire.
    let client = dir_with_config(
        "service placeholder {\n  trigger none {}\n  run { run_cmd \"true\" }\n}\n",
    );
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

    // The fired service: every column the local report prints, by name — with a `fires`
    // count the fire above actually moved, not a floor.
    let fired = lines
        .iter()
        .find(|l| l.contains(SVC))
        .unwrap_or_else(|| panic!("the fired service is missing; stdout=\n{out}"));
    assert!(fired.contains("idle"), "{fired:?}");
    assert!(
        fired.contains("fires 1") && fired.contains("fail 0"),
        "the counters must be the daemon's own, exact: {fired:?}"
    );
    assert!(fired.contains("run "), "the run-time column: {fired:?}");
    assert!(
        fired.contains("last ok "),
        "the last-fire outcome and age: {fired:?}"
    );

    // …and the parked one is reported too, with the counters it truthfully has.
    let parked = lines
        .iter()
        .find(|l| l.contains(PARKED))
        .unwrap_or_else(|| panic!("the parked service is missing; stdout=\n{out}"));
    assert!(parked.contains("stopped"), "{parked:?}");
    assert!(
        parked.contains("fires 0") && parked.contains("fail 0"),
        "{parked:?}"
    );

    drain(daemon);
}

// --- Nothing listening --------------------------------------------------------------

/// The same command at a port with no daemon behind it: exit 1, the existing unreachable
/// line on stderr, and **no report at all** on stdout — a script must not read a status
/// report for a daemon that never answered.
#[test]
fn a_remote_status_at_a_dead_port_exits_one_and_prints_no_report() {
    // A `127.0.0.1:<port>` address, never a bare host: a `0.0.0.0` listener on this box
    // answers on every `127.x`, which would make an "unreachable" case quietly reachable.
    let port = free_loopback_port();
    let client = dir_with_config(
        "service placeholder {\n  trigger none {}\n  run { run_cmd \"true\" }\n}\n",
    );
    let endpoint = format!("127.0.0.1:{port}");

    let (code, out, err) = afkd(client.path(), &[&format!("@{endpoint}"), "status"]);
    assert_eq!(
        code,
        Some(1),
        "an unreachable daemon exits 1; stdout=\n{out}"
    );
    assert_eq!(
        err,
        format!(
            "afkd status: no afkd daemon reachable at {endpoint} - is the daemon's `bind` \
             endpoint enabled?"
        )
    );
    assert!(
        out.is_empty(),
        "a daemon that never answered must print no report; stdout=\n{out}"
    );
}

// --- The local read is unchanged -----------------------------------------------------

/// A bare `afkd status` from the daemon's own home, beside a bound TCP endpoint: the local
/// snapshot + run-lock read it has always been. Exit 0, a bare `afkd: ` header naming no
/// endpoint, and the same two services with the same states and counters the remote report
/// carried.
///
/// The byte-identity of the two reports is deliberately **not** asserted here: no pair of
/// *live* reads can be byte-compared, because `last ok … ago` grows with wall time between
/// two subprocess spawns. That property is proven where it is deterministic — over one
/// shared document in `crates/app/src/parity.rs`'s criterion 15.
#[test]
fn a_local_status_beside_a_bound_tcp_endpoint_is_unchanged() {
    let port = free_loopback_port();
    let (dir, daemon) = daemon_with(&one_fire_config(port));
    fire_once(dir.path());

    let (code, out, err) = afkd(dir.path(), &["status"]);
    assert_eq!(code, Some(0), "a running daemon exits 0; stderr=\n{err}");

    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 3, "one header + two services; stdout=\n{out}");
    assert!(
        lines[0].starts_with(&format!("afkd: running (pid {}, up ", daemon.id())),
        "the local header stays bare and names the pid: {:?}",
        lines[0]
    );
    assert!(
        !lines[0].contains('@'),
        "a local report names no endpoint: {:?}",
        lines[0]
    );
    let fired = lines
        .iter()
        .find(|l| l.contains(SVC))
        .unwrap_or_else(|| panic!("the fired service is missing; stdout=\n{out}"));
    assert!(
        fired.contains("idle") && fired.contains("fires 1") && fired.contains("fail 0"),
        "{fired:?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.contains(PARKED) && l.contains("stopped")),
        "the parked service is missing; stdout=\n{out}"
    );

    drain(daemon);
}

// --- A password-gated endpoint -------------------------------------------------------

/// The two-home TCP pattern: a daemon behind a password-gated `bind`, and a client run from
/// a second home whose config carries only `top { password }` — so the password can only
/// have come from config. The report crosses and nothing ever prompts.
#[test]
fn a_remote_status_over_a_gated_endpoint_uses_the_stored_password() {
    let port = free_loopback_port();
    let (dir, daemon) = daemon_with(&format!(
        r#"
        bind {{
          listen "127.0.0.1:{port}"
          password "s3cret"
        }}
        service {SVC} {{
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

    let client = dir_with_config("top {\n  password \"s3cret\"\n}\n");
    let (code, out, err) = afkd(client.path(), &[&format!("@127.0.0.1:{port}"), "status"]);
    assert_eq!(code, Some(0), "the gated report succeeds; stderr=\n{err}");
    assert!(
        out.starts_with(&format!(
            "afkd@127.0.0.1:{port}: running (pid {}",
            daemon.id()
        )),
        "the report is the gated daemon's own; stdout=\n{out}"
    );
    assert!(
        out.contains(SVC),
        "the report lists the daemon's services; stdout=\n{out}"
    );
    assert!(
        !out.contains("Password") && !err.contains("Password"),
        "a stored password must never prompt; stdout=\n{out}\nstderr=\n{err}"
    );

    drain(daemon);
}

/// The same endpoint from a home with **no** stored password and no stdin. The daemon
/// challenges, the prompt reads EOF (an empty answer), and the command exits 1 naming the
/// endpoint and the config key to set — rather than hanging on a terminal that is not there.
/// The bounded reap is what proves it never hangs.
#[test]
fn a_remote_status_with_no_password_and_no_stdin_exits_one() {
    let port = free_loopback_port();
    let (dir, daemon) = daemon_with(&format!(
        r#"
        bind {{
          listen "127.0.0.1:{port}"
          password "s3cret"
        }}
        service {SVC} {{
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
    let client = dir_with_config(
        "service placeholder {\n  trigger none {}\n  run { run_cmd \"true\" }\n}\n",
    );
    let endpoint = format!("127.0.0.1:{port}");
    let mut cmd = std::process::Command::new(bin_path());
    clear_layout_env(&mut cmd)
        .current_dir(client.path())
        .env("HOME", client.path())
        .args([&format!("@{endpoint}"), "status"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let child = Daemon::new(cmd.spawn().expect("spawn afkd status"));
    // Bounded: a client that parked on a prompt it can never answer is killed here and the
    // test fails loudly rather than hanging the binary.
    let out = wait_or_kill(child, BUDGET);
    let stdout = String::from_utf8_lossy(&out.stdout);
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
    assert!(
        stdout.trim().is_empty(),
        "a refused query must print no report; stdout=\n{stdout}"
    );

    drain(daemon);
}

// --- the selector's grammar at the real binary --------------------------------------------

/// The target is position-free on `status` too — both orders are the same invocation, proved
/// by driving both against **one** live daemon and comparing the two outcomes rather than
/// two hand-written expectations. The header, which is the only part the endpoint touches,
/// must come out identical; the trailing service lines carry `now`-relative ages that move
/// between two spawns and so are compared by service name and state.
#[test]
fn a_status_targets_reads_the_same_either_side_of_the_word() {
    let port = free_loopback_port();
    let (dir, daemon) = daemon_with(&one_fire_config(port));
    assert!(
        wait_for_log(dir.path(), "tcp endpoint bound"),
        "the daemon never bound its TCP endpoint; log=\n{}",
        log(dir.path())
    );

    let client = dir_with_config(
        "service placeholder {\n  trigger none {}\n  run { run_cmd \"true\" }\n}\n",
    );
    let target = format!("@127.0.0.1:{port}");
    let before = afkd(client.path(), &[&target, "status"]);
    let after = afkd(client.path(), &["status", &target]);
    assert_eq!(before.0, Some(0), "stderr=\n{}", before.2);
    assert_eq!(before.0, after.0, "the two orders differ on the exit code");
    // `up …` moves between the two spawns, so the header is compared up to it — the endpoint
    // and the pid are what the selector decides.
    let head = |out: &str| {
        out.lines()
            .next()
            .unwrap_or_default()
            .split(", up ")
            .next()
            .unwrap_or_default()
            .to_string()
    };
    assert_eq!(
        head(&before.1),
        head(&after.1),
        "`afkd @host status` and `afkd status @host` named different daemons"
    );
    assert!(
        head(&before.1).starts_with(&format!("afkd@127.0.0.1:{port}: running (pid ")),
        "{:?}",
        head(&before.1)
    );
    let services = |out: &str| {
        out.lines()
            .skip(1)
            .map(|l| l.split_whitespace().take(2).collect::<Vec<_>>().join(" "))
            .collect::<Vec<_>>()
    };
    assert_eq!(services(&before.1), services(&after.1));

    drain(daemon);
}
