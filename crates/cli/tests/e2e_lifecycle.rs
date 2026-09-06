//! End-to-end **service-lifecycle** tests: a realistic, multi-construct service
//! config driven through the real `afkd` binary, proving `init` / `on_trigger` /
//! `cleanup` fire in order and that the per-fire body's `is_file`,
//! `delete_file`, `if`, `times`, and `run_cmd` steps compose into a plausible
//! real flow with observable disk side effects.
//!
//! These use the sentinel-guard + `wait_or_kill` idioms documented in `common`,
//! so assertions are invariant to how many times the interval fires.
//!
//! ## Construct-coverage matrix
//!
//! The construct-coverage inventory (every config-language surface and lifecycle
//! action × its covering tests) now lives in the single source of truth at
//! **`docs/test-coverage-matrix.md`**, which supersets the table that used to live
//! here (it carries the same def-level `workflow`/`service`/`agent`/`sandbox` and
//! hook `init`/`cleanup`/`on_trigger` rows, plus the Section-A/Section-B rows and
//! the `reached-via` / `status` columns). Update that doc when adding or moving a
//! construct's covering test.
//!
//! Naming note: the lifecycle hooks are `init` / `cleanup` / `on_trigger`. There
//! is no `on_fail` construct and none is invented.

mod common;

use std::path::PathBuf;
use std::time::Duration;

use common::*;

/// A single realistic service exercising `init`, `is_file`, `if`, `times`,
/// `run_cmd`, `delete_file`, and `cleanup` in one plausible config flow:
///
/// - `init` seeds `seed.txt` once, before the trigger arms.
/// - the guarded `on_trigger` proves the seed exists (`is_file`), folds it
///   into `log.txt`, appends two ticks (`times 2`), removes the seed
///   (`delete_file`), and drops the completion marker.
/// - `cleanup` writes `cleanup.txt` once on graceful stop.
#[test]
fn init_seeds_then_on_trigger_consumes_then_cleanup_tears_down() {
    let dir = dir_with_config(
        r#"
        service worker {
          init { run_cmd "echo seeded > seed.txt" }

          trigger interval { every 100ms }

          run {
            if run_cmd "test ! -f done.marker" {
              is_file "seed.txt"
              run_cmd "cat seed.txt >> log.txt"
              times 2 { run_cmd "echo tick >> log.txt" }
              delete_file "seed.txt"
              run_cmd "touch done.marker"
            }
          }

          cleanup { run_cmd "echo torn > cleanup.txt" }
        }
        "#,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");

    // The seed was created by `init` then removed by `delete_file` during the fire.
    assert!(
        !dir.path().join("seed.txt").exists(),
        "delete_file removed the init-seeded file"
    );

    // The log proves order: the seeded line first (so `is_file` passed and the
    // seed was readable), then exactly two ticks from `times 2`.
    let log = read_trimmed(dir.path(), "log.txt");
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines, vec!["seeded", "tick", "tick"], "log = {log:?}");

    // `cleanup` ran once on the graceful stop.
    assert_eq!(read_trimmed(dir.path(), "cleanup.txt"), "torn");
}

/// `delete_file` on an absent path is now **strict**: bare it would fault the
/// fire (ADR-0033 §6). `{ force true }` restores the best-effort no-op-on-absent
/// reading, so the fire proceeds past the missing-path delete to touch the
/// marker and the process drains exit 0. The e2e complement to the interp
/// `delete_file_force_absent_proceeds` test (the strict bare-absent fault itself
/// is pinned at the engine level, where a faulted fire is directly observable).
#[test]
fn delete_file_force_true_on_a_missing_path_is_a_noop() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" {
              delete_file "nope.txt" { force true }
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(
        out.status.code(),
        Some(0),
        "force-true made the missing-path delete a no-op; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        wait_for(&dir.path().join(DONE), Duration::from_secs(0)),
        "the fire proceeded past the force-true missing-path delete to the marker"
    );
}

