//! End-to-end **service-lifecycle** tests: realistic, multi-construct service configs
//! driven through the real `afkd` binary, proving `on_start` / `on_run` / `on_stop` run
//! in order, that the run body's `fs.*`, `if`, `for` and `$` statements compose into a
//! plausible real flow with observable disk side effects, and that the `daemon.*`
//! service verbs reach the supervisor.
//!
//! These use the sentinel-guard + `wait_or_kill` idioms documented in `common`,
//! so assertions are invariant to how many times the interval runs.
//!
//! A service stop only winds the service's token down, as a quit does, so `on_stop` runs
//! every statement on a stop too: the tests below pin that it runs once per service, and
//! what a waiting stop orders behind it.

mod common;

use std::path::PathBuf;
use std::time::Duration;

use common::*;

/// A single realistic service exercising `on_start`, `fs.is_file`, `if`, `fail`, `for`,
/// `$` lines and `fs.remove_file` in one plausible config flow:
///
/// - `on_start` seeds `seed.txt` once, before the trigger arms.
/// - the guarded `on_run` proves the seed exists (failing the run otherwise), folds it
///   into `log.txt`, appends two ticks (`for _ in 0..<2`), removes the seed
///   (`fs.remove_file`), and drops the completion marker.
#[test]
fn on_start_seeds_then_on_run_consumes() {
    let dir = dir_with_config(
        r#"import "core"; import "core:fs"; import "core:interval"

worker :: service(interval) {
  every 100ms

  on_start() {
    $ echo seeded > seed.txt
  }

  on_run(run: core.Run) {
    if sh("test ! -f done.marker").ok {
      if !fs.is_file("seed.txt") {
        fail("on_start never seeded seed.txt")
      }
      $ cat seed.txt >> log.txt
      for _ in 0..<2 {
        $ echo tick >> log.txt
      }
      fs.remove_file("seed.txt")
      $ touch done.marker
    }
  }
}
"#,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");

    // The seed was created by `on_start` then removed by `fs.remove_file` during the run.
    assert!(
        !dir.path().join("seed.txt").exists(),
        "fs.remove_file removed the on_start-seeded file"
    );

    // The log proves order: the seeded line first (so the `fs.is_file` guard passed and
    // the seed was readable), then exactly two ticks from the loop.
    let log = read_trimmed(dir.path(), "log.txt");
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines, vec!["seeded", "tick", "tick"], "log = {log:?}");
}

/// A **second interrupt** during the drain forces shutdown (ADR-0009): a run wedged in a
/// long `$ sleep 30` cannot drain gracefully (the first `SIGINT` starts no new work but
/// joins the still-running command), so a second `SIGINT` escalates to `kill_all` — the
/// process exits **130** (forced), and the statement *after* the sleep never runs (no
/// orphan finished the work).
#[test]
fn second_interrupt_forces_shutdown_of_a_wedged_command() {
    let dir = dir_with_config(
        r#"import "core"; import "core:interval"

worker :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    if sh("test ! -f started.marker").ok {
      $ touch started.marker; sleep 30
      $ touch finished.marker
    }
  }
}
"#,
    );

    let child = spawn_headless_streaming(dir.path(), &[]);
    // Once `started.marker` exists, the run is inside the 30 s sleep: the two share one
    // `$` line, so a graceful stop cannot slip in between them at a statement boundary.
    assert!(
        wait_for(&dir.path().join("started.marker"), Duration::from_secs(10)),
        "the wedged run started"
    );
    // First `SIGINT`: graceful drain begins but blocks on the in-flight sleep. Block on the
    // daemon's own graceful-stop notice (not a fixed gap) so the first interrupt is *consumed*
    // before the second is sent — otherwise the two can coalesce into one at the signal seam.
    child.signal(libc::SIGINT);
    assert!(
        child.wait_for_stderr_line(DRAIN_NOTICE, Duration::from_secs(10)),
        "the first interrupt began the graceful drain"
    );
    // Second `SIGINT` escalates to `kill_all`, tearing the sleep's group down (exit 130).
    child.signal(libc::SIGINT);
    let out = child.reap(Duration::from_secs(10));

    assert_eq!(
        out.status.code(),
        Some(130),
        "the forced shutdown reports the exit-130 intent; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !dir.path().join("finished.marker").exists(),
        "the statement after the killed sleep never ran (no orphan completed the work)"
    );
}

