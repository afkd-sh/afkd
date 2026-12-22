//! End-to-end **service-run** tests: spawn the real headless `afkd` binary against
//! a live service config and prove the supervisor runs a trigger, executes the
//! `on_run` slot, and produces observable side effects on disk — then drains
//! gracefully (exit 0) on a single interrupt. Every config uses the sentinel-guard idiom
//! documented in `common`, so assertions are invariant to how many times the trigger runs.
//!
//! Scope: the `daily` and `hourly` wall-clock triggers, run deterministically via the
//! `AFKD_FAKE_NOW` now-override seam so no real wall time passes: across a spring-forward,
//! and only on the weekdays their `day` names, in their `timezone`, a weekday read in code
//! comparing equal to the `time.Weekday` constant a `day` is set to; and a config that
//! confines only through `jailed` — nested under `with env.vars`/`with git.worktree`/
//! `parallel`, two proc levels down inside a `for` loop, and as `parallel`'s branches —
//! still getting a confinement backend through the whole binary.

use crate::common::*;

/// A `daily` target just after a spring-forward runs at its real instant, through the whole
/// binary. The system zone is central Europe's POSIX rule, and the fake now is
/// `2027-03-28T00:59:59Z`, 01:59:59 CET: the clock jumps to 03:00 CEST one second later, so
/// the `03:00` target is a one-second wait, not the hour and a second its civil minutes
/// count. The pinned now never moves, so a trigger that counted civil minutes would wait in
/// capped steps forever and the sentinel would never appear.
#[test]
fn a_daily_target_after_a_spring_forward_runs_at_its_real_instant() {
    let dir = dir_with_config(
        r#"import "afkd"; import "svc:daily"

nightly :: service(daily) {
  at "03:00"

  on_run proc(run: afkd.Run) {
    match sh("test ! -f done.marker") {
      Ok(_) => {
        $ echo ran > result.txt
        $ touch done.marker
      }
      Err(_) => { }
    }
  }
}
"#,
    );

    let out = run_observing_with_env(
        dir.path(),
        &[
            ("TZ", "CET-1CEST,M3.5.0,M10.5.0/3"),
            ("AFKD_FAKE_NOW", "2027-03-28T00:59:59Z"),
        ],
        DONE,
    );

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(read_trimmed(dir.path(), "result.txt"), "ran");
}

/// `day` gates `daily` and `hourly` alike, through the whole binary, and a weekday read in
/// code is the `time.Weekday` a `day` setting names. The fake now is `2026-06-24T12:59:59Z`,
/// a Wednesday one second before both the `13:00` and the `:00` boundary in UTC, so all four
/// services reach a target on the same tick: the two set to Wednesday run, and the two set to
/// Thursday wait for it. `daily_wed`'s `day` is the constant `MIDWEEK`, and its code compares
/// the day `time.weekday` reads with that same constant, a member and a member in full. The
/// sentinel writer sleeps a second first, so a Thursday service that wrongly fired on that
/// tick has had time to leave its file.
///
/// The daemon's zone differs from the services' `timezone`: there the instant is 18:29:59,
/// still a Wednesday, so `time.weekday` reads `Wed`, while a `daily` or `hourly` service that
/// ignored its `timezone "UTC"` would be on neither its `13:00` nor its `:00` boundary and
/// would miss the tick.
#[test]
fn daily_and_hourly_run_only_on_their_day() {
    let dir = dir_with_config(
        r#"import "afkd"; import "std:bool"; import "std:str"; import "std:time"; import "svc:daily"; import "svc:hourly"

MIDWEEK :: time.Weekday.Wed

daily_wed :: service(daily) {
  at       "13:00"
  day      MIDWEEK
  timezone "UTC"

  on_run proc(run: afkd.Run) {
    match sh("test ! -f done.marker") {
      Ok(_) => {
        today := time.weekday(time.now())
        $ echo #{str.from_enum(today)} #{bool.to_str(today == MIDWEEK)} #{bool.to_str(today == Wed)} #{bool.to_str(today != time.Weekday.Thu)} 水曜 ✓ > daily-wed.txt
        $ sleep 1
        $ touch done.marker
      }
      Err(_) => { }
    }
  }
}

hourly_wed :: service(hourly) {
  at       ":00"
  day      Wed
  timezone "UTC"

  on_run proc(run: afkd.Run) {
    $ echo 水曜 ✓ > hourly-wed.txt
  }
}

daily_thu :: service(daily) {
  at       "13:00"
  day      Thu
  timezone "UTC"

  on_run proc(run: afkd.Run) {
    $ echo 木曜 ✗ > daily-thu.txt
  }
}

hourly_thu :: service(hourly) {
  at       ":00"
  day      time.Weekday.Thu
  timezone "UTC"

  on_run proc(run: afkd.Run) {
    $ echo 木曜 ✗ > hourly-thu.txt
  }
}
"#,
    );

    let out = run_observing_with_env(
        dir.path(),
        &[
            ("TZ", "IST-5:30"),
            ("AFKD_FAKE_NOW", "2026-06-24T12:59:59Z"),
        ],
        DONE,
    );

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(
        read_trimmed(dir.path(), "daily-wed.txt"),
        "Wed true true true 水曜 ✓"
    );
    assert_eq!(read_trimmed(dir.path(), "hourly-wed.txt"), "水曜 ✓");
    for name in ["daily-thu.txt", "hourly-thu.txt"] {
        assert!(
            !dir.path().join(name).exists(),
            "a Thursday service ran on a Wednesday: {name}"
        );
    }
}