/// A **second interrupt** during the drain forces shutdown (ADR-0009): a fire wedged in
/// a long awaited `run_cmd "sleep 30"` cannot drain gracefully (the first `SIGINT` starts
/// no new work but joins the still-running fire), so a second `SIGINT` escalates to
/// `kill_all` — the process exits **130** (forced), and the step *after* the sleep never
/// runs (no orphan finished the work).
#[test]
fn second_interrupt_forces_shutdown_of_a_wedged_run_cmd() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f started.marker" {
              run_cmd "touch started.marker"
              run_cmd "sleep 30"
              run_cmd "touch finished.marker"
            }
          }
        }
        "#,
    );

    let child = spawn_headless_streaming(dir.path(), &[]);
    // Once `started.marker` exists, the fire is inside the 30 s sleep.
    assert!(
        wait_for(&dir.path().join("started.marker"), Duration::from_secs(10)),
        "the wedged fire started"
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
        "the step after the killed sleep never ran (no orphan completed the work)"
    );
}

/// A single interrupt drains an **idle** supervisor to exit 0: with a long
/// `interval` that never fires inside the test window, the first interrupt wakes
/// the sleeping clock, starts no work, and joins cleanly. Proves the graceful
/// exit-code contract (the TTY-restore path) on the no-fire boundary.
#[test]
fn graceful_interrupt_while_idle_drains_to_zero() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 1h }
          run { run_cmd "touch never.marker" }
          cleanup { run_cmd "touch cleanup.marker" }
        }
        "#,
    );

    let child = spawn_headless_streaming(dir.path(), &[]);
    // This service never fires, so there is no marker to wait on. Block on the daemon's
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
        "the hour-long interval never fired"
    );
    // `cleanup` still ran on the graceful stop.
    assert!(
        wait_for(&dir.path().join("cleanup.marker"), Duration::from_secs(0)),
        "cleanup ran on the graceful stop"
    );
}

/// One interrupt drains **every** service loop (ADR-0009 broadcasts the stop to
/// all): two independent services each fire once, then a single interrupt drains
/// both and each runs its `cleanup` before the process exits 0.
#[test]
fn a_single_interrupt_drains_every_service() {
    let dir = dir_with_config(
        r#"
        service alpha {
          trigger interval { every 100ms }
          run { if run_cmd "test ! -f alpha.done" { run_cmd "touch alpha.done" } }
          cleanup { run_cmd "touch alpha.cleanup" }
        }
        service beta {
          trigger interval { every 100ms }
          run { if run_cmd "test ! -f beta.done" { run_cmd "touch beta.done" } }
          cleanup { run_cmd "touch beta.cleanup" }
        }
        "#,
    );

    let child = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&dir.path().join("alpha.done"), Duration::from_secs(10))
            && wait_for(&dir.path().join("beta.done"), Duration::from_secs(10)),
        "both services fired"
    );
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        dir.path().join("alpha.cleanup").exists() && dir.path().join("beta.cleanup").exists(),
        "both services drained and ran their cleanup"
    );
}

/// A `run_cmd { timeout … }` whose command wedges is torn down through the real
/// escalation ladder (ADR-0037), faulting the fire: the step *after* the timed-out
/// one is skipped, but a later step outside the faulting body still runs — so the
/// run continued past the fault rather than the whole service dying. This pins the
/// timeout→fault→continue contract e2e (the escalation *signal* sequence itself is
/// pinned deterministically at the `run_escalation` seam).
#[test]
fn run_cmd_timeout_faults_the_fire_but_the_service_keeps_running() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f slept.marker" {
              run_cmd "touch slept.marker"
              run_cmd "sleep 30" { timeout 300ms }
              run_cmd "touch after.marker"
            }
            run_cmd "touch alive.marker"
          }
        }
        "#,
    );

    // `alive.marker` sits outside the faulting body, so its appearance proves the
    // fire faulted and the loop kept running — well under the 30 s the sleep asks.
    let out = run_observing(dir.path(), "alive.marker");

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        !dir.path().join("after.marker").exists(),
        "the step after the timed-out run_cmd was skipped (the fire faulted)"
    );
}

// --- the per-service lifecycle verbs (ADR-0052) ------------------------------
//
// Each of these drives one verb through the **whole** chain — grammar → validate →
// the interpreter's `ControlHandle` → the supervisor's `dispatch_control` → the
// by-name registry — with the real binary, and reads the result off disk. A driver
// service does the verb once (guarded by a marker, so the interval's re-fires are
// harmless) against a target service that could not have produced the artifact on
// its own.