/// A single interrupt drains an **idle** supervisor to exit 0: with a long
/// `interval` that never runs inside the test window, the first interrupt wakes
/// the sleeping clock, starts no work, and joins cleanly. Proves the graceful
/// exit-code contract (the TTY-restore path) on the no-run boundary.
#[test]
fn graceful_interrupt_while_idle_drains_to_zero() {
    let dir = dir_with_config(
        r#"import "core"; import "core:interval"

worker :: service(interval) {
  every 1h

  on_run(run: core.Run) {
    $ touch never.marker
  }
}
"#,
    );

    let child = spawn_headless_streaming(dir.path(), &[]);
    // This service never runs, so there is no marker to wait on. Block on the daemon's
    // supervising banner instead — it prints only *after* the SIGINT handler is installed,
    // so the interrupt is caught and drained rather than taking SIGINT's default (terminate).
    assert!(
        child.wait_for_stderr_line(SUPERVISING_BANNER, Duration::from_secs(10)),
        "the daemon armed and installed its signal handler"
    );
    child.signal(libc::SIGINT);
    let out = child.reap(Duration::from_secs(10));

    assert_eq!(
        out.status.code(),
        Some(0),
        "an idle graceful drain exits 0; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !dir.path().join("never.marker").exists(),
        "the hour-long interval never ran"
    );
}

/// One interrupt drains **every** service loop (ADR-0009 broadcasts the stop to all),
/// and each service runs its `on_stop` exactly **once** on the way out (lang-v2 §12.3):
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
        r#"import "core"; import "core:interval"

alpha :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    if sh("test ! -f alpha.done").ok {
      $ touch alpha.done
    }
  }

  on_stop() {
    $ echo torn-alpha >> cleanup.txt
  }
}

beta :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    if sh("test ! -f beta.done").ok {
      $ touch beta.done
    }
  }

  on_stop() {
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
            .map(|d| d.map(|e| e.unwrap().file_name()).collect::<Vec<_>>())
            .unwrap_or_default(),
    );
}

/// `others` are spliced in beside it.
fn long_lived_config(others: &str) -> String {
    format!(
        r#"import "core"; import "core:daemon"; import "core:interval"; import "core:manual"

brain :: service(interval) {{
  every 1h

  on_start() {{
    sh("echo $$ > bot.pid; exec sleep 120", detached=true)
  }}

  on_run(run: core.Run) {{
    $ true
  }}

  on_stop() {{
    $ kill -- -$(cat bot.pid)
    $ echo brain-on_stop >> order.txt
  }}
}}

{others}"#
    )
}

/// Seed `count` finished runs of `service` into the run corpus under `home`, each a closed
/// `cmd` root that took `elapsed` — the record `afkd runs` lists, and what a quit reads a
/// service's typical run time from (ADR-0026's 2026-10-07 amendment). Planted before the
/// daemon boots, as runs of an earlier daemon would be.
fn seed_runs(home: &std::path::Path, service: &str, elapsed: Duration, count: usize) {
    for i in 0..count {
        let run = runs_root(home)
            .join(service)
            .join(format!("261006-0{i}0000-seed"));
        std::fs::create_dir_all(&run).expect("mkdir a seeded run");
        std::fs::write(
            run.join("trace.jsonl"),
            format!(
                "{{\"ev\":\"opened\",\"id\":1,\"parent\":null,\"kind\":\"cmd\",\
                 \"label\":\"cargo build --release # 日本語 ✓\",\"detail\":\"\",\
                 \"at\":\"261006 0{i}:00:00.000\"}}\n\
                 {{\"ev\":\"closed\",\"id\":1,\"status\":\"ok\",\"elapsed_ms\":{}}}\n",
                elapsed.as_millis()
            ),
        )
        .expect("write a seeded trace");
    }
}

/// Poll `bot.pid` until it holds the bot's pid, up to ten seconds.
fn bot_pid(bot: &BotGuard) -> i32 {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(pid) = bot.pid() {
            return pid;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "brain's on_start never launched the bot"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Kills the process group recorded in `bot.pid` on drop, so a test that fails before the
/// daemon's own `on_stop` ran leaves no detached `sleep 120` behind.
struct BotGuard(PathBuf);

impl BotGuard {
    /// The bot's pid (its group id), once `bot.pid` holds it.
    fn pid(&self) -> Option<i32> {
        std::fs::read_to_string(&self.0).ok()?.trim().parse().ok()
    }
}

impl Drop for BotGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.pid() {
            // SAFETY: a negative pid signals that process group; a stale one is ESRCH.
            unsafe { libc::kill(-pid, libc::SIGKILL) };
        }
    }
}

