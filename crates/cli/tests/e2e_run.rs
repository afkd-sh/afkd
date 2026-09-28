//! End-to-end **service-run** tests: spawn the real headless `afkd` binary against
//! a live service config and prove the supervisor fires a trigger, executes the
//! `on_trigger` steps, and produces observable side effects on disk — then
//! drains gracefully (exit 0) on a single interrupt.
//!
//! These cover the step language exercised through the *whole* binary
//! (config → load → build_services → supervisor → trigger → interpreter →
//! spawn chokepoint), complementing the deterministic seam-level unit tests in
//! `afkd-engine`. Every config uses the sentinel-guard idiom documented in
//! `common`, so assertions are invariant to how many times the interval fires.
//!
//! Scope: `interval`, `run_cmd`, `times`, `if`, `break`, `in_parallel`, `sleep`,
//! the `daily`/`hourly` wall-clock triggers (fired deterministically via the
//! `AFKD_FAKE_NOW` now-override seam so no real wall time passes), and the
//! `in_env`/`in_worktree`/`in_sandbox`/`in_parallel` scoping constructs **nested
//! together**, each proven **wrapped in a `times` loop** (so the per-iteration
//! scope setup/teardown is re-entered every pass, not only once), and — the inverse —
//! `in_parallel` proven **holding container steps as its branches** (each branch's
//! per-branch scope set up, run, and torn down independently while the block joins)
//! (no `run_agent`, no bundled skill).

mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::*;

/// T1 — the headline proof: an interval-triggered service actually executes a
/// command and writes a file. (The guard makes the single write stable.)
///
/// Kept alongside its near-twin `bare_invocation_runs_the_default_config` (same
/// config, same invocation today): this one is the anchor
/// `docs/test-coverage-matrix.md` cites in five rows — `service` def, `on_trigger`,
/// `run_cmd`, `if`, and `interval` — which its twin is not.
#[test]
fn interval_service_performs_observable_work() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" {
              run_cmd "echo fired > result.txt"
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(read_trimmed(dir.path(), "result.txt"), "fired");
}

/// T2 — `times N` runs its body exactly N times.
#[test]
fn times_runs_its_body_exactly_n_times() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" {
              times 3 { run_cmd "echo x >> count.txt" }
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0));
    let lines = read_trimmed(dir.path(), "count.txt").lines().count();
    assert_eq!(lines, 3, "times 3 appended exactly three lines");
}

/// T3 — `break` exits the enclosing `times` early; the run still proceeds.
#[test]
fn break_exits_the_loop_after_one_iteration() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" {
              times 10 {
                run_cmd "echo tick >> count.txt"
                if run_cmd "true" { break }
              }
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0));
    let lines = read_trimmed(dir.path(), "count.txt").lines().count();
    assert_eq!(lines, 1, "break stopped the times-10 loop after one pass");
}

/// T4 — `in_parallel` runs every branch and joins before proceeding (the marker
/// is touched after the block, so its presence proves the join completed).
#[test]
fn in_parallel_runs_all_branches_then_joins() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" {
              in_parallel {
                run_cmd "echo a > a.txt"
                run_cmd "echo b > b.txt"
                run_cmd "echo c > c.txt"
              }
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(read_trimmed(dir.path(), "a.txt"), "a");
    assert_eq!(read_trimmed(dir.path(), "b.txt"), "b");
    assert_eq!(read_trimmed(dir.path(), "c.txt"), "c");
}

/// ADR-0029 — a **bare** `afkd` (no `run` word) supervises the default config:
/// the service performs its observable work, then drains cleanly on interrupt.
/// The end-to-end proof that running is now the default action.
///
/// Reads as a near-copy of `interval_service_performs_observable_work` because
/// `run_observing_bare` is today a thin delegate to `run_observing` — headless, the
/// bare spelling and the `run` alias are the same invocation. Kept deliberately: it
/// is the only named proof of ADR-0029's default-action claim, and it is bound to
/// the bare-spelling seam, so it is the test that moves if the two ever diverge.
#[test]
fn bare_invocation_runs_the_default_config() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" {
              run_cmd "echo fired > result.txt"
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let out = run_observing_bare(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(read_trimmed(dir.path(), "result.txt"), "fired");
}

/// ADR-0029 — `afkd PATH` runs an explicitly named config file (not the default
/// `afkd.conf`): the service in `other.conf` performs its work, then drains
/// cleanly on interrupt. Proves the positional is wired through load → supervise.
#[test]
fn run_with_an_explicit_path_runs_that_config() {
    // Seed a NON-default config name so a default-only run could not find it.
    let dir = dir_with_named_config(
        "other.conf",
        r#"
        service worker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" {
              run_cmd "echo fired > result.txt"
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let out = run_observing_with_args(dir.path(), &["other.conf"], DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(read_trimmed(dir.path(), "result.txt"), "fired");
}

/// T6 — a failing `run_cmd` faults the run and stops the step sequence; the
/// supervisor itself survives the fault and still drains cleanly on interrupt.
///
/// The guard fires once: `before.txt` is written, `false` faults the sequence,
/// and `after.txt` is never reached. The marker after the block is also never
/// reached, so the sentinel here is `before.txt` itself.
#[test]
fn a_failing_command_stops_the_sequence_but_not_the_daemon() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f before.txt" {
              run_cmd "echo before > before.txt"
              run_cmd "false"
              run_cmd "echo after > after.txt"
            }
          }
        }
        "#,
    );

    let out = run_observing(dir.path(), "before.txt");

    assert_eq!(
        out.status.code(),
        Some(0),
        "a per-fire fault must not crash the supervisor"
    );
    assert_eq!(read_trimmed(dir.path(), "before.txt"), "before");
    assert!(
        !dir.path().join("after.txt").exists(),
        "the fault at `false` stopped the sequence before `after.txt`"
    );
}

/// T5 — a `sleep` step rides the run's stop token: a single interrupt while the
/// service is parked in a 3600s sleep drains *promptly* (well under the
/// duration) with exit 0, rather than waiting out the full hour.
#[test]
fn sleep_wakes_promptly_on_graceful_interrupt() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          run { run_cmd "touch parked.marker"; sleep 3600s }
        }
        "#,
    );

    let child = spawn_headless(dir.path(), &[]);
    // Wait until the fire has genuinely begun and parked in the long sleep (the marker is
    // touched by the step just before it), so the single interrupt lands on a fire *in* the
    // sleep — an on-disk barrier, not a blind timing sleep.
    assert!(
        wait_for(&dir.path().join("parked.marker"), Duration::from_secs(10)),
        "the fire began and parked in the long sleep"
    );

    let start = Instant::now();
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    let elapsed = start.elapsed();

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        elapsed < Duration::from_secs(5),
        "sleep woke via the stop token in {elapsed:?}, not after the full 3600s"
    );
}

