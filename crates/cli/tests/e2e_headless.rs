//! End-to-end tests of the **headless** run path (a bare `afkd`, no `-i`): the
//! server/daemon surface restored alongside the interactive dashboard.
//!
//! Most configs use the sentinel-guard idiom documented in `common`, so assertions are invariant
//! to how many times a trigger runs before the signal lands. The SIGHUP test additionally uses a
//! **counting** service ([`counting_service`]), whose ever-growing file makes a service's
//! *liveness* observable — what turns "the parked add never ran" from a sleep into a barrier
//! ([`wait_for_further_runs`]).

#![allow(
    clippy::map_unwrap_or,
    clippy::needless_raw_string_hashes,
    reason = "cleared by the next change"
)]

use std::fmt::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::sync::Mutex;
use std::time::Duration;

use common::*;

mod common;

/// `body` as a whole entry file of `package main`, importing each of `imports` first — the shape
/// every entry file below takes — and the std packages `body` uses, on its first line.
fn main_package(imports: &[&str], body: &str) -> String {
    let imports: String = imports.iter().fold(String::new(), |mut out, import| {
        let _ = writeln!(out, "import \"{import}\"");
        out
    });
    let gap = if imports.is_empty() { "" } else { "\n" };
    format!("{}\n\n{imports}{gap}{body}", std_imports(body))
}

/// A guarded interval service named `name` that touches `<name>.marker` exactly once.
fn guarded_service(name: &str) -> String {
    format!(
        r#"{name} :: service(interval) {{
  every 100ms

  on_run proc(run: core.Run) {{
    if sh("test ! -f {name}.marker").error == nil {{
      $ touch {name}.marker
    }}
  }}
}}
"#
    )
}

/// A counting interval service: every run appends a line to `<file>`. Unlike the guarded
/// marker services above it makes the daemon's *liveness* observable — the file keeps
/// growing — which is what the reload test needs for a clock. `file` is separate from
/// `name` so a service in a package still counts into a plain filename.
fn counting_service(name: &str, file: &str) -> String {
    format!(
        r#"{name} :: service(interval) {{
  every 100ms

  on_run proc(run: core.Run) {{
    $ echo ran >> {file}
  }}
}}
"#
    )
}

/// Rewrites the entry file of the daemon rooted at `dir` with `body`, the edit a reload test
/// makes before it signals.
fn rewrite_config(dir: &std::path::Path, body: &str) {
    std::fs::write(daemon_afkd(dir), body).expect("rewrite daemon.afkd");
}

/// The number of runs a counting service has recorded in `path` so far.
fn run_count(path: &std::path::Path) -> usize {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .count()
}