/// Poll until `pid` is no longer a live process, up to `budget`. Returns whether it went.
fn wait_gone(pid: i32, budget: Duration) -> bool {
    let deadline = std::time::Instant::now() + budget;
    while proc_live(pid) {
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

const THREE_HOURS: Duration = Duration::from_secs(3 * 3600);

/// A quit stops services in bands by run time, slowest first, waiting for each band, and
/// the service that keeps a detached process alive last (ADR-0026's 2026-10-07
/// amendment).
///
/// Here `slow` (3h of recorded runs) has a run in flight, `medium` (45m) and `fast` (a
/// 100ms periodic service that keeps no records, so its last run in memory counts) are
/// idle, and `brain` (3h of records, but a live detached bot) keeps its child alive. A
/// manual `updater` fires `daemon.quit()` from `afkd run`, the way a builder fires the
/// update, and is still finishing that run when the quit orders the services — so, with no
/// time of its own yet, it stops in the slowest band. While `slow`'s band stops, `fast` keeps running, `afkd status` and the
/// dashboard show every service's real state, and the bot is up; released, the services
/// stop band by band and the daemon exits 0.
#[test]
fn a_quit_stops_services_in_buckets_slowest_first_and_the_brain_last() {
    let dir = dir_with_config(&long_lived_config(
        r#"slow :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    if sh("test ! -f slow.started").ok {
      $ touch slow.started; until test -f release.marker; do sleep 0.05; done
    }
  }

  on_stop() {
    $ echo slow >> order.txt
  }
}

medium :: service(interval) {
  every 1h

  on_run(run: core.Run) {
    $ true
  }

  on_stop() {
    $ echo medium >> order.txt
  }
}

fast :: service(interval) {
  every 100ms
  keep_runs on_fail

  on_run(run: core.Run) {
    $ echo tick >> fast.txt
  }

  on_stop() {
    $ echo fast >> order.txt
  }
}

updater :: service(manual) {
  on_run(run: core.Run) {
    daemon.quit()
    $ sleep 0.3
  }
}
"#,
    ));
    seed_runs(dir.path(), "slow", THREE_HOURS, 10);
    seed_runs(dir.path(), "brain", THREE_HOURS, 10);
    seed_runs(dir.path(), "medium", Duration::from_secs(45 * 60), 10);
    let bot = BotGuard(dir.path().join("bot.pid"));
    let order = dir.path().join("order.txt");
    let ticks = || {
        std::fs::read_to_string(dir.path().join("fast.txt"))
            .unwrap_or_default()
            .lines()
            .count()
    };

    let child = spawn_headless_streaming(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), Duration::from_secs(10)),
        "the daemon bound its control socket"
    );
    let tui = spawn_captured(dir.path(), &["top"]);
    assert!(
        wait_for(&dir.path().join("slow.started"), Duration::from_secs(10)),
        "slow's run started"
    );
    assert!(
        wait_for(&dir.path().join("fast.txt"), Duration::from_secs(10)),
        "fast ran"
    );
    let pid = bot_pid(&bot);
    assert!(proc_live(pid), "the bot is up before the quit");

    let fired = run_subcommand_args(dir.path(), &["run", "updater"]);
    assert!(
        child.wait_for_stderr_line(DRAIN_NOTICE, Duration::from_secs(10)),
        "daemon.quit() began the graceful drain; afkd run said {:?}",
        String::from_utf8_lossy(&fired.stderr),
    );
    assert!(
        child.wait_for_stderr_line(
            "quit: stopping over 2h - slow, updater",
            Duration::from_secs(10)
        ),
        "the slowest band stops first, the update's own service with it"
    );

    // While `slow` finishes its run, nothing after its band has stopped: every state is
    // the real one, and the fast service keeps running.
    let status = run_subcommand_args(dir.path(), &["status"]);
    let status = String::from_utf8_lossy(&status.stdout).into_owned();
    let state_of = |name: &str| -> String {
        status
            .lines()
            .find(|l| l.split_whitespace().next() == Some(name))
            .unwrap_or_else(|| panic!("{name} missing from afkd status:\n{status}"))
            .to_string()
    };
    assert!(state_of("slow").contains("stopping"), "{status}");
    assert!(state_of("medium").contains("idle"), "{status}");
    assert!(state_of("brain").contains("idle"), "{status}");
    let fast = state_of("fast");
    assert!(fast.contains("idle") || fast.contains("busy"), "{status}");
    let before = ticks();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while ticks() < before + 3 {
        assert!(
            std::time::Instant::now() < deadline,
            "fast stopped running during the quit at {} ticks",
            ticks()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        tui.wait_until(Duration::from_secs(10), |screen| {
            screen
                .lines()
                .any(|l| l.contains("slow") && l.contains("Stopping"))
                && screen
                    .lines()
                    .any(|l| l.contains("medium") && l.contains("Idle"))
        }),
        "the dashboard shows slow stopping and medium idle:\n{}",
        tui.screen()
    );
    let next = tui.column_cell("Next Run", "medium").unwrap_or_default();
    assert!(
        !next.is_empty() && next != "0s",
        "medium's Next Run is real: {next:?}\n{}",
        tui.screen()
    );
    assert!(proc_live(pid), "the bot stays up while the bands stop");
    assert_eq!(std::fs::read_to_string(&order).unwrap_or_default(), "");

    std::fs::write(dir.path().join("release.marker"), "").expect("release slow");
    let out = child.reap(Duration::from_secs(20));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "graceful drain exits 0; stderr=\n{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(&order)
            .unwrap_or_default()
            .lines()
            .collect::<Vec<_>>(),
        ["slow", "medium", "fast", "brain-on_stop"],
        "each band stopped after the one before it; stderr=\n{stderr}",
    );
    let stages: Vec<&str> = stderr
        .lines()
        .filter(|l| l.starts_with("quit: stopping"))
        .collect();
    assert_eq!(
        stages,
        [
            "quit: stopping over 2h - slow, updater",
            "quit: stopping 30m to 2h - medium",
            "quit: stopping under 5m - fast",
            "quit: stopping last (keeps a detached process) - brain",
        ],
        "stderr=\n{stderr}"
    );
    assert!(
        wait_gone(pid, Duration::from_secs(5)),
        "brain's on_stop took the bot down"
    );
    tui.send(b"q");
    let _ = tui.wait_exit(Duration::from_secs(10));
}