/// `afkd_trigger <name>` is exactly the `[t]` key: it routes a `ServiceControl::Fire`
/// to the named service's trigger. The target has a `none` trigger, so it fires only
/// when forced — `fired.log` existing at all proves the control crossed from the
/// driver's body into the supervisor and reached the target's `FireGate`.
#[test]
fn afkd_trigger_forces_a_run_of_a_none_service() {
    let dir = dir_with_config(
        r#"
        service target {
          trigger none
          run { run_cmd "echo fired >> fired.log" }
        }

        service driver {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f driven.marker" {
              run_cmd "touch driven.marker"
              afkd_trigger target
            }
          }
        }
        "#,
    );

    let out = run_observing(dir.path(), "fired.log");
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(read_trimmed(dir.path(), "fired.log"), "fired");
}

/// `afkd_stop self` (ADR-0052 §6/§7) **defers**: the in-flight fire finishes through
/// `cleanup`, then the queued `Stop` parks the service. The sentinel is `cleanup`'s
/// own marker, waited for *before* the `SIGINT` drain — under a broken dispatch it would
/// appear only at the drain, so the wait would time out. Once parked the service
/// stays parked: the tick count stops growing while the daemon still runs.
#[test]
fn afkd_stop_self_parks_the_service_after_its_cleanup() {
    let dir = dir_with_config(
        r#"
        service parker {
          trigger interval { every 100ms }
          run {
            run_cmd "echo tick >> ticks.log"
            afkd_stop self
          }
          cleanup { run_cmd "touch parked.marker" }
        }
        "#,
    );

    let child = spawn_headless(dir.path(), &[]);
    // `cleanup` ran without a quit having been asked for: the deferred `Stop` was
    // dispatched, drained the service, and parked it.
    let parked = wait_for(&dir.path().join("parked.marker"), Duration::from_secs(10));

    // A parked service does not re-fire. Sample the tick count across several interval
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
        parked,
        "`afkd_stop self` never parked the service; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(settled, later, "a parked service kept firing");
    assert!(
        !settled.is_empty(),
        "the fire that stopped itself still ran"
    );
}

/// `afkd_start <name>` re-arms a service parked `autostart false` — and arming re-runs
/// `init` (ADR-0026), so the target's `init` marker appearing proves the `Start`
/// reached the registry. The target's `run` is never reachable on its own (a `none`
/// trigger), so nothing else could have armed it.
#[test]
fn afkd_start_arms_a_service_parked_by_autostart_false() {
    let dir = dir_with_config(
        r#"
        service target {
          autostart false
          trigger none
          init { run_cmd "touch armed.marker" }
          run { run_cmd "true" }
        }

        service driver {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f driven.marker" {
              run_cmd "touch driven.marker"
              afkd_start target
            }
          }
        }
        "#,
    );

    let out = run_observing(dir.path(), "armed.marker");
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
}

/// `afkd_restart <name>` (ADR-0052 §5) stops the target and re-arms it **on the
/// `Stopped` edge**, inside the supervisor — the edge the interactive `r` key tracks
/// in its front-end `pending_restart` set, which a config step cannot reach. Arming
/// re-runs `init`, so a second `init` line proves the re-arm happened: a plain
/// `Stop`-then-`Start` would have lost the race against the `Start` guard.
#[test]
fn afkd_restart_stops_and_rearms_the_named_service() {
    let dir = dir_with_config(
        r#"
        service target {
          trigger none
          init { run_cmd "echo armed >> inits.log" }
          run { run_cmd "true" }
        }

        service driver {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f driven.marker" {
              run_cmd "touch driven.marker"
              afkd_restart target
            }
          }
        }
        "#,
    );

    let child = spawn_headless(dir.path(), &[]);
    let inits = dir.path().join("inits.log");
    // Two `init` lines: the boot arm, then the restart's re-arm.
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
        "`afkd_restart target` never re-armed the target; inits.log=\n{}\nstderr=\n{}",
        std::fs::read_to_string(&inits).unwrap_or_default(),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
}