/// A `daily` trigger fires on its scheduled day boundary, driven end-to-end
/// through the whole binary. The `AFKD_FAKE_NOW` seam pins the civil "now" to
/// `2026-06-24T12:59:59Z` — one second before the `13:00` UTC target (minute-of-day
/// 779, 59s in; target 780 ⇒ `reaching(1s)`, verified against `schedule.rs`). The
/// drive loop waits ~1s on the *real* monotonic clock, then fires, so the fire is
/// driven by the overridden civil time landing on the daily `at` boundary with zero
/// dependence on the suite's real time-of-day. `2026-06-24` is a Wednesday (in
/// `all_days`) and `UTC` is DST-free, so the fire instant is unambiguous everywhere.
///
/// Kept alongside `hourly_trigger_fires_on_each_hour_boundary`, which shares this
/// fixture and fake-now instant: what is proven here is the `daily` trigger's
/// `at`+`timezone` target on a day-of-week eligible date — a different schedule
/// kind, not a different harness.
#[test]
fn daily_trigger_fires_on_the_scheduled_day_boundary() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger daily { at "13:00"; timezone "UTC" }
          run {
            if run_cmd "test ! -f done.marker" {
              run_cmd "echo fired > result.txt"
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let out = run_observing_bare_at(dir.path(), DONE, "2026-06-24T12:59:59Z");

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(read_trimmed(dir.path(), "result.txt"), "fired");
}

/// An `hourly` trigger fires on the top-of-hour boundary, driven end-to-end
/// through the binary. Same `AFKD_FAKE_NOW` override (`2026-06-24T12:59:59Z`):
/// `at ":00"` expands to every hour's :00, so the next target strictly after
/// minute-of-day 779 is 780 (13:00) ⇒ `reaching(1s)` ⇒ a fire on the top-of-hour
/// boundary. Per interpretation R4, this proves an `hourly` fire lands on **an**
/// hour/`at`-minute boundary deterministically (paralleling the daily test); a
/// multi-boundary advance would need an advanceable override, out of scope here.
///
/// Kept alongside `daily_trigger_fires_on_the_scheduled_day_boundary`: the shared
/// fixture and fake-now instant are the harness, while the claim here is the
/// `hourly` `at ":00"` expansion across every hour — a day-of-week gate never
/// enters it.
#[test]
fn hourly_trigger_fires_on_each_hour_boundary() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger hourly { at ":00"; timezone "UTC" }
          run {
            if run_cmd "test ! -f done.marker" {
              run_cmd "echo fired > result.txt"
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let out = run_observing_bare_at(dir.path(), DONE, "2026-06-24T12:59:59Z");

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(read_trimmed(dir.path(), "result.txt"), "fired");
}

/// ADR-0078 — a `monthly` `day` token over the `weekday` **class** fires on the month's
/// business days, driven end-to-end through the binary on the same `AFKD_FAKE_NOW` seam
/// the daily/hourly cases use (pinned one second before the `09:00` UTC target, so the
/// drive loop waits ~1s on the real monotonic clock and fires).
///
/// Three pins, each a month where the class token disagrees with an *existing* one, so
/// no combination of the tokens that already shipped explains the fires together:
///
/// - `first-weekday` on **2026-08-03**: August opens on a Saturday, so the first business
///   day is the 3rd — a `day 1` schedule would have fired two days earlier, on a weekend.
/// - `first-weekday` on **2026-09-01**: September opens on a Tuesday, so the first
///   business day is the 1st — a `first-mon` schedule would not fire until the 7th.
/// - `last-weekday` on **2026-05-29**: May ends on a Sunday, so the last business day is
///   the 29th — a `day last` schedule would not fire until the 31st.
#[test]
fn monthly_weekday_class_fires_on_the_months_business_days() {
    for (token, fake_now) in [
        ("first-weekday", "2026-08-03T08:59:59Z"),
        ("first-weekday", "2026-09-01T08:59:59Z"),
        ("last-weekday", "2026-05-29T08:59:59Z"),
    ] {
        let dir = dir_with_config(&format!(
            r#"
            service worker {{
              trigger monthly {{ day {token}; at "09:00"; timezone "UTC" }}
              run {{
                if run_cmd "test ! -f done.marker" {{
                  run_cmd "echo fired > result.txt"
                  run_cmd "touch done.marker"
                }}
              }}
            }}
            "#
        ));

        let out = run_observing_bare_at(dir.path(), DONE, fake_now);

        assert_eq!(
            out.status.code(),
            Some(0),
            "graceful drain exits 0 for `day {token}` at {fake_now}"
        );
        assert_eq!(
            read_trimmed(dir.path(), "result.txt"),
            "fired",
            "`day {token}` did not fire at {fake_now}"
        );
    }
}

/// A `break` placed **partway through** a `times` body (a `run_cmd` follows it)
/// stops the loop mid-iteration. Distinct from
/// `break_exits_the_loop_after_one_iteration` (break at the body's end): here the
/// first iteration runs `pre`, the always-true `if` breaks, and `post` — the step
/// *after* the break in the *same* iteration — is skipped, with no 2nd–5th
/// iteration.
#[test]
fn times_loop_breaks_early_mid_iteration() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" {
              times 5 {
                run_cmd "echo pre >> pre.txt"
                if run_cmd "true" { break }
                run_cmd "echo post >> post.txt"
              }
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0));
    // Exactly one line: the step before the break ran, and no later iteration did
    // (else `pre.txt` would have > 1 line).
    let pre_lines = read_trimmed(dir.path(), "pre.txt").lines().count();
    assert_eq!(pre_lines, 1, "the step before the break ran exactly once");
    // The step after the break in the same iteration never ran.
    assert!(
        !dir.path().join("post.txt").exists(),
        "the step after the break in the breaking iteration did not run"
    );
}

/// `in_worktree`, `in_sandbox`, and `in_parallel` **nested together** in one
/// `on_trigger` body run through the binary to completion. Gated (loud-skip, in this
/// order) on `git_available` (worktree needs `HEAD`), `bwrap_available`, and the
/// `sandbox_confinement_usable` preflight (which also skips when `bwrap` is present
/// but user namespaces are denied), so a git-less / bwrap-less / userns-denied host
/// stays green — the deterministic engine + `afkd-sandbox`/`afkd-bwrap` suites remain
/// the proof there.
///
/// Nesting order is deliberate: **worktree outer** (cutting the copy — a git spawn —
/// is not itself confined), **sandbox middle**, **parallel inner**. This exercises
/// the nesting/scoping path, not `bwrap` semantics (that is
/// `live_bwrap_confinement.rs`'s job).
///
/// Kept alongside `env_worktree_sandbox_and_parallel_nest_four_levels_deep`, which
/// wraps this stack in a fourth level: this is the **3-level baseline**, with no
/// binding to carry — so the parallel writes are plain `echo`s and the proof is
/// purely that every scope was entered and unwound.
#[test]
fn worktree_sandbox_and_parallel_nest_together() {
    if !git_available() {
        eprintln!("skipping: `git` not on PATH (in_worktree needs HEAD)");
        return;
    }
    if !bwrap_available() {
        eprintln!("skipping: `bwrap` not on PATH (in_sandbox needs a confiner)");
        return;
    }
    if !sandbox_confinement_usable() {
        eprintln!("skipping: confined runs cannot execute here (user namespaces denied?)");
        return;
    }

    let dir = dir_with_config(
        r#"
        sandbox locked { network none; read_only "/usr" "/etc" }
        service worker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" {
              run_cmd "echo outside > outside.txt"
              in_worktree HEAD {
                in_sandbox locked {
                  in_parallel {
                    run_cmd "echo a > a.txt"
                    run_cmd "echo b > b.txt"
                  }
                }
              }
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );
    git_init_repo(dir.path());

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    // The on_trigger ran at the outer level.
    assert_eq!(read_trimmed(dir.path(), "outside.txt"), "outside");
    // The marker is `run_observing`'s sentinel: its presence proves `in_worktree`
    // returned — the copy was created, the sandbox was entered, `in_parallel` ran
    // and joined, and every scope unwound without fault (a faulted confined spawn
    // would have stopped the sequence before `touch`).
    assert!(
        dir.path().join(DONE).exists(),
        "every nested scope completed"
    );
    // The parallel writes landed inside the throwaway worktree copy (torn down), not
    // the main checkout — proving worktree wrapped sandbox wrapped parallel.
    assert!(
        !dir.path().join("a.txt").exists(),
        "`a.txt` stayed inside the worktree copy, absent from the main checkout"
    );
    assert!(
        !dir.path().join("b.txt").exists(),
        "`b.txt` stayed inside the worktree copy, absent from the main checkout"
    );
}