/// With nothing in flight at the quit every band stops at once, one after another, the
/// long-lived service last, and the daemon exits 0 promptly.
#[test]
fn a_quit_with_nothing_in_flight_still_exits_promptly() {
    let dir = dir_with_config(&long_lived_config(
        r#"worker :: service(interval) {
  every 1h

  on_run(run: core.Run) {
    $ touch never.marker
  }

  on_stop() {
    $ echo worker-on_stop >> order.txt
  }
}
"#,
    ));
    seed_runs(dir.path(), "worker", THREE_HOURS, 10);
    let bot = BotGuard(dir.path().join("bot.pid"));
    let child = spawn_headless_streaming(dir.path(), &[]);
    assert!(
        child.wait_for_stderr_line(SUPERVISING_BANNER, Duration::from_secs(10)),
        "the daemon armed and installed its signal handler"
    );
    let pid = bot_pid(&bot);

    let signalled = std::time::Instant::now();
    child.signal(libc::SIGINT);
    let out = child.reap(Duration::from_secs(10));
    let elapsed = signalled.elapsed();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "graceful drain exits 0; stderr=\n{stderr}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "a quit with nothing in flight exits promptly, took {elapsed:?}",
    );
    let stages: Vec<&str> = stderr
        .lines()
        .filter(|l| l.starts_with("quit: stopping"))
        .collect();
    assert_eq!(
        stages,
        [
            "quit: stopping over 2h - worker",
            "quit: stopping last (keeps a detached process) - brain",
        ],
        "stderr=\n{stderr}"
    );
    assert_eq!(
        read_trimmed(dir.path(), "order.txt"),
        "worker-on_stop\nbrain-on_stop",
        "both on_stops ran on the way out, the bot's keeper last"
    );
    assert!(
        wait_gone(pid, Duration::from_secs(5)),
        "brain's on_stop took the bot down"
    );
    assert!(
        !dir.path().join("never.marker").exists(),
        "the hour-long interval never ran"
    );
}

/// An `sh(…, timeout=…)` call whose command wedges is torn down through the real
/// escalation ladder (ADR-0037), and its timeout is a failed result like any other (lang-v2
/// §7.9): alone, the run goes past it; checked, it fails the run, so the statement *after*
/// the check is skipped, but a later statement outside the faulting body still runs on the
/// next run — so the run faulted rather than the whole service dying. This pins the
/// timeout→fault→continue contract e2e (the escalation *signal* sequence itself is pinned deterministically at
/// the `run_escalation` seam).
///
/// The guard makes the slow statement run on the **first** run only; because interval
/// runs are serial (no overlap), the next run can only start once run 1 has finished,
/// which proves the 300 ms timeout fired rather than the 30 s sleep being waited out.
#[test]
fn sh_timeout_is_a_result_and_a_checked_one_faults_the_run_but_not_the_service() {
    // §7.9: a timed-out `sh` alone is a failed result the run goes past; checked, it
    // fails the run, and the service keeps running.
    let dir = dir_with_config(
        r#"import "core"; import "core:interval"

worker :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    if sh("test ! -f slept.marker").ok {
      $ touch slept.marker
      sh("sleep 30", timeout=300ms)
      $ touch bare-after.marker
      r := sh("sleep 30", timeout=300ms)
      if !r.ok { fail("sleep: #{r.error}") }
      $ touch after.marker
    }
    $ touch alive.marker
  }
}
"#,
    );

    // `alive.marker` sits outside the faulting body, so its appearance proves the
    // run faulted and the loop kept running — well under the 30 s the sleep asks.
    let out = run_observing(dir.path(), "alive.marker");

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        dir.path().join("bare-after.marker").exists(),
        "a bare timed-out sh does not fail the run"
    );
    assert!(
        !dir.path().join("after.marker").exists(),
        "the statement after the checked timed-out sh was skipped (the run faulted)"
    );
}

// --- the per-service lifecycle verbs (ADR-0052, lang-v2 §14.3) ----------------
//
// Each of these drives one verb through the **whole** chain — load → the evaluator's
// `daemon.*` call → the supervisor's `dispatch_control` → the by-name registry — with
// the real binary, and reads the result off disk. A driver service does the verb once
// (guarded by a marker, so the interval's reruns are harmless) against a target service
// that could not have produced the artifact on its own.

