//! End-to-end **service-lifecycle** tests through the real `afkd` binary: the cleanup that
//! runs under a winding-down token. One interrupt runs every service's `on_stop` once; a
//! waiting `afkd.stop` orders the target's `on_stop` (a whole instance family's, for a
//! base name) before the driver's next statement, one without `wait=true` returns before it,
//! and a timed-out wait faults the run while the daemon drains clean; and a service with no
//! `keep_runs` keeps only its failed run, yet a restarted daemon still reads the run counts
//! and last activity it had live.
//!
//! These use the sentinel-guard + `wait_or_kill` idioms documented in `common`,
//! so assertions are invariant to how many times the interval runs.

use std::path::PathBuf;
use std::time::Duration;

use crate::common::*;

/// One interrupt drains **every** service loop (ADR-0009 broadcasts the stop to all),
/// and each service runs its `on_stop` exactly **once** on the way out (reference §10.4):
/// two independent services each run once, then a single interrupt drains both before
/// the process exits 0. `cleanup.txt` is appended by both `on_stop`s, so its sorted
/// lines are both services' marks, each once.
///
/// `on_stop` also gets a run dir of its own, like any body that ran: exactly one of
/// `alpha`'s run dirs records its `on_stop` narration, and that dir holds the
/// `trace.jsonl` its `$` line's node opened.
#[test]
fn one_interrupt_runs_every_services_on_stop_once() {
    let dir = dir_with_config(
        r#"import "afkd"; import "svc:interval"

alpha :: service(interval) {
  every     100ms
  keep_runs Always

  on_run proc(run: afkd.Run) {
    match sh("test ! -f alpha.done") {
      Ok(_) => {
        $ touch alpha.done
      }
      Err(_) => { }
    }
  }

  on_stop proc() {
    $ echo torn-alpha >> cleanup.txt
  }
}

beta :: service(interval) {
  every 100ms

  on_run proc(run: afkd.Run) {
    match sh("test ! -f beta.done") {
      Ok(_) => {
        $ touch beta.done
      }
      Err(_) => { }
    }
  }

  on_stop proc() {
    $ echo torn-beta >> cleanup.txt
  }
}
"#,
    );

    let child = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&dir.path().join("alpha.done"), Duration::from_secs(10))
            && wait_for(&dir.path().join("beta.done"), Duration::from_secs(10)),
        "both services ran"
    );
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    let torn = std::fs::read_to_string(dir.path().join("cleanup.txt")).unwrap_or_default();
    let mut lines: Vec<&str> = torn.lines().collect();
    lines.sort_unstable();
    assert_eq!(
        lines,
        ["torn-alpha", "torn-beta"],
        "both services drained and ran their on_stop exactly once; stderr=\n{stderr}"
    );

    let stop_dirs: Vec<PathBuf> = run_logs(dir.path(), "alpha")
        .into_iter()
        .filter(|log| {
            std::fs::read_to_string(log)
                .unwrap_or_default()
                .contains("torn-alpha")
        })
        .collect();
    assert_eq!(
        stop_dirs.len(),
        1,
        "exactly one run dir records alpha's on_stop; got {stop_dirs:?}"
    );
    let run_dir = stop_dirs[0]
        .parent()
        .expect("a run.log sits inside its run dir");
    assert!(
        run_dir.join("trace.jsonl").is_file(),
        "…and its `$` node opened a trace there; {run_dir:?} holds {:?}",
        std::fs::read_dir(run_dir)
            .map_or_default(|d| d.map(|e| e.unwrap().file_name()).collect::<Vec<_>>()),
    );
}

// --- the per-service lifecycle verbs (ADR-0052, reference §14.6) ----------------
//
// Each of these drives one verb through the **whole** chain — load → the evaluator's
// `afkd.*` call → the supervisor's `dispatch_control` → the by-name registry — with
// the real binary, and reads the result off disk. A driver service does the verb once
// (guarded by a marker, so the interval's reruns are harmless) against a target service
// that could not have produced the artifact on its own.