/// A **4-level** nest, `in_env > in_worktree HEAD > in_sandbox locked >
/// in_parallel`, composes through the whole binary. `in_env` is outermost (a pure
/// binding push, no spawn) so the un-confined `git` spawn that cuts the worktree
/// copy sits *inside* `in_env` but *outside* `in_sandbox`, mirroring the 3-level
/// test's "worktree outer, sandbox middle" rationale.
///
/// Because the inner parallel writes land in the throwaway worktree copy (torn
/// down), the binding cannot be proven by reading a value from the main dir — so the
/// proof is **behavioural**: each innermost `run_cmd` is `test "$K" = v &&
/// echo … > …`. If `$K` were unset/wrong, `test` exits non-zero, `&&` short-circuits,
/// the `run_cmd` faults, the fault propagates up through parallel → sandbox →
/// worktree → env, the sequence aborts **before** `touch done.marker`, `DONE` never
/// appears, and `run_observing` panics on the sentinel timeout — so this test cannot
/// pass with the binding silently absent. `DONE`'s appearance therefore carries
/// double duty: clean unwind of the whole stack **and** the binding reaching the
/// innermost confined command.
///
/// Gated (loud-skip, in this order) on `git_available` (worktree needs `HEAD`),
/// `bwrap_available`, and the `sandbox_confinement_usable` preflight (which also
/// skips when `bwrap` is present but user namespaces are denied) — identical to the
/// 3-level test, so a git-less / bwrap-less / userns-denied host stays green.
///
/// Kept alongside the 3-level `worktree_sandbox_and_parallel_nest_together` it
/// extends: the added `in_env` level, and the behavioural proof above that its
/// binding reaches the innermost confined command, are what this proves and that
/// one does not.
#[test]
fn env_worktree_sandbox_and_parallel_nest_four_levels_deep() {
    if !git_available() {
        eprintln!("skipping: `git` not on PATH (in_worktree needs HEAD)");
        return;
    }
    if !bwrap_available() {
        eprintln!("skipping: `bwrap` not on PATH (in_sandbox needs a confiner)");
        return;
    }
    if !sandbox_confinement_usable() {
        eprintln!("skipping: confined runs cannot execute here (user namespaces denied?)");
        return;
    }

    let dir = dir_with_config(
        r#"
        sandbox locked { network none; read_only "/usr" "/etc" }
        service worker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" {
              run_cmd "echo outside > outside.txt"
              in_env { K "v" } {
                in_worktree HEAD {
                  in_sandbox locked {
                    in_parallel {
                      run_cmd "test \"$K\" = v && echo a > a.txt"
                      run_cmd "test \"$K\" = v && echo b > b.txt"
                    }
                  }
                }
              }
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );
    git_init_repo(dir.path());

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    // The on_trigger ran at the outer level (before the nest).
    assert_eq!(read_trimmed(dir.path(), "outside.txt"), "outside");
    // `DONE` (touched *outside* the worktree, after the nest) is `run_observing`'s
    // sentinel: its presence proves the whole 4-level stack unwound without fault —
    // and, via the `test "$K" = v` gate on the innermost fires, that the binding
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

/// A sandbox pushed at the service `run` level confines commands that live **two
/// `run_workflow` levels below** it — the shape `run → in_sandbox
/// locked → run_workflow orchestrator → run_workflow phase_{a,b}`). The sandbox
/// rides in `ctx`, and `run_workflow` runs each callee in that same `ctx`, so the
/// phase `run_cmd`s must be confined even though the `in_sandbox` step is two
/// composition levels up. Distinct from the nesting tests above (which nest
/// *scope* constructs); here `run_workflow` is the propagation seam.
///
/// Each phase does a **permitted** write (`phase_{a,b}.ok` into the confined
/// read-write cwd) and a **leak probe** to a host-created out-of-grant absolute
/// path (`{leak}/phase_{a,b}.leak`, each `… 2>/dev/null || true` so the `run_cmd`
/// still exits 0 — isolating the assertion to the on-disk effect, not the exit
/// status). The `.ok` markers present prove the composition ran both
/// `run_workflow` calls two levels deep; the `.leak` files **absent** prove the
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
#[test]
fn in_sandbox_confines_commands_two_run_workflow_levels_deep() {
    if !bwrap_available() {
        eprintln!("skipping: `bwrap` not on PATH (in_sandbox needs a confiner)");
        return;
    }
    if !sandbox_confinement_usable() {
        eprintln!("skipping: confined runs cannot execute here (user namespaces denied?)");
        return;
    }

    let home = tempfile::TempDir::new().expect("home dir");
    let afkd = config_dir(home.path());
    std::fs::create_dir_all(&afkd).expect("mk the config dir");
    // The service working dir (granted read-write, structurally) — absolute so the
    // confiner can bind it, and the cwd where the confined phase writes land.
    let work = home.path().join("work");
    std::fs::create_dir_all(&work).expect("mk work");
    // An out-of-grant zone: created on the host so a leak would be visible, but never
    // named in the policy and not bound — so every confined write to it must fail.
    let leak = home.path().join("leakzone");
    std::fs::create_dir_all(&leak).expect("mk leakzone");

    // The `run` once-guard keeps the marker set idempotent across however many times
    // the 200ms interval fires: only the first fire enters the sandbox nest.
    let config = format!(
        r#"
        sandbox locked {{ network none; read_only "/usr" "/etc" }}

        workflow phase_a {{
          run_cmd "touch phase_a.ok; ( touch '{leak}/phase_a.leak' ) 2>/dev/null || true"
        }}

        workflow phase_b {{
          run_cmd "touch phase_b.ok; ( touch '{leak}/phase_b.leak' ) 2>/dev/null || true"
        }}

        workflow orchestrator {{
          run_workflow phase_a
          run_workflow phase_b
        }}

        service worker {{
          work_dir "{work}"
          trigger interval {{ every 200ms }}
          run {{
            if run_cmd "test ! -f done.marker" {{
              in_sandbox locked {{ run_workflow orchestrator }}
              run_cmd "touch done.marker"
            }}
          }}
        }}
        "#,
        work = work.display(),
        leak = leak.display(),
    );
    std::fs::write(afkd.join("afkd.conf"), &config).expect("write config");

    // `done.marker` lands in the absolute `work` dir (i.e. `work/done.marker`
    // relative to the home cwd); its appearance means the whole `in_sandbox` nest
    // completed and unwound cleanly.
    let out = run_observing(home.path(), "work/done.marker");

    assert_eq!(
        out.status.code(),
        Some(0),
        "graceful drain exits 0; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Both phase writes landed → the orchestrator ran both `run_workflow` calls, i.e.
    // the composition executed two `run_workflow` levels deep.
    for marker in ["phase_a.ok", "phase_b.ok"] {
        assert!(
            work.join(marker).exists(),
            "the phase write `{marker}` landed (composition ran two run_workflow levels deep)"
        );
    }

    // No phase's out-of-grant probe succeeded → the confinement pushed at the
    // `run`-level `in_sandbox` reached the phase commands two `run_workflow` levels
    // below it (an unconfined run *would* land these).
    for leaked in ["phase_a.leak", "phase_b.leak"] {
        assert!(
            !leak.join(leaked).exists(),
            "an out-of-grant write leaked (`{leaked}`) — the sandbox did not reach the phase"
        );
    }
}

/// T-A — `times 2` wrapping an **`in_parallel`** of two `run_cmd`s: each iteration
/// fans out a fresh pair of branches and joins before the next pass. Both branches
/// append **one line each** to the **same** `count.txt`, so two iterations × two
/// branches must land exactly **4** lines — the discriminating observable. A loop
/// that re-entered the fan-out only once (or a branch that failed to run/join)
/// would leave the count short; a non-joining branch would also leave the loop
/// unable to reach `touch done.marker`, so `DONE` would never appear and
/// `run_observing` would panic on the sentinel timeout. Concurrent appends are safe:
/// POSIX `>>` opens with `O_APPEND`, and single small `write()`s are atomic w.r.t.
/// the offset on Linux, so no line is lost or interleaved and 4 is stable. Ungated —
/// no git/bwrap needed.
#[test]
fn times_loop_wraps_in_parallel_each_iteration() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" {
              times 2 {
                in_parallel {
                  run_cmd "echo a >> count.txt"
                  run_cmd "echo b >> count.txt"
                }
              }
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    let lines = read_trimmed(dir.path(), "count.txt").lines().count();
    assert_eq!(
        lines, 4,
        "2 iterations × 2 branches appended exactly four lines (both branches ran and joined each pass)"
    );
}

/// T-B — `times 2` wrapping **`in_worktree HEAD`**: each iteration must get a fresh
/// throwaway copy that is torn down at the end of the pass. Two observables prove it:
///
/// - **No leak**: the write *inside* `in_worktree` (`leak.txt`) lands in the
///   per-iteration copy and is discarded, so it must be **absent** from the main
///   checkout.
/// - **Ran twice**: an in-worktree counter cannot be used — it is torn down each
///   pass — so the iteration count is written *outside* `in_worktree` but *inside*
///   the `times` body (`count.txt`), where it lands in the main checkout and
///   survives. It must have **2** lines. Asserting a *positive* count is essential:
///   "no leak" alone is also satisfied by the loop running zero times, so the count
///   is what discriminates "re-entered twice" from "never entered".
///
/// Gated (loud-skip) on `git_available` (a worktree needs `HEAD`); no bwrap involved.
#[test]
fn times_loop_wraps_in_worktree_each_iteration() {
    if !git_available() {
        eprintln!("skipping: `git` not on PATH (in_worktree needs HEAD)");
        return;
    }

    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" {
              times 2 {
                run_cmd "echo x >> count.txt"
                in_worktree HEAD {
                  run_cmd "echo leaked > leak.txt"
                }
              }
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );
    git_init_repo(dir.path());

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    // Written outside the worktree but inside the loop → survives in the main
    // checkout, so its line count is the iteration count.
    let lines = read_trimmed(dir.path(), "count.txt").lines().count();
    assert_eq!(
        lines, 2,
        "the out-of-worktree counter proves the loop body ran on both iterations"
    );
    // Written inside the worktree → torn down each pass, so it must not surface here.
    assert!(
        !dir.path().join("leak.txt").exists(),
        "`leak.txt` stayed inside the throwaway worktree copy on every iteration"
    );
}

