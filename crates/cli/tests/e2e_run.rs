//! End-to-end **service-run** tests: spawn the real `afkd run` binary against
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
//! together** (no `run_agent`, no `trello`).

mod common;

use std::time::{Duration, Instant};

use common::*;

/// T1 — the headline proof: an interval-triggered service actually executes a
/// command and writes a file. (The guard makes the single write stable.)
#[test]
fn interval_service_performs_observable_work() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          on_trigger {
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
          on_trigger {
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
          on_trigger {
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
          on_trigger {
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
#[test]
fn bare_invocation_runs_the_default_config() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          on_trigger {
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

/// ADR-0018 — `run PATH` runs an explicitly named config file (not the default
/// `afkd.conf`): the service in `other.conf` performs its work, then drains
/// cleanly on interrupt. Proves the positional is wired through load → supervise.
#[test]
fn run_with_an_explicit_path_runs_that_config() {
    // Seed a NON-default config name so a default-only `run` could not find it.
    let dir = dir_with_named_config(
        "other.conf",
        r#"
        service worker {
          trigger interval { every 100ms }
          on_trigger {
            if run_cmd "test ! -f done.marker" {
              run_cmd "echo fired > result.txt"
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let out = run_observing_with_args(dir.path(), &["run", "other.conf"], DONE);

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
          on_trigger {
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
          on_trigger { sleep 3600s }
        }
        "#,
    );

    let (child, pty) = spawn_run(dir.path());
    // Let the first fire begin and park in the long sleep.
    std::thread::sleep(Duration::from_millis(500));

    let start = Instant::now();
    pty.write_all(b"q");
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
#[test]
fn daily_trigger_fires_on_the_scheduled_day_boundary() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger daily { at "13:00"; timezone "UTC" }
          on_trigger {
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
#[test]
fn hourly_trigger_fires_on_each_hour_boundary() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger hourly { at ":00"; timezone "UTC" }
          on_trigger {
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
          on_trigger {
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
          on_trigger {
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
          on_trigger {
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