/// ADR-0052 §4/§5a, reference §14.6: a waiting stop (`wait=true` on *another* service)
/// blocks until the supervisor confirms the target reached its terminal state — drained and
/// `on_stop` done. So `afkd.stop("db", wait=true)` followed by another statement
/// **orders** `db`'s `on_stop` before that statement — the whole point of the wait, and
/// the thing fire-and-forget cannot promise.
///
/// The proof is a shared, append-only log: `db`'s `on_stop` writes `db-stopped` and takes
/// a beat doing it; the driver writes `driver-after` on its very next statement. With the
/// wait honoured, `db-stopped` is always first. Without it the driver's next statement
/// would race (and beat) the target's teardown.
#[test]
fn a_waiting_stop_orders_the_targets_on_stop_before_the_next_step() {
    let dir = dir_with_config(
        r#"import "afkd"; import "svc:interval"; import "svc:manual"

db :: service(manual) {
  on_run proc(run: afkd.Run) {
    $ true
  }

  on_stop proc() {
    $ sleep 0.5; echo db-stopped >> order.log
  }
}

driver :: service(interval) {
  every 100ms

  on_run proc(run: afkd.Run) {
    match sh("test ! -f driven.marker") {
      Ok(_) => {
        $ touch driven.marker
        _ = afkd.stop("db", wait=true)
        $ echo driver-after >> order.log
      }
      Err(_) => { }
    }
  }
}
"#,
    );

    let child = spawn_headless(dir.path(), &[]);
    let ordered = wait_for(&dir.path().join("order.log"), Duration::from_secs(10)) && {
        // Both lines land; the wait decides which is first.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let body = std::fs::read_to_string(dir.path().join("order.log")).unwrap_or_default();
            if body.lines().count() >= 2 {
                break true;
            }
            if std::time::Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    };

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert!(
        ordered,
        "order.log never gathered both lines; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");

    let body = std::fs::read_to_string(dir.path().join("order.log")).unwrap_or_default();
    let lines: Vec<&str> = body.lines().collect();
    assert_eq!(
        lines,
        ["db-stopped", "driver-after"],
        "the waiting stop ordered the target's on_stop before the driver's next statement",
    );
}

/// reference §14.6: a stop without `wait=true` sends the action and returns at once, even on
/// another service. So the driver's next statements run while `db`'s `on_stop` is still going.
///
/// The proof is a happens-before chain through the shared, append-only log: `db`'s `on_stop`
/// polls for `driver.after` (every 100ms, at most 10s) before it writes `db-stopped`, and the
/// driver writes `driver-after` before it creates `driver.after`. With the call returning at
/// once, `driver-after` is always first. A call that waited would hold the driver until `db`'s
/// `on_stop` gave up polling, and `db-stopped` would land first.
#[test]
fn a_stop_without_wait_returns_before_the_targets_on_stop() {
    let dir = dir_with_config(
        r#"import "afkd"; import "svc:interval"; import "svc:manual"

db :: service(manual) {
  on_run proc(run: afkd.Run) {
    $ true
  }

  on_stop proc() {
    $ for i in $(seq 1 100); do test -f driver.after && break; sleep 0.1; done; echo db-stopped >> order.log
  }
}

driver :: service(interval) {
  every 100ms

  on_run proc(run: afkd.Run) {
    match sh("test ! -f driven.marker") {
      Ok(_) => {
        $ touch driven.marker
        _ = afkd.stop("db")
        $ echo driver-after >> order.log
        $ touch driver.after
      }
      Err(_) => { }
    }
  }
}
"#,
    );

    let child = spawn_headless(dir.path(), &[]);
    let ordered = {
        // Both lines land, `db`'s within its 10s bound either way; the wait decides which is
        // first.
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            let body = std::fs::read_to_string(dir.path().join("order.log")).unwrap_or_default();
            if body.lines().count() >= 2 {
                break true;
            }
            if std::time::Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    };

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert!(
        ordered,
        "order.log never gathered both lines; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");

    let body = std::fs::read_to_string(dir.path().join("order.log")).unwrap_or_default();
    let lines: Vec<&str> = body.lines().collect();
    assert_eq!(
        lines,
        ["driver-after", "db-stopped"],
        "the stop returned before the target's on_stop, and the driver went on",
    );
}