/// `daemon.run(<name>)` is exactly the `[t]` key: it routes a `ServiceControl::Run` to
/// the named service's trigger. The target is a `manual` service, so it runs only when
/// forced — `ran.log` existing at all proves the control crossed from the driver's body
/// into the supervisor and reached the target's `RunGate`.
#[test]
fn daemon_run_forces_a_run_of_a_manual_service() {
    let dir = dir_with_config(
        r#"import "core"; import "core:daemon"; import "core:interval"; import "core:manual"

target :: service(manual) {
  on_run(run: core.Run) {
    $ echo ran >> ran.log
  }
}

driver :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    if sh("test ! -f driven.marker").ok {
      $ touch driven.marker
      daemon.run(target)
    }
  }
}
"#,
    );

    let out = run_observing(dir.path(), "ran.log");
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(read_trimmed(dir.path(), "ran.log"), "ran");
}

/// `daemon.stop(self)` (ADR-0052 §6/§7, lang-v2 §14.3) **defers**: the in-flight run
/// finishes, then the queued `Stop` parks the service. Once parked the service stays
/// parked: the tick count stops growing while the daemon still runs. An undispatched
/// stop would leave the 100ms interval armed, so the count would grow across the two
/// sampling windows.
#[test]
fn daemon_stop_self_parks_the_service() {
    let dir = dir_with_config(
        r#"import "core"; import "core:daemon"; import "core:interval"

parker :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    $ echo tick >> ticks.log
    daemon.stop(self)
  }
}
"#,
    );

    let child = spawn_headless(dir.path(), &[]);
    // The first run has ticked, so its deferred `Stop` is on its way.
    let ticked = wait_for(&dir.path().join("ticks.log"), Duration::from_secs(10));

    // A parked service does not rerun. Sample the tick count across several interval
    // periods (the 100ms trigger would tick ~5× per window if it re-armed); the sleep here
    // is the *sampling window itself* — a semantic wall-clock duration proving an absence
    // over time, not a sequencing barrier — so it is retained, not converted.
    let ticks = || std::fs::read_to_string(dir.path().join("ticks.log")).unwrap_or_default();
    std::thread::sleep(Duration::from_millis(500));
    let settled = ticks();
    std::thread::sleep(Duration::from_millis(500));
    let later = ticks();

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));

    assert!(
        ticked,
        "the service never ran; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(settled, later, "a parked service kept running");
    assert!(!settled.is_empty(), "the run that stopped itself still ran");
}

/// `daemon.start(<name>)` re-arms a service parked `autostart false` — and arming runs
/// `on_start` (ADR-0026), so the target's `on_start` marker appearing proves the `Start`
/// reached the registry. The target's `on_run` is never reachable on its own (a `manual`
/// trigger), so nothing else could have armed it.
#[test]
fn daemon_start_arms_a_service_parked_by_autostart_false() {
    let dir = dir_with_config(
        r#"import "core"; import "core:daemon"; import "core:interval"; import "core:manual"

target :: service(manual) {
  autostart false

  on_start() {
    $ touch armed.marker
  }

  on_run(run: core.Run) {
    $ true
  }
}

driver :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    if sh("test ! -f driven.marker").ok {
      $ touch driven.marker
      daemon.start(target)
    }
  }
}
"#,
    );

    let out = run_observing(dir.path(), "armed.marker");
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
}

/// `daemon.restart(<name>)` (ADR-0052 §5) stops the target and re-arms it **on the
/// `Stopped` edge**, inside the supervisor — the edge the interactive `r` key tracks
/// in its front-end `pending_restart` set, which config code cannot reach. Arming runs
/// `on_start`, so a second `on_start` line proves the re-arm happened: a plain
/// `Stop`-then-`Start` would have lost the race against the `Start` guard.
#[test]
fn daemon_restart_stops_and_rearms_the_named_service() {
    let dir = dir_with_config(
        r#"import "core"; import "core:daemon"; import "core:interval"; import "core:manual"

target :: service(manual) {
  on_start() {
    $ echo armed >> inits.log
  }

  on_run(run: core.Run) {
    $ true
  }
}

driver :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    if sh("test ! -f driven.marker").ok {
      $ touch driven.marker
      daemon.restart(target)
    }
  }
}
"#,
    );

    let child = spawn_headless(dir.path(), &[]);
    let inits = dir.path().join("inits.log");
    // Two `on_start` lines: the boot arm, then the restart's re-arm.
    let rearmed = {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let body = std::fs::read_to_string(&inits).unwrap_or_default();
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
        rearmed,
        "`daemon.restart(target)` never re-armed the target; inits.log=\n{}\nstderr=\n{}",
        std::fs::read_to_string(&inits).unwrap_or_default(),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
}