/// T-C — `times 2` wrapping **`in_env { K "v" }`**: the binding must be pushed fresh
/// and visible to the inner `run_cmd` on **each** iteration. The proof is behavioural
/// (mirrors the 4-level test): each fire is `test "$K" = v && echo ok >> count.txt`,
/// so if the binding were absent/wrong on any iteration, `test` exits non-zero, `&&`
/// short-circuits, the `run_cmd` faults, the sequence aborts **before** `touch
/// done.marker`, `DONE` never appears, and `run_observing` panics on the sentinel
/// timeout — the test cannot pass with the binding silently absent. A **2**-line
/// `count.txt` therefore proves the binding was present and the body ran on *both*
/// passes. Ungated — a pure binding push, no spawn/worktree, so the value-on-disk
/// count is read straight from the main dir.
#[test]
fn times_loop_wraps_in_env_each_iteration() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" {
              times 2 {
                in_env { K "v" } {
                  run_cmd "test \"$K\" = v && echo ok >> count.txt"
                }
              }
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    let lines = read_trimmed(dir.path(), "count.txt").lines().count();
    assert_eq!(
        lines, 2,
        "the `test $K = v` gate passed on both iterations (binding pushed fresh each pass)"
    );
}

/// T-D — `times 2` wrapping **`in_sandbox locked`**: each iteration pushes a *fresh*
/// sandbox and runs a confined command inside it. This is the per-iteration
/// fresh-sandbox-push path — the existing sandbox
/// tests enter the sandbox exactly **once**, never in a loop. Two observables
/// discriminate a per-iteration push:
///
/// - **Entered twice**: `count.txt` is appended inside the confined read-write cwd
///   (`work`, which persists), so it must have **2** lines.
/// - **Confinement held each pass**: the out-of-grant `{leak}/x.leak` probe (each
///   `… 2>/dev/null || true`, so the `run_cmd` still exits 0 — isolating the
///   assertion to the on-disk effect) must **not** land. An *unconfined* run would
///   land it; its absence together with the 2-line count proves the sandbox was
///   pushed and active on both iterations.
///
/// A confined spawn binds only **absolute** paths, so this test hand-builds its home
/// with an absolute `work_dir` (a relative/default one silently no-ops under
/// confinement) — the shape of `in_sandbox_confines_commands_two_run_workflow_levels_deep`
/// (absolute `work_dir`, an out-of-grant absolute leak dir, `run {}` body, 200ms
/// interval, config via `format!`). Gated (loud-skip, in this order) on
/// `bwrap_available` then the `sandbox_confinement_usable` preflight (which also skips
/// when `bwrap` is present but user namespaces are denied); **no** `git_available` —
/// there is no worktree here — so a bwrap-less / userns-denied host stays green.
#[test]
fn times_loop_wraps_in_sandbox_each_iteration() {
    if !bwrap_available() {
        eprintln!("skipping: `bwrap` not on PATH (in_sandbox needs a confiner)");
        return;
    }
    if !sandbox_confinement_usable() {
        eprintln!("skipping: confined runs cannot execute here (user namespaces denied?)");
        return;
    }

    let home = tempfile::TempDir::new().expect("home dir");
    let afkd = config_dir(home.path());
    std::fs::create_dir_all(&afkd).expect("mk the config dir");
    // The service working dir (granted read-write, structurally) — absolute so the
    // confiner can bind it, and the cwd where the confined per-iteration writes land.
    let work = home.path().join("work");
    std::fs::create_dir_all(&work).expect("mk work");
    // An out-of-grant zone: created on the host so a leak would be visible, but never
    // named in the policy and not bound — so every confined write to it must fail.
    let leak = home.path().join("leakzone");
    std::fs::create_dir_all(&leak).expect("mk leakzone");

    // The `run` once-guard keeps the count stable across however many times the 200ms
    // interval fires: only the first fire enters the `times`-wrapped sandbox nest.
    let config = format!(
        r#"
        sandbox locked {{ network none; read_only "/usr" "/etc" }}

        service worker {{
          work_dir "{work}"
          trigger interval {{ every 200ms }}
          run {{
            if run_cmd "test ! -f done.marker" {{
              times 2 {{
                in_sandbox locked {{
                  run_cmd "echo x >> count.txt; ( touch '{leak}/x.leak' ) 2>/dev/null || true"
                }}
              }}
              run_cmd "touch done.marker"
            }}
          }}
        }}
        "#,
        work = work.display(),
        leak = leak.display(),
    );
    std::fs::write(afkd.join("afkd.conf"), &config).expect("write config");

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

/// T-E — **`in_parallel` holding a `times` loop per branch**: the inverse of
/// `times_loop_wraps_in_parallel_each_iteration`. Each of two branches is its own
/// `times 3 { … }` loop appending to its **own** file (`a.txt` / `b.txt`), so the
/// two loops re-enter their bodies concurrently without racing on a shared
/// observable. Two files of **exactly 3** lines each prove *both* per-branch loops
/// re-entered three times and ran in parallel; `DONE` (touched after the block)
/// proves the `in_parallel` **joined** before the sequence continued — a
/// non-joining or faulting branch would stop the run before `touch`, `DONE` would
/// never appear, and `run_observing` would panic on the sentinel timeout. Separate
/// files (not one shared `count.txt`) make the counts deterministic without leaning
/// on `O_APPEND` atomicity. Ungated — no git/bwrap needed.
#[test]
fn in_parallel_branches_are_times_loops() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" {
              in_parallel {
                times 3 { run_cmd "echo a >> a.txt" }
                times 3 { run_cmd "echo b >> b.txt" }
              }
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    let a_lines = read_trimmed(dir.path(), "a.txt").lines().count();
    let b_lines = read_trimmed(dir.path(), "b.txt").lines().count();
    assert_eq!(
        a_lines, 3,
        "branch a's `times 3` loop re-entered its body 3 times"
    );
    assert_eq!(
        b_lines, 3,
        "branch b's `times 3` loop re-entered its body 3 times"
    );
}