/// A **4-level** nest, `with env.vars > with git.worktree("HEAD") >
/// jailed locked > parallel`, composes through the whole binary. The overlay is
/// outermost (a pure binding push, no spawn) and the worktree next, so the
/// unconfined `git` spawn that cuts the worktree copy sits *inside* the overlay but
/// *outside* the sandbox: cutting the copy is not itself confined. This exercises the
/// nesting/scoping path, not `bwrap` semantics (that is `live_bwrap_confinement.rs`'s
/// job).
///
/// Because the inner parallel writes land in the throwaway worktree copy (torn
/// down), the binding cannot be proven by reading a value from the main dir — so the
/// proof is **behavioural**: each innermost `$` line is `test "$K" = v &&
/// echo … > …`. If `$K` were unset/wrong, `test` exits non-zero, `&&` short-circuits,
/// the `$` line faults, the fault propagates up through parallel → sandbox →
/// worktree → env, the sequence aborts **before** `touch done.marker`, `DONE` never
/// appears, and `run_observing` panics on the sentinel timeout — so this test cannot
/// pass with the binding silently absent. `DONE`'s appearance therefore carries
/// double duty: clean unwind of the whole stack **and** the binding reaching the
/// innermost confined command. The writes staying out of the main checkout prove the
/// worktree wrapped the sandbox wrapped the fan-out.
///
/// Gated (loud-skip, in this order) on `git_available` (worktree needs `HEAD`),
/// `bwrap_available`, and the `sandbox_confinement_usable` preflight (which also
/// skips when `bwrap` is present but user namespaces are denied), so a git-less /
/// bwrap-less / userns-denied host stays green.
// Proves that a `jailed` block nested under a worktree and an
// overlay confines a parallel fan-out that still sees the overlay.
#[test]
fn env_worktree_sandbox_and_parallel_nest_four_levels_deep() {
    if !git_available() {
        eprintln!("skipping: `git` not on PATH (git.worktree needs HEAD)");
        return;
    }
    if !bwrap_available() {
        eprintln!("skipping: `bwrap` not on PATH (jailed needs a confiner)");
        return;
    }
    if !sandbox_confinement_usable() {
        eprintln!("skipping: confined runs cannot execute here (user namespaces denied?)");
        return;
    }

    let dir = dir_with_config(
        r#"import "afkd"; import "std:env"; import "std:git"; import "svc:interval"

locked :: jail {
  network   []
  read_only [ "/usr", "/etc" ]
}

worker :: service(interval) {
  every 100ms

  on_run proc(run: afkd.Run) {
    match sh("test ! -f done.marker") {
      Ok(_) => {
        $ echo outside > outside.txt
        with env.vars({ K: "v" }) {
          with git.worktree("HEAD") {
            jailed locked {
              parallel {
                $ test "$K" = v && echo a > a.txt
                $ test "$K" = v && echo b > b.txt
              }
            }
          }
        }
        $ touch done.marker
      }
      Err(_) => { }
    }
  }
}
"#,
    );
    git_init_repo(dir.path());

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    // The slot ran at the outer level (before the nest).
    assert_eq!(read_trimmed(dir.path(), "outside.txt"), "outside");
    // `DONE` (touched *outside* the worktree, after the nest) is `run_observing`'s
    // sentinel: its presence proves the whole 4-level stack unwound without fault —
    // and, via the `test "$K" = v` gate on the innermost runs, that the binding
    // reached the confined command (a wrong/absent `$K` would have faulted the
    // sequence before this touch).
    assert!(
        dir.path().join(DONE).exists(),
        "every nested scope completed and the binding reached the innermost command"
    );
    // The parallel writes landed inside the throwaway worktree copy (torn down), not
    // the main checkout — proving worktree isolation held under the deeper nest.
    assert!(
        !dir.path().join("a.txt").exists(),
        "`a.txt` stayed inside the worktree copy, absent from the main checkout"
    );
    assert!(
        !dir.path().join("b.txt").exists(),
        "`b.txt` stayed inside the worktree copy, absent from the main checkout"
    );
}