/// ADR-0052 §4/§5a: a `wait true` step (the default when the operand names *another*
/// service) blocks until the supervisor confirms the target reached its terminal state.
/// So `afkd_stop db` followed by another step **orders** `db`'s `cleanup` before that
/// step — the whole point of the wait, and the thing fire-and-forget cannot promise.
///
/// The proof is a shared, append-only log: `db`'s `cleanup` writes `db-cleanup` and takes
/// a beat doing it; the driver writes `driver-after` on its very next step. With the wait
/// honoured, `db-cleanup` is always first. Without it the driver's next step would race
/// (and beat) the target's teardown.
#[test]
fn a_waiting_stop_orders_the_targets_cleanup_before_the_next_step() {
    let dir = dir_with_config(
        r#"
        service db {
          trigger none
          run { run_cmd "true" }
          cleanup { run_cmd "sleep 0.5; echo db-cleanup >> order.log" }
        }

        service driver {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f driven.marker" {
              run_cmd "touch driven.marker"
              afkd_stop db
              run_cmd "echo driver-after >> order.log"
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
    assert!(ordered, "order.log never gathered both lines");
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");

    let body = std::fs::read_to_string(dir.path().join("order.log")).unwrap_or_default();
    let lines: Vec<&str> = body.lines().collect();
    assert_eq!(
        lines,
        ["db-cleanup", "driver-after"],
        "the waiting stop ordered the target's cleanup before the driver's next step",
    );
}

/// ADR-0047 #8, end to end: a base name addresses the whole family, so an `afkd_stop bosse`
/// step in another service parks **all four** copies of `service bosse { instances 4 }` —
/// the miss this fixes was three of them running on, silently, with a satisfied narration.
///
/// The `wait true` default covers the whole family too, and that is what the ordering
/// proves: each copy's `cleanup` appends `parked-<index>` (`AFKD_INSTANCE`, ADR-0047 #5),
/// the driver appends `after` on its very next step, and a fan-in that answered on the
/// first copy would let `after` land in the middle.
#[test]
fn afkd_stop_of_a_base_parks_every_instance_copy() {
    let dir = dir_with_config(
        r#"
        service bosse {
          instances 4
          trigger interval { every 100ms }
          run { run_cmd "true" }
          cleanup { run_cmd "echo parked-$AFKD_INSTANCE >> parked.log" }
        }

        service deploy {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f driven.marker" {
              run_cmd "touch driven.marker"
              afkd_stop bosse
              run_cmd "echo after >> parked.log"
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
        "one `afkd_stop bosse` must park the base and every copy of it; log=\n{body}",
    );
    assert_eq!(
        tail,
        ["after"],
        "the wait returned only once every copy had settled; log=\n{body}",
    );
}

/// ADR-0052 §4: `timeout` bounds the wait, and on expiry the step **fails** — the same
/// fallible-step contract ADR-0033 gives `run_cmd`. The target's `cleanup` outlives the
/// bound, so the driver's step faults; the fire ends there (`never.marker` is not
/// written) and the daemon stays up and drains cleanly.
#[test]
fn a_wait_that_times_out_faults_the_step_and_the_daemon_survives() {
    let dir = dir_with_config(
        r#"
        service db {
          trigger none
          run { run_cmd "true" }
          cleanup { run_cmd "sleep 3; touch db-done.marker" }
        }

        service driver {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f driven.marker" {
              run_cmd "touch driven.marker"
              afkd_stop db { timeout 300ms }
              run_cmd "touch never.marker"
            }
          }
        }
        "#,
    );

    let child = spawn_headless(dir.path(), &[]);
    // The target's slow cleanup finishes long after the driver's bound elapsed.
    let done = wait_for(&dir.path().join("db-done.marker"), Duration::from_secs(15));

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(15));
    assert!(done, "the target's cleanup never finished");
    assert_eq!(
        out.status.code(),
        Some(0),
        "a faulted step downs the fire, not the daemon"
    );
    assert!(
        !dir.path().join("never.marker").exists(),
        "the timed-out step faulted, so the rest of the body was skipped",
    );
}