/// ADR-0047 #8, end to end: a base name addresses the whole family (reference §10.6), so an
/// `afkd.stop("bosse", wait=true)` in another service parks **all four** copies of
/// `bosse :: service(interval) { instances n(4) … }`, a pool driven to its ceiling, not one copy
/// while the other three run on, silently, under a satisfied narration.
///
/// Each copy's run holds until the file `release` exists, so the pool grows one copy a tick while
/// every copy is busy; the driver releases them and stops the family once all four have started.
/// The wait covers the whole family too, and that is what the ordering proves:
/// each copy's `on_stop` appends `parked-<index>` (`AFKD_INSTANCE`, ADR-0047 #5), the
/// driver appends `after` on its very next statement, and a fan-in that answered on the
/// first copy would let `after` land in the middle.
#[test]
fn daemon_stop_of_a_base_parks_every_instance_copy() {
    let dir = dir_with_config(
        r#"import "afkd"; import "svc:interval"

bosse :: service(interval) {
  every 100ms

  instances n(4)

  on_run proc(run: afkd.Run) {
    $ sh -c "echo up-$AFKD_INSTANCE >> up.log; while [ ! -f release ]; do sleep 0.1; done"
  }

  on_stop proc() {
    $ echo parked-$AFKD_INSTANCE >> parked.log
  }
}

deploy :: service(interval) {
  every 100ms

  on_run proc(run: afkd.Run) {
    match sh("test ! -f driven.marker && [ \"$(wc -l < up.log 2>/dev/null)\" -ge 4 ]") {
      Ok(_) => {
        $ touch driven.marker
        $ touch release
        _ = afkd.stop("bosse", wait=true)
        $ echo after >> parked.log
      }
      Err(_) => { }
    }
  }
}
"#,
    );

    let child = spawn_headless(dir.path(), &[]);
    let parked = dir.path().join("parked.log");
    let settled = {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            let body = std::fs::read_to_string(&parked).unwrap_or_default();
            if body.lines().count() >= 5 {
                break true;
            }
            if std::time::Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    };

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert!(
        settled,
        "the family never parked; parked.log=\n{}\nstderr=\n{}",
        std::fs::read_to_string(&parked).unwrap_or_default(),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");

    let body = std::fs::read_to_string(&parked).unwrap_or_default();
    let lines: Vec<&str> = body.lines().collect();
    let (parked_lines, tail) = lines.split_at(lines.len() - 1);
    let mut copies: Vec<&str> = parked_lines.to_vec();
    copies.sort_unstable();
    assert_eq!(
        copies,
        ["parked-0", "parked-1", "parked-2", "parked-3"],
        "one `afkd.stop(\"bosse\")` must park every copy of it; log=\n{body}",
    );
    assert_eq!(
        tail,
        ["after"],
        "the wait returned only once every copy had settled; log=\n{body}",
    );
}

/// ADR-0052 §4, reference §14.6: `timeout` bounds the wait, and on expiry the call
/// **fails**: it returns an `afkd.Daemon_Error`, which the driver checks and fails the run with
/// (reference §4.13). `wait=true` is spelled out because a `timeout` with no wait to bound is
/// a load error. The target's `on_stop` outlives the bound, so the driver's check fails the
/// run; the run ends there (`never.marker` is not written) and the daemon stays up and
/// drains cleanly.
#[test]
fn a_checked_wait_that_times_out_faults_the_run_and_the_daemon_survives() {
    let dir = dir_with_config(
        r#"import "afkd"; import "svc:interval"; import "svc:manual"

db :: service(manual) {
  on_run proc(run: afkd.Run) {
    $ true
  }

  on_stop proc() {
    $ sleep 3; touch db-done.marker
  }
}

driver :: service(interval) {
  every 100ms

  on_run proc(run: afkd.Run) {
    match sh("test ! -f driven.marker") {
      Ok(_) => {
        $ touch driven.marker
        match afkd.stop("db", wait=true, timeout=300ms) {
          Ok() => { }
          Err(err) => fail("afkd.stop: #{err.message}")
        }
        $ touch never.marker
      }
      Err(_) => { }
    }
  }
}
"#,
    );

    let child = spawn_headless(dir.path(), &[]);
    // The target's slow on_stop finishes long after the driver's bound elapsed.
    let done = wait_for(&dir.path().join("db-done.marker"), Duration::from_secs(15));

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(15));
    assert!(
        done,
        "the target's on_stop never finished; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "a failed run is not a failed daemon"
    );
    assert!(
        !dir.path().join("never.marker").exists(),
        "the timed-out wait was checked and failed the run, so the rest of the body was skipped",
    );
}