/// ADR-0052 §4/§5a, lang-v2 §14.3: a waiting stop (the default when the operand names
/// *another* service) blocks until the supervisor confirms the target reached its terminal
/// state — drained and `on_stop` done. So `daemon.stop(db)` followed by another statement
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
        r#"import "core"; import "core:daemon"; import "core:interval"; import "core:manual"

db :: service(manual) {
  on_run(run: core.Run) {
    $ true
  }

  on_stop() {
    $ sleep 0.5; echo db-stopped >> order.log
  }
}

driver :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    if sh("test ! -f driven.marker").ok {
      $ touch driven.marker
      daemon.stop(db)
      $ echo driver-after >> order.log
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

/// ADR-0047 #8, end to end: a base name addresses the whole family (lang-v2 §12.5), so a
/// `daemon.stop(bosse)` in another service parks **all four** copies of
/// `bosse :: service(interval) { instances 4 … }` — the miss this fixes was three of them
/// running on, silently, with a satisfied narration.
///
/// The wait default covers the whole family too, and that is what the ordering proves:
/// each copy's `on_stop` appends `parked-<index>` (`AFKD_INSTANCE`, ADR-0047 #5), the
/// driver appends `after` on its very next statement, and a fan-in that answered on the
/// first copy would let `after` land in the middle.
#[test]
fn daemon_stop_of_a_base_parks_every_instance_copy() {
    let dir = dir_with_config(
        r#"import "core"; import "core:daemon"; import "core:interval"

bosse :: service(interval) {
  every 100ms

  instances 4

  on_run(run: core.Run) {
    $ true
  }

  on_stop() {
    $ echo parked-$AFKD_INSTANCE >> parked.log
  }
}

deploy :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    if sh("test ! -f driven.marker").ok {
      $ touch driven.marker
      daemon.stop(bosse)
      $ echo after >> parked.log
    }
  }
}
"#,
    );

    let child = spawn_headless(dir.path(), &[]);
    let parked = dir.path().join("parked.log");
    let settled = {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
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
        "one `daemon.stop(bosse)` must park every copy of it; log=\n{body}",
    );
    assert_eq!(
        tail,
        ["after"],
        "the wait returned only once every copy had settled; log=\n{body}",
    );
}