/// A service declaring **no** `init` and no `cleanup`, armed and then stopped through the
/// real binary, leaves no run dir at all. The supervisor calls `run_body` unconditionally
/// for both hooks, and each call used to mint a §5 run dir holding a 0-byte `run.log` and
/// nothing else — two per arm/stop cycle, which is every daemon start, every cold reload
/// and every operator `Start`/`Stop`.
///
/// `quiet` takes `trigger none` deliberately: with no fires, **every** dir under it would
/// be lifecycle litter, so `<state dir>/runs/quiet` not existing at all is an exact assertion
/// rather than a count. `keeper` beside it carries the other half of the contract — a
/// real `init` and a real `cleanup` still each get their dir, `run.log` and `trace.jsonl`.
#[test]
fn an_armed_then_stopped_service_with_no_lifecycle_bodies_leaves_no_run_dir() {
    let dir = dir_with_config(
        r#"
        service quiet {
          trigger none
          run { run_cmd "true" }
        }

        service keeper {
          init { run_cmd "echo INITMARK >> boot.log" }
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" {
              run_cmd "touch done.marker"
            }
          }
          cleanup { run_cmd "echo CLEANMARK >> boot.log" }
        }
        "#,
    );

    let out = run_observing(dir.path(), DONE);
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");

    // `quiet` was armed (the supervisor ran its empty `init`) and stopped (its empty
    // `cleanup`) and never fired, so the service segment was never created at all.
    let runs = runs_root(dir.path());
    assert!(
        !runs.join("quiet").exists(),
        "a service with no lifecycle bodies mints no run dir; `<state dir>/runs/quiet` holds {:?}",
        std::fs::read_dir(runs.join("quiet"))
            .map(|d| d.map(|e| e.unwrap().file_name()).collect::<Vec<_>>())
            .unwrap_or_default(),
    );

    // The keep half, existentially over `keeper`'s dirs (the 100ms interval fires an
    // unknown number of times): the arm and the stop each minted a dir whose `run.log`
    // carries the body's narration, and each of those two dirs also holds the
    // `trace.jsonl` its `run_cmd` node opened.
    let logs = run_logs(dir.path(), "keeper");
    for needle in ["INITMARK", "CLEANMARK"] {
        let dirs: Vec<&PathBuf> = logs
            .iter()
            .filter(|log| {
                std::fs::read_to_string(log)
                    .unwrap_or_default()
                    .contains(needle)
            })
            .collect();
        assert_eq!(
            dirs.len(),
            1,
            "exactly one run dir records {needle}; logs = {logs:?}",
        );
        let run_dir = dirs[0].parent().expect("a run.log sits inside its run dir");
        assert!(
            run_dir.join("trace.jsonl").is_file(),
            "…and its `run_cmd` node opened a trace there; {run_dir:?} holds {:?}",
            std::fs::read_dir(run_dir)
                .map(|d| d.map(|e| e.unwrap().file_name()).collect::<Vec<_>>())
                .unwrap_or_default(),
        );
    }
    // Both hooks really did run their bodies, not just their dirs.
    assert_eq!(read_trimmed(dir.path(), "boot.log"), "INITMARK\nCLEANMARK");
}

/// A **faulting** `init` is untouched by the empty-body guard: it still skips the drive
/// loop, still announces itself, and still leaves its run dir behind to read. `broken`'s
/// `cleanup` is empty, though, so the fault's dir is now the *only* one under it — the
/// count is what pins that the guard fires on emptiness and nothing else.
#[test]
fn a_faulting_init_skips_the_drive_loop_and_still_leaves_its_run_dir() {
    let dir = dir_with_config(
        r#"
        service broken {
          init { run_cmd "false" }
          trigger interval { every 100ms }
          run { run_cmd "touch never.marker" }
        }

        service driver {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" {
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let out = run_observing(dir.path(), DONE);
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        !dir.path().join("never.marker").exists(),
        "a faulted init skips the drive loop entirely",
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("init failed, skipping its work"),
        "the fault is announced; stderr=\n{stderr}",
    );

    let logs = run_logs(dir.path(), "broken");
    assert_eq!(
        logs.len(),
        1,
        "the faulted init's dir is kept, and the empty cleanup adds none; logs = {logs:?}",
    );
}

/// The reported leak, driven through the real binary: a `persist_runs false` service
/// bounced start → fire → stop used to leave two run dirs behind — the `init` body's and
/// the `cleanup` body's — because the opt-out governed trigger fires only. After the
/// graceful drain, the opted-out service has **no entry at all** under `<state dir>/runs/`,
/// while the `persist_runs true` control service beside it keeps its whole run tree, so
/// this pins the widened rule and the untouched default in one supervised run.
#[test]
fn a_persist_runs_false_bounce_leaves_no_run_tree_but_the_default_keeps_one() {
    let dir = dir_with_config(
        r#"
        service probe {
          persist_runs false
          init { run_cmd "echo armed >> $AFKD_SCRATCH_DIR/boot.log" }
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" {
              run_cmd "echo probed"
              run_cmd "touch done.marker"
            }
          }
          cleanup { run_cmd "pkill -TERM -f '[a]fkd-no-such-supervise.sh' || true" }
        }

        service keeper {
          init { run_cmd "echo armed >> $AFKD_SCRATCH_DIR/boot.log" }
          trigger none
          run { run_cmd "true" }
          cleanup { run_cmd "true" }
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
         `<state dir>/runs/` holds {:?}",
        std::fs::read_dir(&runs)
            .map(|d| d.map(|e| e.unwrap().file_name()).collect::<Vec<_>>())
            .unwrap_or_default(),
    );
    // The default is untouched: the control service's `init` dir (and its `run.log`) is
    // still there, so the reap is the opt-out's doing and not a blanket teardown.
    assert!(
        !run_logs(dir.path(), "keeper").is_empty(),
        "a persist_runs-true service still keeps its lifecycle run dirs",
    );
}

