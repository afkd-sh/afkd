//! End-to-end **service-run** tests: spawn the real headless `afkd` binary against
//! a live service config and prove the supervisor runs a trigger, executes the
//! `on_run` slot, and produces observable side effects on disk — then drains
//! gracefully (exit 0) on a single interrupt. Every config uses the sentinel-guard idiom
//! documented in `common`, so assertions are invariant to how many times the trigger runs.
//!
//! Scope: a `daily` wall-clock trigger, run deterministically via the `AFKD_FAKE_NOW`
//! now-override seam so no real wall time passes, on a plain day and across a
//! spring-forward; `daily` and `hourly` running only on the
//! weekdays their `day` names; a weekday read in code compared with the `time.Weekday`
//! constant a `day` is set to; and a config that confines only through
//! `jailed` — nested under `with env.vars`/`with git.worktree`/`parallel`, two proc
//! levels down, wrapped in a `for` loop, and as `parallel`'s branches — still getting a
//! confinement backend through the whole binary.

use crate::common::*;

/// A `daily` trigger runs on its scheduled day boundary, driven end-to-end
/// through the whole binary. The `AFKD_FAKE_NOW` seam pins the civil "now" to
/// `2026-06-24T12:59:59Z` — one second before the `13:00` UTC target (minute-of-day
/// 779, 59s in; target 780 ⇒ `reaching(1s)`, verified against `schedule.rs`). The
/// drive loop waits ~1s on the *real* monotonic clock, then runs, so the run is
/// driven by the overridden civil time landing on the daily `at` boundary with zero
/// dependence on the suite's real time-of-day. `2026-06-24` is a Wednesday (in
/// `Weekday::ALL`) and `UTC` is DST-free, so the run instant is unambiguous everywhere.
#[test]
fn daily_trigger_runs_on_the_scheduled_day_boundary() {
    let dir = dir_with_config(
        r#"import "afkd"; import "svc:daily"

worker :: service(daily) {
  at       [ "13:00" ]
  timezone "UTC"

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

    let out = run_observing_bare_at(dir.path(), DONE, "2026-06-24T12:59:59Z");

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(read_trimmed(dir.path(), "result.txt"), "ran");
}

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

/// `day` gates `daily` and `hourly` alike, through the whole binary. The fake now is
/// `2026-06-24T12:59:59Z`, a Wednesday one second before both the `13:00` and the `:00`
/// boundary, so all four services reach a target on the same tick: the two on `day Wed` run,
/// and the two on `day Thu` wait for Thursday. The sentinel writer sleeps a second first, so
/// a Thursday service that wrongly fired on that tick has had time to leave its file.
#[test]
fn daily_and_hourly_run_only_on_their_day() {
    let dir = dir_with_config(
        r#"import "afkd"; import "svc:daily"; import "svc:hourly"

daily_wed :: service(daily) {
  at       "13:00"
  day      Wed
  timezone "UTC"

  on_run proc(run: afkd.Run) {
    match sh("test ! -f done.marker") {
      Ok(_) => {
        $ echo 水曜 ✓ > daily-wed.txt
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
  day      Thu
  timezone "UTC"

  on_run proc(run: afkd.Run) {
    $ echo 木曜 ✗ > hourly-thu.txt
  }
}
"#,
    );

    let out = run_observing_bare_at(dir.path(), DONE, "2026-06-24T12:59:59Z");

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(read_trimmed(dir.path(), "daily-wed.txt"), "水曜 ✓");
    assert_eq!(read_trimmed(dir.path(), "hourly-wed.txt"), "水曜 ✓");
    for name in ["daily-thu.txt", "hourly-thu.txt"] {
        assert!(
            !dir.path().join(name).exists(),
            "a `day Thu` service ran on a Wednesday: {name}"
        );
    }
}

/// A weekday read in code is the `time.Weekday` a `day` setting names, through the whole
/// binary. The daemon's zone is UTC and the fake now `2026-06-24T12:59:59Z`, a Wednesday one
/// second before the `13:00` and `:00` boundaries. The `daily` service's `day` is the constant
/// `MIDWEEK`, so it runs, and its code compares the day `time.weekday` reads with that same
/// constant, a member and a member in full. The `hourly` one is set to `time.Weekday.Thu` and
/// waits for Thursday; the sentinel writer sleeps a second first, so had it fired on that
/// tick, its file would be there.
#[test]
fn a_weekday_read_in_code_is_the_day_its_setting_names() {
    let dir = dir_with_config(
        r#"import "afkd"; import "std:bool"; import "std:str"; import "std:time"; import "svc:daily"; import "svc:hourly"

MIDWEEK :: time.Weekday.Wed

payroll :: service(daily) {
  at       "13:00"
  day      MIDWEEK
  timezone "UTC"

  on_run proc(run: afkd.Run) {
    match sh("test ! -f done.marker") {
      Ok(_) => {
        today := time.weekday(time.now())
        $ echo #{str.from_enum(today)} #{bool.to_str(today == MIDWEEK)} #{bool.to_str(today == Wed)} #{bool.to_str(today != time.Weekday.Thu)} 水曜 ✓ > result.txt
        $ sleep 1
        $ touch done.marker
      }
      Err(_) => { }
    }
  }
}

timesheets :: service(hourly) {
  at       ":00"
  day      time.Weekday.Thu
  timezone "UTC"

  on_run proc(run: afkd.Run) {
    $ echo 木曜 ✗ > thu.txt
  }
}
"#,
    );

    let out = run_observing_with_env(
        dir.path(),
        &[("TZ", "UTC0"), ("AFKD_FAKE_NOW", "2026-06-24T12:59:59Z")],
        DONE,
    );

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(
        read_trimmed(dir.path(), "result.txt"),
        "Wed true true true 水曜 ✓"
    );
    assert!(
        !dir.path().join("thu.txt").exists(),
        "a service set to time.Weekday.Thu ran on a Wednesday"
    );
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
/// levels below** it — the selfdev shape (`on_run → jailed locked →
/// orchestrator() → phase_{a,b}()`). The jail rides in `ctx`, and a proc runs in
/// its caller's context (reference §6.5), so the phase `$` lines must be confined even
/// though the `jailed` block is two call levels up. Distinct from the nesting tests
/// above (which nest *scope* constructs); here the proc call is the propagation seam.
///
/// Each phase does a **permitted** write (`phase_{a,b}.ok` into the confined
/// read-write cwd) and a **leak probe** to a host-created out-of-grant absolute
/// path (`{leak}/phase_{a,b}.leak`, each `… 2>/dev/null || true` so the `$` line
/// still exits 0 — isolating the assertion to the on-disk effect, not the exit
/// status). The `.ok` markers present prove the composition ran both
/// proc calls two levels deep; the `.leak` files **absent** prove the
/// confinement reached those phase commands — the discriminating observable an
/// *unconfined* run would land, where a bare `read_only` write (which also fails
/// unconfined) would not discriminate.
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
// calls two levels down.
#[test]
fn with_sandbox_confines_commands_two_proc_levels_deep() {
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

    // The `on_run` once-guard keeps the marker set idempotent across however many
    // times the 200ms interval runs: only the first run enters the sandbox nest.
    let config = format!(
        r#"import "afkd"; import "svc:interval"

locked :: jail {{
  network    []
  read_only  [ "/usr", "/etc" ]
  read_write [ "{work}" ]
}}

phase_a :: proc() {{
  $ touch phase_a.ok; ( touch '{leak}/phase_a.leak' ) 2>/dev/null || true
}}

phase_b :: proc() {{
  $ touch phase_b.ok; ( touch '{leak}/phase_b.leak' ) 2>/dev/null || true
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
        jailed locked {{
          orchestrator()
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
    // relative to the home cwd); its appearance means the whole `jailed` nest
    // completed and unwound cleanly.
    let out = run_observing(home.path(), "work/done.marker");

    assert_eq!(
        out.status.code(),
        Some(0),
        "graceful drain exits 0; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Both phase writes landed → the orchestrator ran both proc calls, i.e. the
    // composition executed two proc levels deep.
    for marker in ["phase_a.ok", "phase_b.ok"] {
        assert!(
            work.join(marker).exists(),
            "the phase write `{marker}` landed (composition ran two proc levels deep)"
        );
    }

    // No phase's out-of-grant probe succeeded → the confinement pushed at the
    // `on_run`-level `jailed` reached the phase commands two proc levels
    // below it (an unconfined run *would* land these).
    for leaked in ["phase_a.leak", "phase_b.leak"] {
        assert!(
            !leak.join(leaked).exists(),
            "an out-of-grant write leaked (`{leaked}`) — the sandbox did not reach the phase"
        );
    }
}

/// T-D — `for _ in 0..<2` wrapping **`jailed locked`**: each iteration pushes a *fresh*
/// sandbox and runs a confined command inside it. This is the per-iteration
/// fresh-sandbox-push path — the existing sandbox
/// tests enter the sandbox exactly **once**, never in a loop. Two observables
/// discriminate a per-iteration push:
///
/// - **Entered twice**: `count.txt` is appended inside the confined read-write cwd
///   (`work`, which persists), so it must have **2** lines.
/// - **Confinement held each pass**: the out-of-grant `{leak}/x.leak` probe (each
///   `… 2>/dev/null || true`, so the `$` line still exits 0 — isolating the
///   assertion to the on-disk effect) must **not** land. An *unconfined* run would
///   land it; its absence together with the 2-line count proves the sandbox was
///   pushed and active on both iterations.
///
/// A confined spawn binds only **absolute** paths, so this test hand-builds its home
/// with an absolute `work_dir` (a relative/default one silently no-ops under
/// confinement) — the shape of `with_sandbox_confines_commands_two_proc_levels_deep`
/// (absolute `work_dir`, an out-of-grant absolute leak dir, 200ms interval, config
/// via `format!`). Gated (loud-skip, in this order) on
/// `bwrap_available` then the `sandbox_confinement_usable` preflight (which also skips
/// when `bwrap` is present but user namespaces are denied); **no** `git_available` —
/// there is no worktree here — so a bwrap-less / userns-denied host stays green.
// Proves that each loop pass pushes a fresh, active sandbox.
#[test]
fn for_wraps_sandbox_each_iteration() {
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
    // confiner can bind it, and the cwd where the confined per-iteration writes land.
    let work = home.path().join("work");
    std::fs::create_dir_all(&work).expect("mk work");
    // An out-of-grant zone: created on the host so a leak would be visible, but never
    // named in the policy and not bound — so every confined write to it must fail.
    let leak = home.path().join("leakzone");
    std::fs::create_dir_all(&leak).expect("mk leakzone");

    // The `on_run` once-guard keeps the count stable across however many times the
    // 200ms interval runs: only the first run enters the `for`-wrapped sandbox nest.
    let config = format!(
        r#"import "afkd"; import "svc:interval"

locked :: jail {{
  network    []
  read_only  [ "/usr", "/etc" ]
  read_write [ "{work}" ]
}}

worker :: service(interval) {{
  every 200ms

  work_dir "{work}"

  on_run proc(run: afkd.Run) {{
    match sh("test ! -f done.marker") {{
      Ok(_) => {{
        for _ in 0..<2 {{
          jailed locked {{
            $ echo x >> count.txt; ( touch '{leak}/x.leak' ) 2>/dev/null || true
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

    // Appended inside the confined cwd on each pass → 2 lines proves the sandbox was
    // entered on both iterations.
    let lines = read_trimmed(&work, "count.txt").lines().count();
    assert_eq!(
        lines, 2,
        "the confined append ran on both iterations (a fresh sandbox pushed each pass)"
    );
    // The out-of-grant probe never landed → the confinement held on every iteration
    // (an unconfined run *would* land it).
    assert!(
        !leak.join("x.leak").exists(),
        "an out-of-grant write leaked — the sandbox was not active on some iteration"
    );
}

/// T-F — **`parallel` holding a `jailed` block per branch, two *distinct*
/// policies**: each branch is confined under its **own** policy, granting a
/// **different** absolute writable zone. This is the first e2e case pushing *two*
/// confinements concurrently (existing sandbox tests push at most one at a time), so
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
/// `with_sandbox_confines_commands_two_proc_levels_deep` (200ms interval, config via
/// `format!`). Gated (loud-skip, in this order) on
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