/// T-F — **`in_parallel` holding an `in_sandbox` per branch, two *distinct*
/// policies**: each branch is confined under its **own** policy, granting a
/// **different** absolute writable zone. This is the first e2e case pushing *two*
/// confinements concurrently (existing sandbox tests push at most one at a time), so
/// it also proves the per-branch confinement setup is thread-safe.
///
/// Each branch does a **permitted** write into *its own* granted zone
/// (`{zone_x}/own_x.ok`) and a **leak probe** into the *other* policy's zone
/// (`{zone_y}/cross_x.leak`, each `… 2>/dev/null || true` so the `run_cmd` still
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
/// `in_sandbox_confines_commands_two_run_workflow_levels_deep` (`run {}` body, 200ms
/// interval, config via `format!`). Gated (loud-skip, in this order) on
/// `bwrap_available` then the `sandbox_confinement_usable` preflight (which also skips
/// when `bwrap` is present but user namespaces are denied); **no** `git_available` —
/// there is no worktree here — so a bwrap-less / userns-denied host stays green.
#[test]
fn in_parallel_branches_are_sandboxes_two_distinct_policies() {
    if !bwrap_available() {
        eprintln!("skipping: `bwrap` not on PATH (in_sandbox needs a confiner)");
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

    // The `run` once-guard keeps the marker set idempotent across however many times
    // the 200ms interval fires: only the first fire enters the parallel sandbox nest.
    let config = format!(
        r#"
        sandbox pol_a {{ network none; read_only "/usr" "/etc"; read_write "{zone_a}" }}
        sandbox pol_b {{ network none; read_only "/usr" "/etc"; read_write "{zone_b}" }}

        service worker {{
          work_dir "{work}"
          trigger interval {{ every 200ms }}
          run {{
            if run_cmd "test ! -f done.marker" {{
              in_parallel {{
                in_sandbox pol_a {{
                  run_cmd "touch '{zone_a}/own_a.ok'; ( touch '{zone_b}/cross_a.leak' ) 2>/dev/null || true"
                }}
                in_sandbox pol_b {{
                  run_cmd "touch '{zone_b}/own_b.ok'; ( touch '{zone_a}/cross_b.leak' ) 2>/dev/null || true"
                }}
              }}
              run_cmd "touch done.marker"
            }}
          }}
        }}
        "#,
        work = work.display(),
        zone_a = zone_a.display(),
        zone_b = zone_b.display(),
    );
    std::fs::write(afkd.join("afkd.conf"), &config).expect("write config");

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

/// T-G — **`in_parallel` holding an `in_env` per branch, distinct bindings**: each
/// branch pushes its **own** binding (`K "v"` vs `K "w"`) and its inner `run_cmd`
/// gates on *its* expected value. The proof is behavioural (mirrors
/// `times_loop_wraps_in_env_each_iteration`): if a branch's binding were absent,
/// wrong, or *leaked from the sibling branch*, `test` exits non-zero, `&&`
/// short-circuits, the `run_cmd` faults, the join never completes, `DONE` is never
/// touched, and `run_observing` panics on the sentinel timeout. A clean drain plus
/// both files therefore proves each branch pushed and saw **its own** binding,
/// independently. Distinct values `v`/`w` (not a shared `v`) also catch
/// cross-branch binding leakage, not merely absence. Separate output files
/// (`a.txt` / `b.txt`) keep the branches from racing on a shared observable.
/// Ungated — a pure binding push, no spawn/worktree.
#[test]
fn in_parallel_branches_are_env_scopes() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" {
              in_parallel {
                in_env { K "v" } { run_cmd "test \"$K\" = v && echo a > a.txt" }
                in_env { K "w" } { run_cmd "test \"$K\" = w && echo b > b.txt" }
              }
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(
        read_trimmed(dir.path(), "a.txt"),
        "a",
        "branch a saw its own binding K=v"
    );
    assert_eq!(
        read_trimmed(dir.path(), "b.txt"),
        "b",
        "branch b saw its own binding K=w"
    );
}

/// Whether `line` opens with a well-formed 19-byte civil stamp (`yymmdd hh:mm:ss.sss`)
/// followed by a space — the shape `StampTime::format` renders. Checked bytewise: the
/// `cli` dev-deps carry no regex.
fn starts_with_civil_stamp(line: &str) -> bool {
    let b = line.as_bytes();
    if b.len() < 20 || b[19] != b' ' {
        return false;
    }
    // `yymmdd hh:mm:ss.sss` — digits everywhere except the fixed separators.
    b.iter().take(19).enumerate().all(|(i, &c)| match i {
        6 => c == b' ',
        9 | 12 => c == b':',
        15 => c == b'.',
        _ => c.is_ascii_digit(),
    })
}

/// T-H — **the per-run file log is reachable on the real run path** (ADR-0050 §4, as
/// amended). A keyless `interval` fire writes its transcript to the `run.log` inside its
/// run dir under `<state dir>/runs/<service>/`, stamped, containing the child's
/// stdout. This is the assertion the seam-level tests could not make: they wired
/// `with_run_log(Some(..))` by hand, which is exactly how the tee shipped dead (minted
/// only on the headless path ADR-0024 had already removed). Existential on purpose —
/// a later interval fire may be mid-write, so we never assert a count. The tee rides the
/// headless run path now, so this observes through the keyless [`run_observing`].
#[test]
fn a_real_run_writes_a_stamped_per_run_file_log() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" {
              run_cmd "echo hello-from-the-run"
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let out = run_observing(dir.path(), DONE);
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");

    // `$HOME` is pinned to `dir`, so the run's artifacts land at
    // `<dir>/.local/state/afkd/runs/worker/` (ADR-0075).
    let logs = run_logs(dir.path(), "worker");
    assert!(
        !logs.is_empty(),
        "a real run left no `run.log` under the state dir's `runs/worker/`"
    );

    // Some fire's transcript holds the child's stdout: the tee reached the run path.
    let transcripts: Vec<(&PathBuf, String)> = logs
        .iter()
        .map(|p| (p, std::fs::read_to_string(p).expect("read run log")))
        .collect();
    let (log, body) = transcripts
        .iter()
        .find(|(_, body)| body.contains("hello-from-the-run"))
        .unwrap_or_else(|| panic!("no run log captured the child's stdout: {transcripts:?}"));

    // The narration rides the same file, and every line wears the civil stamp the tee's
    // file branch renders (the TUI ring keeps the raw bytes — that split is unit-tested).
    assert!(
        body.contains("run_cmd: echo hello-from-the-run"),
        "the run's narration was teed to the file: {body:?}"
    );
    for line in body.lines() {
        assert!(
            starts_with_civil_stamp(line),
            "every file line carries a `yymmdd hh:mm:ss.sss` stamp: {line:?}"
        );
    }

    // §3 (as amended): the transcript is `run.log` INSIDE the run's scratch dir, and no
    // `<name>.log` sibling is left beside it — one run, one dir.
    let scratch = log.parent().expect("`run.log` sits inside a run dir");
    assert!(scratch.is_dir(), "the run's scratch dir holds its log");
    assert_eq!(log.file_name().unwrap(), "run.log");
    let sibling = scratch.with_extension("log");
    assert!(
        !sibling.exists(),
        "no `<name>.log` sibling remains: {sibling:?}"
    );
}