/// The `persist_runs false` scratch relocation, end to end through the real binary: an
/// opted-out service runs **out of `$TMPDIR`** and touches `<state dir>/runs/` for exactly one
/// thing — the run that faulted.
///
/// `probe` records the `$AFKD_SCRATCH_DIR` of every fire, then a one-shot guarded block
/// writes a proof into that scratch and faults. The `touch done.marker` after the block is
/// unreachable on the faulting fire (a fault ends the body), so `DONE` only appears on a
/// **later** fire — a happens-after barrier for the faulted fire having fully ended,
/// relocation included, with no reliance on drain timing. `keeper` beside it is the
/// untouched default.
#[test]
fn a_persist_runs_false_service_runs_out_of_tmpdir_and_persists_only_its_fault() {
    let dir = dir_with_config(
        r#"
        service probe {
          persist_runs false
          trigger interval { every 100ms }
          run {
            run_cmd "printf '%s\n' \"$AFKD_SCRATCH_DIR\" >> scratch-paths.txt"
            if run_cmd "test ! -f fired.marker" {
              run_cmd "touch fired.marker"
              run_cmd "printf 'supervise.sh exited 1\n' > \"$AFKD_SCRATCH_DIR/proof\""
              run_cmd "false"
            }
            run_cmd "touch done.marker"
          }
        }

        service keeper {
          init { run_cmd "echo armed >> $AFKD_SCRATCH_DIR/boot.log" }
          trigger none
          run { run_cmd "true" }
          cleanup { run_cmd "true" }
        }
        "#,
    );

    // The OS temp dir the opted-out service's ephemeral scratch anchors on, pinned into
    // the test's own tree (per-child env, so no `set_var` race with a parallel test).
    let tmp = dir.path().join("tmp");
    let out = run_observing_with_env(dir.path(), &[("TMPDIR", &tmp.display().to_string())], DONE);
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");

    // Every fire ran out of `<temp>/afkd/runs/probe/`, so nothing live ever sat on
    // the persistent tree. Read from inside the fires, not inferred from the leftovers.
    let ephemeral = tmp.join("afkd").join("runs").join("probe");
    let recorded = std::fs::read_to_string(dir.path().join("scratch-paths.txt"))
        .expect("each fire recorded the scratch dir it ran in");
    assert!(
        recorded.lines().count() >= 2,
        "the barrier implies a second fire ran; recorded:\n{recorded}",
    );
    for path in recorded.lines() {
        assert!(
            std::path::Path::new(path).starts_with(&ephemeral),
            "a fire ran outside the ephemeral base {ephemeral:?}: {path:?}",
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

    // The successful fires reaped themselves and the last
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
        "a persist_runs-true service still keeps its whole run tree",
    );
    assert!(
        !tmp.join("afkd").join("runs").join("keeper").exists(),
        "…and never minted anything under the temp anchor",
    );
}