/// A jail pushed in the service's `on_run` confines commands that live **two proc
/// levels below** it, on **each pass** of a `for` loop around it — the selfdev shape
/// (`on_run → for → jailed locked → orchestrator() → phase_{a,b}()`). The jail rides in
/// `ctx`, and a proc runs in its caller's context (reference §6.5), so the phase `$` lines
/// must be confined even though the `jailed` block is two call levels up, and every
/// iteration pushes a *fresh* one. Distinct from the nesting test above (which nests
/// *scope* constructs); here the proc call is the propagation seam.
///
/// Each phase does a **permitted** write (a line appended to `phase_{a,b}.log` in the
/// confined read-write cwd) and a **leak probe** to a host-created out-of-grant absolute
/// path (`{leak}/phase_{a,b}.leak`, each `… 2>/dev/null || true` so the `$` line
/// still exits 0 — isolating the assertion to the on-disk effect, not the exit
/// status). Two lines in each log prove both proc calls ran two levels deep on both
/// iterations; the `.leak` files **absent** prove the confinement reached those phase
/// commands — the discriminating observable an *unconfined* run would land, where a bare
/// `read_only` write (which also fails unconfined) would not discriminate.
///
/// `work_dir` is **absolute** (a confined spawn binds only absolute paths, so the
/// confined body needs an absolute writable cwd), so this test builds its home dir
/// by hand — like `e2e_service_sandbox::service_sandbox_property_confines_…` —
/// rather than through `dir_with_config`, which cannot bake the temp path into the
/// config in time. Gated (loud-skip, in this order) on `bwrap_available` then the
/// `sandbox_confinement_usable` preflight (which also skips when `bwrap` is present
/// but user namespaces are denied); **no** `git_available` — there is no worktree
/// here — so a bwrap-less / userns-denied host stays green.
// Proves that a `jailed` block confines the commands of procs it
// calls two levels down, on every loop pass.
#[test]
fn a_jail_confines_commands_two_proc_levels_deep_on_every_loop_pass() {
    if !bwrap_available() {
        eprintln!("skipping: `bwrap` not on PATH (jailed needs a confiner)");
        return;
    }
    if !sandbox_confinement_usable() {
        eprintln!("skipping: confined runs cannot execute here (user namespaces denied?)");
        return;
    }

    let home = tempfile::TempDir::new().expect("home dir");
    let afkd = config_dir(home.path());
    std::fs::create_dir_all(&afkd).expect("mk the config dir");
    // The service working dir (granted read-write by the `locked` jail) — absolute so the
    // confiner can bind it, and the cwd where the confined phase writes land.
    let work = home.path().join("work");
    std::fs::create_dir_all(&work).expect("mk work");
    // An out-of-grant zone: created on the host so a leak would be visible, but never
    // named in the policy and not bound — so every confined write to it must fail.
    let leak = home.path().join("leakzone");
    std::fs::create_dir_all(&leak).expect("mk leakzone");

    // The `on_run` once-guard keeps the logs' line counts stable across however many
    // times the 200ms interval runs: only the first run enters the loop.
    let config = format!(
        r#"import "afkd"; import "svc:interval"

locked :: jail {{
  network    []
  read_only  [ "/usr", "/etc" ]
  read_write [ "{work}" ]
}}

phase_a :: proc() {{
  $ echo x >> phase_a.log; ( touch '{leak}/phase_a.leak' ) 2>/dev/null || true
}}

phase_b :: proc() {{
  $ echo x >> phase_b.log; ( touch '{leak}/phase_b.leak' ) 2>/dev/null || true
}}

orchestrator :: proc() {{
  phase_a()
  phase_b()
}}

worker :: service(interval) {{
  every 200ms

  work_dir "{work}"

  on_run proc(run: afkd.Run) {{
    match sh("test ! -f done.marker") {{
      Ok(_) => {{
        for _ in 0..<2 {{
          jailed locked {{
            orchestrator()
          }}
        }}
        $ touch done.marker
      }}
      Err(_) => {{ }}
    }}
  }}
}}
"#,
        work = work.display(),
        leak = leak.display(),
    );
    std::fs::write(daemon_afk(home.path()), &config).expect("write config");

    // `done.marker` lands in the absolute `work` dir (i.e. `work/done.marker`
    // relative to the home cwd); its appearance means the whole loop unwound cleanly.
    let out = run_observing(home.path(), "work/done.marker");

    assert_eq!(
        out.status.code(),
        Some(0),
        "graceful drain exits 0; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Each phase appended a line on each pass → the orchestrator ran both proc calls, two
    // proc levels deep, on both iterations.
    for log in ["phase_a.log", "phase_b.log"] {
        assert_eq!(
            read_trimmed(&work, log).lines().count(),
            2,
            "`{log}` gained a line on each iteration"
        );
    }

    // No phase's out-of-grant probe succeeded → the confinement pushed at the
    // `on_run`-level `jailed` reached the phase commands two proc levels
    // below it on every iteration (an unconfined run *would* land these).
    for leaked in ["phase_a.leak", "phase_b.leak"] {
        assert!(
            !leak.join(leaked).exists(),
            "an out-of-grant write leaked (`{leaked}`) — the sandbox did not reach the phase"
        );
    }
}

/// **`parallel` holding a `jailed` block per branch, two *distinct*
/// policies**: each branch is confined under its **own** policy, granting a
/// **different** absolute writable zone. This case pushes *two* confinements
/// concurrently (the sandbox tests above push at most one at a time), so
/// it also proves the per-branch confinement setup is thread-safe.
///
/// Each branch does a **permitted** write into *its own* granted zone
/// (`{zone_x}/own_x.ok`) and a **leak probe** into the *other* policy's zone
/// (`{zone_y}/cross_x.leak`, each `… 2>/dev/null || true` so the `$` line still
/// exits 0 — isolating the assertion to the on-disk effect, not the exit status).
/// The discriminator rules out **both** counterfactuals the interpretation names:
///
/// - Both `own_*.ok` present ⇒ each branch ran under a policy that grants *its own*
///   path — impossible under a single **shared** policy (one zone would be ungranted).
/// - Both `cross_*.leak` absent ⇒ confinement was active per-policy — impossible
///   for an **unconfined** run (branch a would reach b's zone and vice versa).
///
/// A confined spawn binds only **absolute** paths, so this test hand-builds its home
/// with an absolute `work_dir` (a relative/default one silently no-ops under
/// confinement) and absolute grant zones — the shape of
/// `a_jail_confines_commands_two_proc_levels_deep_on_every_loop_pass` (200ms interval,
/// config via `format!`). Gated (loud-skip, in this order) on
/// `bwrap_available` then the `sandbox_confinement_usable` preflight (which also skips
/// when `bwrap` is present but user namespaces are denied); **no** `git_available` —
/// there is no worktree here — so a bwrap-less / userns-denied host stays green.
// Proves that two concurrent branches each confine to their own
// policy.
#[test]
fn parallel_branches_are_sandboxes_two_distinct_policies() {
    if !bwrap_available() {
        eprintln!("skipping: `bwrap` not on PATH (jailed needs a confiner)");
        return;
    }
    if !sandbox_confinement_usable() {
        eprintln!("skipping: confined runs cannot execute here (user namespaces denied?)");
        return;
    }

    let home = tempfile::TempDir::new().expect("home dir");
    let afkd = config_dir(home.path());
    std::fs::create_dir_all(&afkd).expect("mk the config dir");
    // The service working dir — absolute so the confiner can bind it, and the cwd
    // where the post-block `done.marker` lands.
    let work = home.path().join("work");
    std::fs::create_dir_all(&work).expect("mk work");
    // Each policy grants exactly one of these absolute zones read-write. A branch's
    // permitted write must land in its **own** zone; its leak probe into the **other**
    // zone must fail because that zone is granted only to the sibling's policy.
    let zone_a = home.path().join("zone_a");
    std::fs::create_dir_all(&zone_a).expect("mk zone_a");
    let zone_b = home.path().join("zone_b");
    std::fs::create_dir_all(&zone_b).expect("mk zone_b");

    // The `on_run` once-guard keeps the marker set idempotent across however many
    // times the 200ms interval runs: only the first run enters the parallel sandbox nest.
    let config = format!(
        r#"import "afkd"; import "svc:interval"

pol_a :: jail {{
  network    []
  read_only  [ "/usr", "/etc" ]
  read_write [ "{zone_a}" ]
}}

pol_b :: jail {{
  network    []
  read_only  [ "/usr", "/etc" ]
  read_write [ "{zone_b}" ]
}}

worker :: service(interval) {{
  every 200ms

  work_dir "{work}"

  on_run proc(run: afkd.Run) {{
    match sh("test ! -f done.marker") {{
      Ok(_) => {{
        parallel {{
          jailed pol_a {{
            $ touch '{zone_a}/own_a.ok'; ( touch '{zone_b}/cross_a.leak' ) 2>/dev/null || true
          }}
          jailed pol_b {{
            $ touch '{zone_b}/own_b.ok'; ( touch '{zone_a}/cross_b.leak' ) 2>/dev/null || true
          }}
        }}
        $ touch done.marker
      }}
      Err(_) => {{ }}
    }}
  }}
}}
"#,
        work = work.display(),
        zone_a = zone_a.display(),
        zone_b = zone_b.display(),
    );
    std::fs::write(daemon_afk(home.path()), &config).expect("write config");

    // `done.marker` lands in the absolute `work` dir (i.e. `work/done.marker` relative
    // to the home cwd); its appearance means both confined branches joined and unwound.
    let out = run_observing(home.path(), "work/done.marker");

    assert_eq!(
        out.status.code(),
        Some(0),
        "graceful drain exits 0; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Each branch's permitted write into its **own** granted zone landed → each ran
    // under a policy granting *its* path (impossible under one shared policy).
    assert!(
        zone_a.join("own_a.ok").exists(),
        "branch a's permitted write into its own granted zone landed"
    );
    assert!(
        zone_b.join("own_b.ok").exists(),
        "branch b's permitted write into its own granted zone landed"
    );
    // Neither branch's cross-probe into the *other* policy's zone landed → confinement
    // was active per-policy (an unconfined run *would* reach across).
    assert!(
        !zone_b.join("cross_a.leak").exists(),
        "branch a leaked into branch b's zone — it was not confined to pol_a"
    );
    assert!(
        !zone_a.join("cross_b.leak").exists(),
        "branch b leaked into branch a's zone — it was not confined to pol_b"
    );
}