/// A keyless `interval` fire writes its node tree to `trace.jsonl` beside the `run.log` in
/// the SAME run dir; every line parses as one event object, every `opened` id has a
/// matching `closed`, ids are unique across the fire (including the `in_parallel` block's
/// children), and the observed tree carries the `cmd` and `parallel` nodes the body ran.
/// Observed through the keyless [`run_observing`], which reaps the daemon before we read —
/// so the files are flushed and closed.
#[test]
fn a_real_run_writes_a_parsed_trace_jsonl_beside_the_run_log() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" {
              run_cmd "echo hello-from-the-run"
              in_parallel { run_cmd "echo branch-a"; run_cmd "echo branch-b" }
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let out = run_observing(dir.path(), DONE);
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");

    // At least one run dir holds BOTH `run.log` and `trace.jsonl`; every present
    // `trace.jsonl` parses line-by-line into event objects.
    let logs = run_logs(dir.path(), "worker");
    assert!(!logs.is_empty(), "a real run left no `run.log`");

    let mut both_files = false;
    let mut work_tree: Option<Vec<serde_json::Value>> = None;
    for log in &logs {
        let run_dir = log.parent().expect("run.log sits inside a run dir");
        let Ok(body) = std::fs::read_to_string(run_dir.join("trace.jsonl")) else {
            continue;
        };
        both_files = true;
        let events: Vec<serde_json::Value> = body
            .lines()
            .map(|l| {
                let v: serde_json::Value =
                    serde_json::from_str(l).unwrap_or_else(|e| panic!("bad trace line {l:?}: {e}"));
                assert!(v.get("ev").is_some(), "trace line has no `ev`: {v}");
                v
            })
            .collect();
        // The work-bearing fire is the one whose tree ran the guarded `echo` command.
        if events
            .iter()
            .any(|v| v["label"] == "echo hello-from-the-run")
        {
            work_tree = Some(events);
        }
    }
    assert!(
        both_files,
        "no run dir held both `run.log` and `trace.jsonl`"
    );

    let events = work_tree.expect("the guarded fire's `trace.jsonl` was captured");
    // Every `opened` id has a matching `closed`.
    let opened: Vec<u64> = events
        .iter()
        .filter(|v| v["ev"] == "opened")
        .map(|v| v["id"].as_u64().expect("opened id is a number"))
        .collect();
    let closed: std::collections::HashSet<u64> = events
        .iter()
        .filter(|v| v["ev"] == "closed")
        .map(|v| v["id"].as_u64().expect("closed id is a number"))
        .collect();
    for id in &opened {
        assert!(
            closed.contains(id),
            "opened id {id} never closed: {events:?}"
        );
    }
    // Opened ids are unique across the whole fire — including the in_parallel children.
    let unique: std::collections::HashSet<u64> = opened.iter().copied().collect();
    assert_eq!(
        unique.len(),
        opened.len(),
        "duplicate opened ids: {opened:?}"
    );
    // The observed tree carries the `cmd` node and the `parallel` container.
    assert!(
        events
            .iter()
            .any(|v| v["kind"] == "cmd" && v["label"] == "echo hello-from-the-run"),
        "no cmd node for the echo: {events:?}"
    );
    assert!(
        events.iter().any(|v| v["kind"] == "parallel"),
        "no parallel node: {events:?}"
    );
}