/// Waits until the counting service writing `path` has completed `runs` further runs past
/// `baseline`, returning whether it did inside the budget.
///
/// This is what makes the "the parked add never ran" assertions below more than a sleep:
/// the parked-add log line lands at the same instant an unfixed daemon dispatches the
/// `Start`, so reading a marker right after it is a coin flip. Advancing a *live* 100ms
/// service by several runs is a positive, daemon-driven measure that the arm-and-run
/// window has been and gone — an added service armed at the reload runs on the same
/// cadence, so it would have run `runs` times over.
fn wait_for_further_runs(path: &std::path::Path, baseline: usize, runs: usize) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if run_count(path) >= baseline + runs {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The daemon-side barrier every reload-add assertion below hangs off: poll the daemon's
/// own transcript (ADR-0065, `<state dir>/daemon.log`) until it records that `name` was
/// added, returning whether it landed inside the budget.
///
/// It has to be this line and not a marker file: the whole point of these tests is that
/// the add *never* runs. `headless_reload` writes it on the reload thread at the very
/// point an unfixed daemon would have sent the `Start`, so it pins "the reload has fully
/// applied" — and [`wait_for_further_runs`] then pins "long enough for an armed service to
/// have run", which is the half that makes the negative assertions bite.
fn wait_for_parked_add(dir: &std::path::Path, name: &str) -> bool {
    wait_for_daemon_log(dir, &format!("added service `{name}` (parked"), 1)
}

/// Polls the daemon's **own** transcript (ADR-0065, `<state dir>/daemon.log`) until `needle`
/// has been recorded at least `count` times, returning whether it was inside the budget — a
/// daemon-side barrier for the edges that leave no marker file (a staged reload, a re-arm).
fn wait_for_daemon_log(dir: &std::path::Path, needle: &str, count: usize) -> bool {
    let log = daemon_log(dir);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if std::fs::read_to_string(&log)
            .unwrap_or_default()
            .matches(needle)
            .count()
            >= count
        {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Runs `afkd status` against the daemon rooted at `dir` and returns its stdout.
fn status_output(dir: &std::path::Path) -> String {
    let mut cmd = std::process::Command::new(bin_path());
    let out = clear_layout_env(&mut cmd)
        .env("HOME", dir)
        .arg("status")
        .output()
        .expect("run afkd status");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn sighup_adds_a_service_parked_not_started() {
    // A live SIGHUP reload **inserts and parks**: start with service `a`, rewrite the
    // config to ALSO define `b` (with `autostart` at its default, i.e. on), send SIGHUP,
    // and prove `b` is added but never armed — its marker never appears and `afkd status`
    // lists it `stopped`. `autostart` means "armed when afkd starts", so the same `b` in
    // the same config **does** run once the daemon is restarted on it, which the tail of
    // this test drives on the same dir. A final SIGINT drains cleanly (exit 0) each time.
    // `a` counts its runs rather than guarding a marker, so it is the clock the negative
    // assertion hangs off: `b` shares its 100ms cadence.
    let a_count = "a.count";
    let dir = dir_with_config(&main_package(&[], &counting_service("a", a_count)));
    let child = spawn_headless(dir.path(), &[]);

    // `a` runs first — its counter proves the supervisor is up.
    let a_path = dir.path().join(a_count);
    assert!(
        wait_for(&a_path, Duration::from_secs(10)),
        "service `a` must run before the reload"
    );

    // Rewrite the config to add `b`, then SIGHUP to reload it in place.
    rewrite_config(
        dir.path(),
        &main_package(
            &[],
            &format!(
                "{}\n{}",
                counting_service("a", a_count),
                guarded_service("b")
            ),
        ),
    );
    signal_child(&child, libc::SIGHUP);

    // Barriers: the reload has applied the add, and the live `a` has then run five more
    // runs — so a `b` armed by the reload, on the same 100ms cadence, would have run
    // several times over by the time the marker is checked.
    let added = wait_for_parked_add(dir.path(), "b");
    let ticked = wait_for_further_runs(&a_path, run_count(&a_path), 5);
    let b_ran = dir.path().join("b.marker").exists();
    let stdout = status_output(dir.path());

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert!(
        added,
        "SIGHUP must add service `b`; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        ticked,
        "the surviving `a` must keep running past the reload (the arm window barrier); \
         stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !b_ran,
        "a reload-added service must not arm: `b` ran; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let b_line = status_line(&stdout, "b").unwrap_or_else(|| panic!("`b` not listed: {stdout}"));
    assert!(
        b_line.contains("stopped"),
        "`afkd status` shows the reload-added `b` parked: {b_line}"
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "the reloaded supervisor still drains cleanly on SIGINT"
    );

    // The per-service line names the add as parked, so the operator reading the log sees a
    // follow-up action rather than "nothing happened"; the summary counts it.
    let log = std::fs::read_to_string(daemon_log(dir.path())).expect("the daemon log exists");
    assert!(
        log.contains("signal: SIGHUP"),
        "the SIGHUP is named in the log: {log}"
    );
    assert!(
        log.contains("reload:") && log.contains("added service `b` (parked; start to arm)"),
        "the reload outcome is recorded in the log: {log}"
    );
    assert!(
        log.contains("Config reloaded · 1 added"),
        "the reload summary counts the add: {log}"
    );

    // The other half of the rule, on the same `b`, the same config, the same dir: boot
    // *does* honour `autostart`. Restart the daemon and `b` runs. Same input, two
    // outcomes — parked when a reload adds it, armed when afkd starts on it.
    let restarted = spawn_headless(dir.path(), &[]);
    let b_ran_at_boot = wait_for(&dir.path().join("b.marker"), Duration::from_secs(10));
    signal_child(&restarted, libc::SIGINT);
    let out = wait_or_kill(restarted, Duration::from_secs(10));
    assert!(
        b_ran_at_boot,
        "restarting the daemon on the same config must arm `b`; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "the restarted supervisor drains cleanly on SIGINT"
    );
}

#[test]
fn a_run_agent_streams_its_output_to_run_log_not_the_daemon_console() {
    // ADR-0059 (firehose split): under a daemon — stdout is a journald pipe, not a
    // terminal — a `run_agent`'s decoded turn-by-turn output goes to that run's
    // `run.log` ONLY and is kept off the journal, while afkd's own `[RUN]`/`[OK]`
    // narration still tees to the console. A PATH stub stands in for `claude`, emitting
    // one assistant line then the terminal result envelope; we assert the agent line
    // lands complete in `run.log` and never reaches the piped (daemon) console.
    let dir = dir_with_config(&main_package(
        &[],
        r#"import "core"; import "core:interval"
fixer :: agent(claude) {}

demo :: service(interval) {
  every     150ms
  keep_runs always

  on_run proc(run: core.Run) {
    fixer <- "fix the bug"
    $ touch ran.marker
  }
}
"#,
    ));
    // The stub `claude`: a `--version` answer for the readiness probe, then one streamed
    // assistant text event and the terminal success envelope.
    let stub = dir.path().join("stub");
    std::fs::create_dir_all(&stub).expect("mk stub dir");
    let claude = stub.join("claude");
    std::fs::write(
        &claude,
        "#!/bin/sh\n\
         if [ \"$1\" = \"--version\" ]; then echo \"afkd-stub-claude 0.0.0\"; exit 0; fi\n\
         printf '%s\\n' '{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"STREAMED-AGENT-LINE\"}]}}'\n\
         printf '%s\\n' '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"done\",\"num_turns\":1}'\n",
    )
    .expect("write stub claude");
    let mut perms = std::fs::metadata(&claude).expect("stat stub").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&claude, perms).expect("chmod stub");

    // Spawn headless with the stub leading `PATH` so `claude` resolves to it — the guard
    // (via `spawn_headless_with_env`) reaps the daemon even if an assertion below panics.
    let path = format!(
        "{}:{}",
        stub.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let child = spawn_headless_with_env(dir.path(), &[], &[("PATH", &path)]);

    // The agent send streams its output to `run.log` before the trailing `$` line touches
    // `ran.marker`, so the marker's appearance is the barrier that the agent line has
    // already been recorded — an on-disk sentinel, not a blind "give the run a moment" sleep.
    let ran = wait_for(&dir.path().join("ran.marker"), Duration::from_secs(10));
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert!(
        ran,
        "the agent run completed and wrote run.log; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    // The verbatim agent output stays OFF the daemon console (the journal firehose)...
    assert!(
        !stdout.contains("STREAMED-AGENT-LINE"),
        "the agent's verbatim output must not reach the daemon console; stdout=\n{stdout}"
    );
    // ...and lands complete in this run's `run.log` — the forensic record stays whole,
    // carrying both afkd's `[RUN]` narration and the agent's verbatim line. (That afkd's
    // narration still tees to the journal is proven by the
    // `narration_reaches_the_sink_on_every_trigger` unit test, without this
    // rapid-fire scenario's stdout-flush race.)
    let logs = run_logs(dir.path(), "demo");
    assert!(
        logs.iter().any(|p| std::fs::read_to_string(p)
            .map(|s| s.contains("[RUN] run_agent") && s.contains("STREAMED-AGENT-LINE"))
            .unwrap_or(false)),
        "run.log carries both the narration and the verbatim agent line; logs={logs:?}"
    );
    assert_eq!(out.status.code(), Some(0), "SIGINT drains → exit 0");
}

#[test]
fn afkd_status_reports_liveness_and_per_service_state() {
    // ADR-0059: while a daemon runs, `afkd status` exits 0 and reports the running pid
    // + per-service state; after it stops (lock free) it exits 1 and says "not running".
    let dir = dir_with_config(&main_package(&[], &guarded_service("a")));
    let child = spawn_headless(dir.path(), &[]);
    // Wait for a run so the status snapshot has folded at least one.
    let ran = wait_for(&dir.path().join("a.marker"), Duration::from_secs(10));
    assert!(ran, "service `a` must run before we query status");

    // `afkd status` against the SAME home reports the running daemon (exit 0).
    let mut running_cmd = std::process::Command::new(bin_path());
    let running = clear_layout_env(&mut running_cmd)
        .env("HOME", dir.path())
        .arg("status")
        .output()
        .expect("run afkd status");
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));

    let stdout = String::from_utf8_lossy(&running.stdout);
    assert_eq!(
        running.status.code(),
        Some(0),
        "a running daemon → status exit 0"
    );
    assert!(
        stdout.contains("running (pid"),
        "status names the pid: {stdout}"
    );
    assert!(stdout.contains('a'), "status lists the service: {stdout}");
    // The header carries the run-wide usage clause (mirrors the interactive header)...
    assert!(
        stdout.lines().next().unwrap_or("").contains("tok"),
        "status header shows aggregate usage: {stdout}"
    );
    // ...and a run/in-flight service shows its total run time ("busy" figure).
    assert!(
        stdout.contains("run "),
        "status shows per-service run time: {stdout}"
    );
    assert_eq!(out.status.code(), Some(0), "the daemon drained cleanly");

    // After the stop, the lock is free → status exits 1 (not running).
    let mut stopped_cmd = std::process::Command::new(bin_path());
    let stopped = clear_layout_env(&mut stopped_cmd)
        .env("HOME", dir.path())
        .arg("status")
        .output()
        .expect("run afkd status");
    assert_eq!(stopped.status.code(), Some(1), "no daemon → status exit 1");
    assert!(
        String::from_utf8_lossy(&stopped.stdout).contains("not running"),
        "status says not running: {}",
        String::from_utf8_lossy(&stopped.stdout)
    );
}

/// The `afkd status` service line for `name` (`format!("  {name:<20} ...")`), if present.
fn status_line(stdout: &str, name: &str) -> Option<String> {
    stdout
        .lines()
        .find(|l| l.starts_with(&format!("  {name:<20} ")))
        .map(str::to_owned)
}

#[test]
fn a_headless_daemon_hosts_the_control_socket_for_afkd_top() {
    // ADR-0060 §4 (amended by ADR-0075): a running daemon always hosts a UDS at
    // `~/.local/state/afkd/sock`
    // (0600), gated on the running flag (this headless run binds it; `validate`/`doctor`
    // never do). A client speaking the part-B JSONL codec attaches — Hello → Welcome with
    // `auth: none` (local trust) — receives the seed snapshot and the live event stream,
    // and a graceful drain unlinks the socket. This drives the real binary, so the whole
    // `run_headless` wiring (bind + broadcasting reporter) is *observed*, not just asserted.
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    let dir = dir_with_config(&main_package(&[], &guarded_service("a")));
    let child = spawn_headless(dir.path(), &[]);

    // The socket appears under afkd's state dir once the daemon is up.
    let socket = socket_path(dir.path());
    let bound = wait_for(&socket, Duration::from_secs(10));
    assert!(bound, "the daemon binds the control socket");
    let mode = std::fs::metadata(&socket).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "the socket is created 0600");
    // The leaf is `sock` and nothing else: ADR-0075 de-stuttered it (the containing
    // directory is now literally named `afkd`), so no file named `afkd.sock` may be
    // created beside it.
    assert!(
        !state_dir(dir.path()).join("afkd.sock").exists(),
        "the daemon creates no file named `afkd.sock`"
    );
    // Nor is the retired dotfolder created anywhere (ADR-0075: no fallback, no migration).
    assert!(
        !dir.path().join(".afkd").exists(),
        "the retired dotfolder is created nowhere"
    );
    // The other operator-facing rendering of the leaf (ADR-0065): the daemon's own transcript
    // records the resolved path it bound.
    assert!(
        wait_for_daemon_log(
            dir.path(),
            &format!("socket bound: path={}", socket.display()),
            1
        ),
        "the daemon log records the bound socket path"
    );

    // Attach and speak the codec: Hello → Welcome(auth none), then the seed snapshot,
    // then the live event stream.
    let stream = UnixStream::connect(&socket).expect("attach to the control socket");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    writer
        .write_all(b"{\"afkd\":\"hello\",\"proto\":1}\n")
        .unwrap();
    writer.flush().unwrap();

    let mut welcome = String::new();
    reader.read_line(&mut welcome).unwrap();
    assert!(
        welcome.contains(r#""afkd":"welcome""#),
        "welcomed: {welcome}"
    );
    assert!(
        welcome.contains(r#""auth":"none""#),
        "UDS auth is none: {welcome}"
    );

    let mut snapshot = String::new();
    reader.read_line(&mut snapshot).unwrap();
    assert!(
        snapshot.contains(r#""type":"meta""#),
        "a seed snapshot follows the welcome: {snapshot}"
    );
    assert!(
        snapshot.contains(r#""name":"a""#),
        "the snapshot names the configured service: {snapshot}"
    );
    // ADR-0060 §3 / card [D1]: the seed is a *full* dashboard, so it carries the
    // per-service fields the afkd-tui model needs — trigger label + expanded detail —
    // computed from the config app-side, not just the host relaying a name.
    assert!(
        snapshot.contains(r#""trigger_label":"Every 100ms""#),
        "the snapshot carries the trigger label from config: {snapshot}"
    );
    assert!(
        snapshot.contains(r#""trigger_detail":"interval · every 100ms""#),
        "the snapshot carries the expanded trigger detail from config: {snapshot}"
    );
    // ADR-0072: the service `group` (its namespace) rides the wire too. Service `a` is bare
    // (un-namespaced), so its group is the empty string — the top-level, no-bucket render.
    assert!(
        snapshot.contains(r#""group":"""#),
        "the snapshot carries the config-derived service group: {snapshot}"
    );

    // The interval service runs on its own; a live engine event fans out to the client.
    let mut saw_event = false;
    for _ in 0..100 {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        if line.contains(r#""type":"event""#) && line.contains(r#""service":"a""#) {
            saw_event = true;
            break;
        }
    }
    assert!(
        saw_event,
        "a live engine event fans out to the attached client"
    );

    // A graceful drain exits 0 and unlinks the socket (clean-shutdown removal).
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert_eq!(
        out.status.code(),
        Some(0),
        "SIGINT drains → exit 0; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!socket.exists(), "a clean shutdown unlinks the socket");
}

#[test]
fn daemon_log_records_start_and_exit() {
    // ADR-0065: a running daemon keeps its own transcript at `~/.local/state/afkd/daemon.log`. It
    // names the daemon at start (version) and — above all — records the exit with a reason
    // and an exit code on a clean drain. Drives the real binary, so the whole `run_headless`
    // daemon-log wiring is *observed*.
    let dir = dir_with_config(&main_package(&[], &guarded_service("a")));
    let child = spawn_headless(dir.path(), &[]);
    let ran = wait_for(&dir.path().join("a.marker"), Duration::from_secs(10));
    assert!(ran, "service `a` must run before we drain");

    signal_child(&child, libc::SIGTERM);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert_eq!(out.status.code(), Some(0), "SIGTERM drains → exit 0");

    let log = std::fs::read_to_string(daemon_log(dir.path())).expect("the daemon log exists");
    assert!(
        log.contains("started: version="),
        "the log names the daemon at start: {log}"
    );
    // Daemon-level service lifecycle lands too: service `a` arms at boot.
    assert!(
        log.contains("service a: armed"),
        "the daemon log records service arming: {log}"
    );
    assert!(
        log.contains("exited: reason=graceful code=0"),
        "the exit is recorded with a reason and code: {log}"
    );

    // ADR-0065 (amended): the same records are teed to stdout, where systemd captures them
    // into the journal. Both the startup records and, above all, the exit reach stdout
    // byte-identically to the file.
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("started: version="),
        "the daemon's start record reaches stdout (→ journal): {stdout}"
    );
    assert!(
        stdout.contains("service a: armed"),
        "the daemon's arming record reaches stdout: {stdout}"
    );
    assert!(
        stdout.contains("exited: reason=graceful code=0"),
        "the exit reason reaches stdout — the criterion this change exists for: {stdout}"
    );
}

#[test]
fn an_unmanaged_daemon_runs_uncapped_and_says_so_once() {
    // A daemon its unit did not start with `--managed` never makes cgroups: its runs go
    // uncapped, as every run did before ceilings, and it says so exactly once, at start, as
    // a daemon record — in `daemon.log` and teed to stdout, never doubled onto stderr. Its
    // run with no sandbox still runs.
    let dir = dir_with_config(&main_package(&[], &guarded_service("a")));
    let child = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&dir.path().join("a.marker"), Duration::from_secs(10)),
        "service `a` must run uncapped"
    );
    signal_child(&child, libc::SIGTERM);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert_eq!(out.status.code(), Some(0), "SIGTERM drains → exit 0");

    let warning = "memory: runs are not capped: afkd makes cgroups only when its service unit \
                   starts it with --managed";
    let log = std::fs::read_to_string(daemon_log(dir.path())).expect("the daemon log exists");
    let records: Vec<&str> = log.lines().filter(|l| l.contains("memory: ")).collect();
    assert_eq!(records.len(), 1, "one start-up verdict: {log}");
    assert!(records[0].ends_with(warning), "{}", records[0]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(stdout.matches(warning).count(), 1, "{stdout}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("memory:"), "{stderr}");
}

#[test]
fn daemon_records_and_operator_diagnostics_stay_on_disjoint_streams() {
    // ADR-0065 (amended): daemon *records* tee to stdout (→ journal), operator *diagnostics*
    // stay `eprintln!` on stderr. Neither stream carries the other's text, so no diagnostic
    // is doubled onto the journal via the record tee.
    let dir = dir_with_config(&main_package(&[], &guarded_service("a")));
    let child = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&dir.path().join("a.marker"), Duration::from_secs(10)),
        "service `a` must run before we drain"
    );
    signal_child(&child, libc::SIGTERM);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert_eq!(out.status.code(), Some(0), "SIGTERM drains → exit 0");

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    // The record rides stdout, not stderr.
    assert!(
        stdout.contains("started: version="),
        "the start record is on stdout: {stdout}"
    );
    assert!(
        !stderr.contains("started: version="),
        "the record is not also on stderr: {stderr}"
    );
    // The operator diagnostic rides stderr, not stdout — so it is not doubled onto the journal.
    assert!(
        stderr.contains("afkd: supervising"),
        "the operator diagnostic is on stderr: {stderr}"
    );
    assert!(
        !stdout.contains("afkd: supervising"),
        "the operator diagnostic is not doubled onto stdout/journal: {stdout}"
    );
}

#[test]
fn daemon_log_honors_json_format() {
    // ADR-0065: `--log-format=json` governs `daemon.log` too, not just the service stdout
    // stream — so a Loki shipper reads the same structured records in the file. Every
    // non-empty line is a JSON object tagged `service:"afkd"`.
    let dir = dir_with_config(&main_package(&[], &guarded_service("a")));
    let child = spawn_headless(dir.path(), &["--log-format=json"]);
    let ran = wait_for(&dir.path().join("a.marker"), Duration::from_secs(10));
    assert!(ran, "service `a` must run before we drain");
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert_eq!(out.status.code(), Some(0), "SIGINT drains → exit 0");

    let log = std::fs::read_to_string(daemon_log(dir.path())).expect("the daemon log exists");
    let lines: Vec<&str> = log.lines().filter(|l| !l.is_empty()).collect();
    assert!(!lines.is_empty(), "the json daemon log is non-empty: {log}");
    for line in &lines {
        assert!(
            line.starts_with('{')
                && line.contains(r#""ts":""#)
                && line.contains(r#""service":"afkd""#),
            "every daemon-log line is an afkd JSON record: {line}"
        );
    }
    // The exit record is present in JSON form too.
    assert!(
        lines
            .iter()
            .any(|l| l.contains(r#""message":"exited: reason=graceful code=0""#)),
        "the exit is recorded as a JSON record: {log}"
    );

    // ADR-0065 (amended): the same JSON records are teed to stdout, where a Loki shipper /
    // the journal reads them — the exit record included, matching the file's json form.
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(r#""service":"afkd""#)
            && stdout.contains(r#""message":"exited: reason=graceful code=0""#),
        "the json exit record reaches stdout (→ journal): {stdout}"
    );
}

#[test]
fn a_daemon_quit_call_drains_and_exits_zero() {
    // `daemon.quit()` (ADR-0049) on the headless path drains the supervisor and exits 0 —
    // the same clean-shutdown path a `systemctl stop` takes; the process manager
    // (`Restart=always`) owns the re-launch. No signal is needed: the call itself ends the
    // run.
    let dir = dir_with_config(&main_package(
        &[],
        r#"import "core"; import "core:daemon"; import "core:interval"
r :: service(interval) {
  every 100ms

  on_run proc(run: core.Run) {
    if sh("test ! -f ran.marker").error == nil {
      $ touch ran.marker
      daemon.quit()
    }
  }
}
"#,
    ));
    let child = spawn_headless(dir.path(), &[]);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert_eq!(
        out.status.code(),
        Some(0),
        "daemon.quit() drains then exits 0; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

// --- the harness leaks no daemons: the `Daemon` guard reaps on Drop ---------------
//
// The two tests below pin the guard's contract directly. Every
// other test in this suite exercises it implicitly — `spawn_headless` hands back a
// `Daemon`, so a panicking assertion anywhere already reaps its daemon on unwind.

#[test]
fn a_panicking_test_reaps_its_daemon_no_orphan() {
    // The case that matters. A test that spawns a daemon and then PANICS must
    // still leave no orphan, because `Daemon`'s `Drop` runs on unwind — and a *failing*
    // test is precisely the one that would leak without this guard. Spawn inside a
    // `catch_unwind`, record the pid, wait for a run (the daemon is truly up), then panic
    // so the guard drops mid-unwind, and afterwards assert the pid is gone.
    let dir = dir_with_config(&main_package(&[], &guarded_service("a")));
    let pid_slot: Mutex<Option<u32>> = Mutex::new(None);

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let child = spawn_headless(dir.path(), &[]);
        *pid_slot.lock().unwrap() = Some(child.id());
        assert!(
            wait_for(&dir.path().join("a.marker"), Duration::from_secs(10)),
            "the daemon must run before we panic"
        );
        panic!("deliberate panic — exercises the guard's Drop on unwind");
        // `child` (a `Daemon`) drops here during unwind → kill + reap.
    }));
    assert!(result.is_err(), "the closure panicked as intended");

    let pid = pid_slot.lock().unwrap().expect("daemon pid recorded") as i32;
    // The guard reaped it (a `wait`, not just a `kill`), so the pid is fully gone —
    // `kill(pid, 0)` → ESRCH — within a short budget.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while pid_present(pid) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !pid_present(pid),
        "the panicking test's daemon (pid {pid}) outlived the unwind — the guard did not reap it"
    );
}

#[test]
fn dropping_the_guard_takes_the_daemons_children_with_it() {
    // A killed daemon takes its own children down too. A guarded run records the
    // shell's pid then `exec`s a long `sleep` that ignores the stop token, so it holds the
    // graceful drain open and forces the guard's SECOND interrupt (→ `kill_all` over the
    // child's own process group). We spawn, capture that grandchild pid, then DROP the
    // guard (no manual signals) and assert the grandchild is gone.
    let dir = dir_with_config(&main_package(
        &[],
        r#"import "core"; import "core:interval"
worker :: service(interval) {
  every 200ms

  on_run proc(run: core.Run) {
    if sh("test ! -f started.marker").error == nil {
      $ touch started.marker
      $ echo $$ > child.pid; exec sleep 300
    }
  }
}
"#,
    ));
    let child = spawn_headless(dir.path(), &[]);
    let pidfile = dir.path().join("child.pid");
    assert!(
        wait_for(&pidfile, Duration::from_secs(10)),
        "the in-flight child never recorded its pid"
    );
    let grandchild: i32 = read_trimmed(dir.path(), "child.pid")
        .parse()
        .expect("child.pid is a number");
    assert!(
        proc_live(grandchild),
        "the grandchild should be alive before the drop"
    );

    // Drop the guard: its `Drop` escalates 1st→2nd SIGINT, driving the daemon's forced
    // `kill_all` down through the child's process group.
    drop(child);

    // The grandchild is reparented to init and reaped there, so poll `/proc` for gone
    // (missing or `Z`) rather than `kill(pid, 0)` (a lingering zombie still answers that).
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while proc_live(grandchild) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !proc_live(grandchild),
        "dropping the guard must tear down the daemon's in-flight child (pid {grandchild})"
    );
}