/// ADR-0052 §4, lang-v2 §14.3: `timeout` bounds the wait, and on expiry the call
/// **fails**: it returns a `daemon.Error`, which the driver checks and fails the run with
/// (lang-v2 §7.9). `wait=true` is spelled out because a `timeout` with no wait to bound is
/// a load error. The target's `on_stop` outlives the bound, so the driver's check fails the
/// run; the run ends there (`never.marker` is not written) and the daemon stays up and
/// drains cleanly.
#[test]
fn a_checked_wait_that_times_out_faults_the_run_and_the_daemon_survives() {
    let dir = dir_with_config(
        r#"import "core"; import "core:daemon"; import "core:interval"; import "core:manual"

db :: service(manual) {
  on_run(run: core.Run) {
    $ true
  }

  on_stop() {
    $ sleep 3; touch db-done.marker
  }
}

driver :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    if sh("test ! -f driven.marker").ok {
      $ touch driven.marker
      err := daemon.stop(db, wait=true, timeout=300ms)
      if err != nil { fail("daemon.stop: #{err.message}") }
      $ touch never.marker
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

/// A service declaring **no** `on_start` and no `on_stop`, armed and then stopped through
/// the real binary, leaves no run dir at all. The supervisor calls `run_body`
/// unconditionally for both slots, and each call used to mint a §5 run dir holding a
/// 0-byte `run.log` and nothing else — two per arm/stop cycle, which is every daemon
/// start, every cold reload and every operator `Start`/`Stop`.
///
/// `quiet` is `manual` deliberately: with no runs, **every** dir under it would be
/// lifecycle litter, so `<state dir>/runs/quiet` not existing at all is an exact
/// assertion rather than a count. `keeper` beside it carries the other half of the
/// contract — a real `on_start` still gets its dir, `run.log` and `trace.jsonl`. (The
/// `on_stop` half of that is asserted by `one_interrupt_runs_every_services_on_stop_once`.)
#[test]
fn an_armed_then_stopped_service_with_no_lifecycle_bodies_leaves_no_run_dir() {
    let dir = dir_with_config(
        r#"import "core"; import "core:interval"; import "core:manual"

quiet :: service(manual) {
  on_run(run: core.Run) {
    $ true
  }
}

keeper :: service(interval) {
  every 100ms

  on_start() {
    $ echo INITMARK >> boot.log
  }

  on_run(run: core.Run) {
    if sh("test ! -f done.marker").ok {
      $ touch done.marker
    }
  }
}
"#,
    );

    let out = run_observing(dir.path(), DONE);
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");

    // `quiet` was armed (the supervisor ran its absent `on_start`) and stopped (its absent
    // `on_stop`) and never ran, so the service segment was never created at all.
    let runs = runs_root(dir.path());
    assert!(
        !runs.join("quiet").exists(),
        "a service with no lifecycle bodies mints no run dir; `<state dir>/runs/quiet` holds {:?}",
        std::fs::read_dir(runs.join("quiet"))
            .map(|d| d.map(|e| e.unwrap().file_name()).collect::<Vec<_>>())
            .unwrap_or_default(),
    );

    // The keep half, existentially over `keeper`'s dirs (the 100ms interval runs an
    // unknown number of times): the arm minted a dir whose `run.log` carries the body's
    // narration, and that dir also holds the `trace.jsonl` its `$` node opened.
    let logs = run_logs(dir.path(), "keeper");
    let dirs: Vec<&PathBuf> = logs
        .iter()
        .filter(|log| {
            std::fs::read_to_string(log)
                .unwrap_or_default()
                .contains("INITMARK")
        })
        .collect();
    assert_eq!(
        dirs.len(),
        1,
        "exactly one run dir records INITMARK; logs = {logs:?}",
    );
    let run_dir = dirs[0].parent().expect("a run.log sits inside its run dir");
    assert!(
        run_dir.join("trace.jsonl").is_file(),
        "…and its `$` node opened a trace there; {run_dir:?} holds {:?}",
        std::fs::read_dir(run_dir)
            .map(|d| d.map(|e| e.unwrap().file_name()).collect::<Vec<_>>())
            .unwrap_or_default(),
    );
    // The slot really did run its body, not just mint its dir.
    assert_eq!(read_trimmed(dir.path(), "boot.log"), "INITMARK");
}

/// A **faulting** `on_start` is untouched by the empty-body guard: it still skips the run
/// loop, still announces itself, and still leaves its run dir behind to read. `broken`
/// has no `on_stop`, though, so the fault's dir is the *only* one under it — the count is
/// what pins that the guard fires on emptiness and nothing else.
#[test]
fn a_faulting_on_start_skips_the_run_loop_and_still_leaves_its_run_dir() {
    let dir = dir_with_config(
        r#"import "core"; import "core:interval"

broken :: service(interval) {
  every 100ms

  on_start() {
    $ false
  }

  on_run(run: core.Run) {
    $ touch never.marker
  }
}

driver :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    if sh("test ! -f done.marker").ok {
      $ touch done.marker
    }
  }
}
"#,
    );

    let out = run_observing(dir.path(), DONE);
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        !dir.path().join("never.marker").exists(),
        "a faulted on_start skips the run loop entirely",
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("on_start failed, skipping its work"),
        "the fault is announced; stderr=\n{stderr}",
    );

    let logs = run_logs(dir.path(), "broken");
    assert_eq!(
        logs.len(),
        1,
        "the faulted on_start's dir is kept, and the absent on_stop adds none; logs = {logs:?}",
    );
}

/// The reported leak, driven through the real binary: a `keep_runs on_fail` service
/// bounced start → run → stop used to leave two run dirs behind — the `on_start` body's
/// and the `on_stop` body's — because the opt-out governed trigger runs only. After the
/// graceful drain, the opted-out service has **no entry at all** under
/// `<state dir>/runs/`, while the `keep_runs always` (default) control service beside it
/// keeps its whole run tree, so this pins the widened rule and the untouched default in
/// one supervised run.
#[test]
fn a_keep_runs_on_fail_bounce_leaves_no_run_tree_but_the_default_keeps_one() {
    let dir = dir_with_config(
        r#"import "core"; import "core:interval"; import "core:manual"

probe :: service(interval) {
  every 100ms

  keep_runs on_fail

  on_start() {
    $ echo armed >> $AFKD_SCRATCH_DIR/boot.log
  }

  on_run(run: core.Run) {
    if sh("test ! -f done.marker").ok {
      $ echo probed
      $ touch done.marker
    }
  }

  on_stop() {
    $ true
  }
}

keeper :: service(manual) {
  on_start() {
    $ echo armed >> $AFKD_SCRATCH_DIR/boot.log
  }

  on_run(run: core.Run) {
    $ true
  }

  on_stop() {
    $ true
  }
}
"#,
    );

    // `TMPDIR` is pinned into the test's own tree so the opted-out service's ephemeral
    // scratch is minted there and never in the host's temp dir.
    let tmp = dir.path().join("tmp");
    let out = run_observing_with_env(dir.path(), &[("TMPDIR", &tmp.display().to_string())], DONE);
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");

    let runs = runs_root(dir.path());
    assert!(
        !runs.join("probe").exists(),
        "the opted-out service's whole run tree is gone after the bounce; \
         `<state dir>/runs/` holds {:?}; stderr=\n{}",
        std::fs::read_dir(&runs)
            .map(|d| d.map(|e| e.unwrap().file_name()).collect::<Vec<_>>())
            .unwrap_or_default(),
        String::from_utf8_lossy(&out.stderr),
    );
    // The default is untouched: the control service's `on_start` dir (and its `run.log`) is
    // still there, so the reap is the opt-out's doing and not a blanket teardown.
    assert!(
        !run_logs(dir.path(), "keeper").is_empty(),
        "a keep_runs-always service still keeps its lifecycle run dirs",
    );
}