/// ADR-0050: a top-level `runs_dir "<path>"` relocates the whole run tree — `run.log`
/// and the per-run scratch dir alike — under `<path>/<service>/`, with the exported
/// `AFKD_SCRATCH_DIR` pointing there, and **nothing** left under the service's
/// `work_dir/.afkd/runs` nor the state dir's `runs`. The relocated `run.log` is
/// written by the headless run-path tee, so this observes through the keyless
/// [`run_observing`].
#[test]
fn runs_dir_relocates_the_whole_run_tree_out_of_work_dir() {
    let home = tempfile::TempDir::new().expect("home dir");
    let afkd = config_dir(home.path());
    std::fs::create_dir_all(&afkd).expect("mk the config dir");
    // The service working dir (an absolute path, the run's cwd) and the central runs
    // root — three distinct trees so `work_dir/.afkd/runs` never coincides with the
    // relocated root.
    let work = home.path().join("work");
    std::fs::create_dir_all(&work).expect("mk work");
    let central = tempfile::TempDir::new().expect("central runs root");

    // The child echoes its exported `AFKD_SCRATCH_DIR` into the work dir (so the test
    // can read where scratch resolved) and drops a trace file into that scratch dir
    // (proving the run can write its own dir under the relocated root).
    let config = format!(
        r#"
        runs_dir "{runs}"

        service worker {{
          work_dir "{work}"
          trigger interval {{ every 100ms }}
          run {{
            if run_cmd "test ! -f done.marker" {{
              run_cmd "echo $AFKD_SCRATCH_DIR > {work}/scratch_path.txt"
              run_cmd "echo trace > $AFKD_SCRATCH_DIR/trace.txt"
              run_cmd "touch done.marker"
            }}
          }}
        }}
        "#,
        runs = central.path().display(),
        work = work.display(),
    );
    std::fs::write(afkd.join("afkd.conf"), &config).expect("write config");

    let out = run_observing(home.path(), "work/done.marker");
    assert_eq!(
        out.status.code(),
        Some(0),
        "graceful drain exits 0; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // The exported `AFKD_SCRATCH_DIR` points under `<runs_dir>/worker/`.
    let scratch = PathBuf::from(read_trimmed(&work, "scratch_path.txt"));
    let service_root = central.path().join("worker");
    assert!(
        scratch.starts_with(&service_root),
        "AFKD_SCRATCH_DIR `{}` resolves under the relocated `{}`",
        scratch.display(),
        service_root.display()
    );
    // The run wrote its own trace into that scratch dir — the dir is real and writable.
    assert_eq!(
        std::fs::read_to_string(scratch.join("trace.txt"))
            .expect("the run wrote its trace into scratch")
            .trim_end(),
        "trace"
    );

    // The `run.log` lives under `<runs_dir>/worker/<run>/`, not the old anchor.
    let has_run_log = std::fs::read_dir(&service_root)
        .expect("the relocated service root exists")
        .filter_map(Result::ok)
        .any(|e| e.path().join("run.log").is_file());
    assert!(
        has_run_log,
        "a `run.log` landed under the relocated `{}`",
        service_root.display()
    );

    // Nothing was written under the service `work_dir/.afkd/runs` (the ADR-0019
    // project namespace, which keeps its dot-directory) nor under the default
    // `<state dir>/runs` — the run tree moved wholesale.
    assert!(
        !work.join(".afkd").join("runs").exists(),
        "no run tree under work_dir/.afkd/runs"
    );
    assert!(
        !runs_root(home.path()).exists(),
        "no run tree under the default <state dir>/runs"
    );
}

/// The first-run bootstrap never touches the user `skills` tier on a real `run`
/// (ADR-0062 amendment), through `main.rs`'s `bootstrap_home`: after a graceful quit a
/// user file pre-planted under `~/.config/afkd/skills` survives untouched in the tier the
/// user made, and NO persistent `skills_system` tier is created (bundled skills are
/// sourced from the binary, not reconciled to disk).
#[test]
fn run_spares_a_user_file_in_a_hand_made_skills_tier() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" {
              run_cmd "echo fired > result.txt"
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    // Pre-plant a user override under `skills/` — bootstrap must never touch it.
    let user_file = config_dir(dir.path())
        .join("skills")
        .join("mine")
        .join("SKILL.md");
    std::fs::create_dir_all(user_file.parent().expect("has parent")).expect("mk user skill dir");
    std::fs::write(&user_file, "do not touch").expect("write user override");

    let out = run_observing(dir.path(), DONE);
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");

    // The retired system tier is never created.
    assert!(
        !config_dir(dir.path()).join("skills_system").exists(),
        "no persistent skills_system tier is created"
    );

    // The tier the USER made is still there and their file is byte-identical.
    assert!(
        config_dir(dir.path()).join("skills").is_dir(),
        "the hand-made override tier survives"
    );
    assert_eq!(
        std::fs::read_to_string(&user_file).expect("read user override"),
        "do not touch",
        "the user override survives the run untouched"
    );
}

/// The counterpart with **nothing** planted (ADR-0062 §13): a real `run` through
/// `main.rs`'s `bootstrap_home` leaves `~/.config/afkd/skills` **absent**. The service names
/// the bundled `telegram` skill, so this also proves resolution tolerates the missing
/// user root — the run reaches its fire and drains cleanly rather than erroring on the
/// absent tier. The completed fire (the `DONE` sentinel `run_observing` waits for) and
/// the exit-0 drain are what make the negative assertion non-vacuous: bootstrap
/// demonstrably ran.
#[test]
fn run_does_not_create_the_skills_tier() {
    let dir = dir_with_config(
        r#"
        agent a { worker claude { skills telegram } }
        service worker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" {
              run_cmd "echo fired > result.txt"
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );
    let skills = config_dir(dir.path()).join("skills");
    assert!(!skills.exists(), "the home starts with no skills tier");

    let out = run_observing(dir.path(), DONE);
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");

    assert!(
        !skills.exists(),
        "a real run does not create `~/.config/afkd/skills`; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !config_dir(dir.path()).join("skills_system").exists(),
        "no persistent skills_system tier is created"
    );
}

// --- `catch_up`: the durable next-due record, across a real restart ----------

/// The service name every phase below records under — the `due.json` key.
const CATCH_UP_SERVICE: &str = "worker";

/// The pinned civil now every `catch_up` phase runs at: an hour before the `13:00` UTC
/// target, so **no** phase can fire on its schedule and every fire observed is a make-up.
/// `2026-06-24` is a Wednesday and `UTC` is DST-free, so the instant is unambiguous.
const CATCH_UP_NOW: &str = "2026-06-24T12:00:00Z";

/// A one-service `daily` config with `catch_up` set to `setting`.
fn catch_up_config(setting: &str) -> String {
    format!(
        r#"
        service {CATCH_UP_SERVICE} {{
          trigger daily {{ at "13:00"; timezone "UTC"; catch_up {setting} }}
          run {{
            if run_cmd "test ! -f done.marker" {{
              run_cmd "echo fired > result.txt"
              run_cmd "touch done.marker"
            }}
          }}
        }}
        "#
    )
}

/// The `due.json` in `home`'s state dir.
fn due_json(home: &Path) -> PathBuf {
    state_dir(home).join("due.json")
}