/// Driven through the real binary: a service with no `keep_runs` keeps only the runs
/// that failed (`On_Fail`, the default). `probe` is bounced start → run → stop with every
/// body clean, so after the graceful drain it has **no entry at all** under
/// `<state dir>/runs/`, since the default governs every body, not trigger runs only.
/// `flaky` fails its first run, then runs clean, and only then does `probe` drop the
/// sentinel: the failed run alone is moved onto disk, transcript and all. Nothing is left
/// in the pinned temp tree their live scratch was minted in, and the `keep_runs Always`
/// control beside them keeps its clean runs, so this pins the default and the opt-in in
/// one supervised run.
#[test]
fn a_service_with_no_keep_runs_keeps_only_its_failed_run() {
    let dir = dir_with_config(
        r#"import "afkd"; import "svc:interval"

probe :: service(interval) {
  every 100ms

  on_start proc() {
    $ echo armed >> $AFKD_SCRATCH_DIR/boot.log
  }

  on_run proc(run: afkd.Run) {
    match sh("test -f clean.marker -a ! -f done.marker") {
      Ok(_) => {
        $ echo probed
        $ touch done.marker
      }
      Err(_) => { }
    }
  }

  on_stop proc() {
    $ true
  }
}

flaky :: service(interval) {
  every 100ms

  on_run proc(run: afkd.Run) {
    match sh("test ! -f failed.marker") {
      Ok(_) => {
        $ touch failed.marker
        $ echo "failing on purpose 日本"
        fail("on purpose")
      }
      Err(_) => { }
    }
    $ echo "clean again ✓"
    $ touch clean.marker
  }
}

keeper :: service(interval) {
  every     100ms
  keep_runs Always

  on_run proc(run: afkd.Run) {
    $ echo "kept ✓"
  }
}
"#,
    );

    let out = run_observing(dir.path(), DONE);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");

    let runs = runs_root(dir.path());
    let entries = |path: &std::path::Path| -> Vec<std::ffi::OsString> {
        std::fs::read_dir(path).map_or_default(|d| d.map(|e| e.unwrap().file_name()).collect())
    };
    assert!(
        !runs.join("probe").exists(),
        "a clean service's whole run tree is gone after the bounce; \
         `<state dir>/runs/` holds {:?}; stderr=\n{stderr}",
        entries(&runs),
    );
    let flaky = entries(&runs.join("flaky"));
    assert_eq!(
        flaky.len(),
        1,
        "only the failed run is kept, not the clean ones after it: {flaky:?}; stderr=\n{stderr}"
    );
    let log = std::fs::read_to_string(runs.join("flaky").join(&flaky[0]).join("run.log"))
        .expect("read the kept run's run.log");
    assert!(
        log.contains("failing on purpose 日本")
            && log.contains("✗ on_run failed: ")
            && !log.contains("clean again ✓"),
        "the kept dir is the failed run's, with its transcript:\n{log}"
    );
    assert!(
        entries(&temp_runs_root(dir.path())).is_empty(),
        "nothing is left in temp: {:?}",
        entries(&temp_runs_root(dir.path())),
    );
    let kept = run_logs(dir.path(), "keeper");
    assert!(
        kept.iter()
            .any(|log| std::fs::read_to_string(log).is_ok_and(|body| body.contains("kept ✓"))),
        "a keep_runs Always service still keeps its clean runs: {kept:?}",
    );
}