/// The `keep_runs on_fail` scratch relocation (lang-v2 §12.4), end to end through the
/// real binary: an opted-out service runs **out of `$TMPDIR`** and touches
/// `<state dir>/runs/` for exactly one thing — the run that faulted.
///
/// `probe` records the `$AFKD_SCRATCH_DIR` of every run, then a one-shot guarded block
/// writes a proof into that scratch and faults. The `touch done.marker` after the block is
/// unreachable on the faulting run (a fault ends the body), so `DONE` only appears on a
/// **later** run — a happens-after barrier for the faulted run having fully ended,
/// relocation included, with no reliance on drain timing. `keeper` beside it is the
/// untouched default.
#[test]
fn a_keep_runs_on_fail_service_runs_out_of_tmpdir_and_persists_only_its_fault() {
    let dir = dir_with_config(
        r#"import "core"; import "core:interval"; import "core:manual"

probe :: service(interval) {
  every 100ms

  keep_runs on_fail

  on_run(run: core.Run) {
    $ printf '%s\n' "$AFKD_SCRATCH_DIR" >> scratch-paths.txt
    if sh("test ! -f ran.marker").ok {
      $ touch ran.marker
      $ printf 'supervise.sh exited 1\n' > "$AFKD_SCRATCH_DIR/proof"
      $ false
    }
    $ touch done.marker
  }
}

keeper :: service(manual) {
  on_start() {
    $ echo armed >> $AFKD_SCRATCH_DIR/boot.log
  }

  on_run(run: core.Run) {
    $ true
  }
}
"#,
    );

    // The OS temp dir the opted-out service's ephemeral scratch anchors on, pinned into
    // the test's own tree (per-child env, so no `set_var` race with a parallel test).
    let tmp = dir.path().join("tmp");
    let out = run_observing_with_env(dir.path(), &[("TMPDIR", &tmp.display().to_string())], DONE);
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");

    // Every run ran out of `<temp>/afkd/runs/probe/`, so nothing live ever sat on
    // the persistent tree. Read from inside the runs, not inferred from the leftovers.
    let ephemeral = tmp.join("afkd").join("runs").join("probe");
    let recorded = std::fs::read_to_string(dir.path().join("scratch-paths.txt"))
        .expect("each run recorded the scratch dir it ran in");
    assert!(
        recorded.lines().count() >= 2,
        "the barrier implies a second run ran; recorded:\n{recorded}",
    );
    for path in recorded.lines() {
        assert!(
            std::path::Path::new(path).starts_with(&ephemeral),
            "a run ran outside the ephemeral base {ephemeral:?}: {path:?}",
        );
    }

    // `<state dir>/runs/probe` holds exactly the faulted run — relocated whole, with
    // both transcripts and the body's own artifact.
    let persisted = runs_root(dir.path()).join("probe");
    let mut left: Vec<PathBuf> = std::fs::read_dir(&persisted)
        .expect("the faulted run was relocated onto the persistent tree")
        .map(|e| e.unwrap().path())
        .collect();
    left.sort();
    assert_eq!(
        left.len(),
        1,
        "only the faulted run persists; `<state dir>/runs/probe` holds {left:?}",
    );
    let faulted = &left[0];
    assert_eq!(
        std::fs::read_to_string(faulted.join("proof")).unwrap(),
        "supervise.sh exited 1\n",
        "the relocated run carries the artifact the faulting body wrote",
    );
    assert!(
        faulted.join("run.log").is_file() && faulted.join("trace.jsonl").is_file(),
        "…and both transcripts came with it; {faulted:?} holds {:?}",
        std::fs::read_dir(faulted)
            .map(|d| d.map(|e| e.unwrap().file_name()).collect::<Vec<_>>())
            .unwrap_or_default(),
    );

    // The successful runs reaped themselves and the last
    // one took the emptied ephemeral service root with it — nothing of `probe` in temp.
    assert!(
        !ephemeral.exists(),
        "the ephemeral service root outlived its runs; it holds {:?}",
        std::fs::read_dir(&ephemeral)
            .map(|d| d.map(|e| e.unwrap().file_name()).collect::<Vec<_>>())
            .unwrap_or_default(),
    );

    // The default is entirely unchanged — the control service's run tree is on the
    // persistent tree and it never went near temp.
    assert!(
        !run_logs(dir.path(), "keeper").is_empty(),
        "a keep_runs-always service still keeps its whole run tree",
    );
    assert!(
        !tmp.join("afkd").join("runs").join("keeper").exists(),
        "…and never minted anything under the temp anchor",
    );
}