/// `CATCH_UP_SERVICE`'s recorded next-due instant (epoch ms) in `home`'s `due.json`.
fn recorded_due_ms(home: &Path) -> u64 {
    let body = std::fs::read_to_string(due_json(home)).expect("read due.json");
    let value: serde_json::Value = serde_json::from_str(&body)
        .unwrap_or_else(|e| panic!("due.json is not JSON ({e}): {body}"));
    value[CATCH_UP_SERVICE]
        .as_u64()
        .unwrap_or_else(|| panic!("due.json has no epoch for {CATCH_UP_SERVICE}: {body}"))
}

/// Milliseconds since the Unix epoch — the clock `due.json` is measured against. It is
/// the **real** one: `AFKD_FAKE_NOW` moves only the civil clock, which is exactly why the
/// past instant below is seeded by hand rather than aged.
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("after the epoch")
        .as_millis() as u64
}

/// Overwrite `CATCH_UP_SERVICE`'s recorded instant in `home`'s `due.json` with `at_ms`.
fn seed_due(home: &Path, at_ms: u64) {
    std::fs::create_dir_all(state_dir(home)).expect("mk the state dir");
    std::fs::write(
        due_json(home),
        format!("{{\n  \"{CATCH_UP_SERVICE}\": {at_ms}\n}}\n"),
    )
    .expect("seed due.json");
}

/// `catch_up yes` survives a real restart: a `daily` instant that fell due while the
/// daemon was **down** is made up once at the next start, then the ordinary schedule
/// resumes — and with `catch_up no` nothing fires at all.
///
/// Three phases, because `AFKD_FAKE_NOW` moves only the civil clock and **not** the Unix
/// epoch the durable record is measured against: ageing the record in situ would need
/// real wall-clock hours, and pinning the civil clock a second before the boundary would
/// prove the boundary fire, not the restore. So phase A proves the daemon **writes** the
/// record (uncapped, ~1h — not the 60s drift-recheck cap), phase B seeds that record into
/// the past and proves the daemon **restores** it and fires once, and phase C is the
/// negative control over the same seeded past. The seam between the phases is the file,
/// which is the contract.
///
/// Every phase pins the civil clock an hour short of the `13:00` target, so a fire on the
/// *schedule* is impossible and any fire observed is a make-up. Each daemon is a
/// `StreamingDaemon` so its interrupt is ordered behind the supervising banner: phases A
/// and C are meant *not* to fire, so they leave no on-disk sentinel to wait for, and an
/// early SIGINT would kill the daemon before its handler exists and pass for the wrong
/// reason.
#[test]
fn catch_up_makes_up_one_daily_instant_missed_while_the_daemon_was_down() {
    // --- Phase A: the daemon writes the record -------------------------------
    let dir = dir_with_config(&catch_up_config("yes"));
    let daemon =
        spawn_headless_streaming_with_env(dir.path(), &[], &[("AFKD_FAKE_NOW", CATCH_UP_NOW)]);
    assert!(
        daemon.wait_for_stderr_line(SUPERVISING_BANNER, Duration::from_secs(10)),
        "the daemon never announced its services",
    );
    assert!(
        wait_for(&due_json(dir.path()), Duration::from_secs(10)),
        "a `catch_up yes` service records its next-due instant at arm",
    );
    let armed_at = now_ms();
    let recorded = recorded_due_ms(dir.path());
    daemon.signal(libc::SIGINT);
    let out = daemon.reap(Duration::from_secs(10));
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        !dir.path().join("result.txt").exists(),
        "nothing fires an hour short of the target; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr),
    );
    // The **uncapped** hour to 13:00, not the 60s `MAX_WAIT` drift-recheck step the wait
    // itself uses — recording the cap would make every restart look overdue.
    let gap = Duration::from_millis(recorded.saturating_sub(armed_at));
    assert!(
        gap > Duration::from_secs(55 * 60) && gap <= Duration::from_secs(60 * 60),
        "the recorded instant is ~1h out (the uncapped remaining), not {gap:?}",
    );

    // --- Phase B: the daemon restores it and makes the run up ----------------
    // A minute in the past: the daemon was down across the instant.
    seed_due(dir.path(), now_ms() - 60_000);
    let started = Instant::now();
    let daemon =
        spawn_headless_streaming_with_env(dir.path(), &[], &[("AFKD_FAKE_NOW", CATCH_UP_NOW)]);
    let fired = wait_for(&dir.path().join(DONE), Duration::from_secs(10));
    let fire_latency = started.elapsed();
    daemon.signal(libc::SIGINT);
    let out = daemon.reap(Duration::from_secs(10));
    assert!(
        fired,
        "a passed record must fire once at arm; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr),
    );
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(read_trimmed(dir.path(), "result.txt"), "fired");
    // …and exactly **one** make-up: the body is `done.marker`-idempotent, so a second
    // one would leave the same two files. The run dirs are what tell them apart — phase
    // A fired nothing and this config has no lifecycle bodies, so one dir is one run.
    let run_dirs: Vec<_> = std::fs::read_dir(runs_root(dir.path()).join(CATCH_UP_SERVICE))
        .expect("the make-up minted a run dir")
        .map(|e| e.expect("a run dir entry").file_name())
        .collect();
    assert_eq!(
        run_dirs.len(),
        1,
        "one missed instant makes up exactly one run; `<state dir>/runs/{CATCH_UP_SERVICE}` \
         holds {run_dirs:?}",
    );
    // …and then the ordinary schedule resumes: the record is an hour out again, so the
    // next start makes nothing up.
    let gap = Duration::from_millis(recorded_due_ms(dir.path()).saturating_sub(now_ms()));
    assert!(
        gap > Duration::from_secs(55 * 60) && gap <= Duration::from_secs(60 * 60),
        "after the make-up the service is due at its next real instant, not {gap:?}",
    );

    // --- Phase C: the negative control ---------------------------------------
    // The same seeded past instant, `catch_up no`: nothing is restored, nothing fires,
    // and the file is left byte-identical (an off service reads and writes nothing).
    let off = dir_with_config(&catch_up_config("no"));
    seed_due(off.path(), now_ms() - 60_000);
    let before = std::fs::read(due_json(off.path())).expect("read the seeded due.json");
    let daemon =
        spawn_headless_streaming_with_env(off.path(), &[], &[("AFKD_FAKE_NOW", CATCH_UP_NOW)]);
    assert!(
        daemon.wait_for_stderr_line(SUPERVISING_BANNER, Duration::from_secs(10)),
        "the daemon never announced its services",
    );
    // Hold well past the window phase B's make-up landed inside, so "it did not fire" is
    // a real absence rather than a race with the arm.
    std::thread::sleep((fire_latency * 4).max(Duration::from_secs(2)));
    daemon.signal(libc::SIGINT);
    let out = daemon.reap(Duration::from_secs(10));
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        !off.path().join("result.txt").exists(),
        "`catch_up no` makes nothing up; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr),
    );
    assert_eq!(
        std::fs::read(due_json(off.path())).expect("read due.json"),
        before,
        "an off service neither reads nor writes the record",
    );
}