/// A service's run counters and activity cell in the attach snapshot a fresh client reads off
/// the daemon at `home`: `(runs_total, run_failures_total, run_time_total_ms,
/// ok_run_time_total_ms, last_activity_ms)`, the numbers `afk top`'s info page shows.
fn snapshot_history(home: &std::path::Path, service: &str) -> (u64, u64, u64, u64, Option<u64>) {
    use std::io::{BufRead as _, BufReader, Write as _};

    let stream = std::os::unix::net::UnixStream::connect(socket_path(home))
        .expect("connect to the daemon's control socket");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("bound the read");
    let mut writer = stream.try_clone().expect("clone the socket for writing");
    let mut reader = BufReader::new(stream);
    writeln!(writer, r#"{{"afkd":"hello","proto":1}}"#).expect("send the hello");
    let mut next_frame = || {
        let mut line = String::new();
        assert!(
            reader.read_line(&mut line).expect("read a frame") > 0,
            "the daemon hung up"
        );
        serde_json::from_str::<serde_json::Value>(line.trim()).expect("a frame is one JSON line")
    };
    assert_eq!(
        next_frame()["afkd"],
        "welcome",
        "the daemon answers the hello"
    );
    let snapshot = next_frame();
    assert_eq!(snapshot["meta"], "snapshot", "{snapshot}");
    let entry = snapshot["services"]
        .as_array()
        .expect("the snapshot lists its services")
        .iter()
        .find(|s| s["name"] == service)
        .unwrap_or_else(|| panic!("no {service} in {snapshot}"));
    let count = |key: &str| {
        entry[key]
            .as_u64()
            .unwrap_or_else(|| panic!("no {key} on {entry}"))
    };
    (
        count("runs_total"),
        count("run_failures_total"),
        count("run_time_total_ms"),
        count("ok_run_time_total_ms"),
        entry["last_activity_ms"].as_u64(),
    )
}

/// Driven through the real binary across a restart: a restarted daemon keeps each service's run
/// counts and last activity. `flaky`, with no `keep_runs`, keeps only its failed runs, so its
/// dirs are not its history; `keeper`, under `keep_runs Always`, keeps every run. Each fails its
/// first manual run and runs clean three times, reading 4 runs and 1 failure live. After a
/// graceful drain `flaky` has its one failed dir on disk, yet the restarted daemon's attach
/// snapshot reads the four counters it had live, from its tally, and dates its last activity:
/// folding that dir would read 1 run and 1 failure. `keeper`'s kept dirs are all its runs, so it
/// boots with the same 4 and 1 off its dirs alone, and its tally's 4 runs are not added on.
#[test]
fn a_restarted_daemon_keeps_each_services_run_counts() {
    let dir = dir_with_config(
        r#"import "afkd"; import "svc:manual"

flaky :: service(manual) {
  on_run proc(run: afkd.Run) {
    match sh("test ! -f flaky.failed") {
      Ok(_) => {
        $ touch flaky.failed
        $ echo "failing on purpose 日本"
        fail("on purpose")
      }
      Err(_) => { }
    }
    $ echo "clean ✓"
  }
}

keeper :: service(manual) {
  keep_runs Always

  on_run proc(run: afkd.Run) {
    match sh("test ! -f keeper.failed") {
      Ok(_) => {
        $ touch keeper.failed
        $ echo "failing on purpose 日本"
        fail("on purpose")
      }
      Err(_) => { }
    }
    $ echo "clean ✓"
  }
}
"#,
    );
    let home = dir.path();
    let budget = Duration::from_secs(10);
    let log = || std::fs::read_to_string(daemon_log(home)).unwrap_or_default();
    let wait_until = |what: &str, done: &dyn Fn() -> bool| {
        let deadline = std::time::Instant::now() + budget;
        while !done() {
            assert!(
                std::time::Instant::now() < deadline,
                "{what}; log=\n{}",
                log()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let drain = |daemon: Daemon| {
        signal_child(&daemon, libc::SIGINT);
        let out = wait_or_kill(daemon, budget);
        assert_eq!(
            out.status.code(),
            Some(0),
            "the daemon drains cleanly; stderr=\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };

    let daemon = spawn_headless(home, &[]);
    wait_until("the daemon never loaded", &|| {
        socket_path(home).exists() && log().contains("loaded:")
    });
    // Each service's counters as the live daemon read them, in `flaky`, `keeper` order.
    let mut live_readings = Vec::new();
    for service in ["flaky", "keeper"] {
        for n in 1..=4 {
            let out = run_subcommand_args(home, &["run", service]);
            assert_eq!(
                out.status.code(),
                Some(0),
                "{service}'s run {n} was accepted; stderr=\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
            // The live fold is the barrier: the next run is asked for only once this one ended.
            wait_until(&format!("{service}'s run {n} never ended"), &|| {
                snapshot_history(home, service).0 == n
            });
        }
        let live = snapshot_history(home, service);
        assert_eq!(
            (live.0, live.1),
            (4, 1),
            "{service} ran 4 times live and failed once"
        );
        live_readings.push(live);
    }
    let [flaky_live, _] = live_readings[..] else {
        unreachable!("one reading per service");
    };
    drain(daemon);

    let entries = |path: &std::path::Path| -> Vec<std::ffi::OsString> {
        std::fs::read_dir(path).map_or_default(|d| d.map(|e| e.unwrap().file_name()).collect())
    };
    let kept = entries(&runs_root(home).join("flaky"));
    assert_eq!(
        kept.len(),
        1,
        "flaky's disk holds its one failed run, the dir a seed would misread: {kept:?}"
    );
    assert!(
        !socket_path(home).exists(),
        "a clean drain unlinks its socket"
    );

    let daemon = spawn_headless(home, &[]);
    wait_until("the restarted daemon never bound its socket", &|| {
        socket_path(home).exists()
    });
    let flaky = snapshot_history(home, "flaky");
    let keeper = snapshot_history(home, "keeper");
    drain(daemon);
    let (runs, failures, run_time, ok_run_time, last_activity) = flaky;
    assert_eq!(
        (runs, failures, run_time, ok_run_time),
        (flaky_live.0, flaky_live.1, flaky_live.2, flaky_live.3),
        "a restarted daemon boots flaky with the four counters it had, from its tally, not its \
         one kept failure"
    );
    assert_eq!((runs, failures), (4, 1), "flaky ran 4 times, failing once");
    assert!(
        ok_run_time <= run_time && last_activity.is_some(),
        "flaky's seeded times and activity: {flaky:?}"
    );
    let (runs, failures, run_time, ok_run_time, last_activity) = keeper;
    assert_eq!(
        (runs, failures),
        (4, 1),
        "a keep_runs Always service boots off its dirs alone, so the 4 runs its tally also \
         recorded are not counted again (8, 2)"
    );
    assert!(
        ok_run_time <= run_time && last_activity.is_some(),
        "keeper's seeded times and activity: {keeper:?}"
    );
}
