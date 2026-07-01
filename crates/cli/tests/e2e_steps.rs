//! End-to-end **step-language** tests through the real binary for constructs
//! whose dispatch was previously only pinned at the engine seam: `run_workflow`
//! and `in_env`. Plus `run_agent` name *resolution* via `validate` (load-time),
//! which proves routing without ever invoking the real `claude` binary.
//!
//! The run-firing tests use the sentinel-guard + `wait_or_kill` idioms from
//! `common`, so assertions are invariant to how many times the interval fires.

mod common;

use std::time::Duration;

use common::*;

/// `on_trigger { run_workflow NAME }` dispatches to the named top-level workflow
/// and runs its body in the same context: the workflow's `run_cmd`s produce the
/// artifact and touch the marker. (The engine seam pins the same-context
/// semantics; this proves dispatch through the whole binary.)
#[test]
fn on_trigger_run_workflow_executes_the_named_workflow() {
    let dir = dir_with_config(
        r#"
        workflow build {
          if run_cmd "test ! -f done.marker" {
            run_cmd "echo built > out.txt"
            run_cmd "touch done.marker"
          }
        }

        service worker {
          trigger interval { every 100ms }
          on_trigger { run_workflow build }
        }
        "#,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(
        read_trimmed(dir.path(), "out.txt"),
        "built",
        "the named workflow's body ran"
    );
}

/// An `in_env` literal binding reaches the spawned command's environment: the
/// `run_cmd` inside the block sees `$GREETING` expanded to the bound value. (The
/// interp tests cover passthrough/scoping via doubles; this proves the binding
/// is wired through to a real spawned process e2e — and covers `env`/`pass`
/// indirectly, since `in_env` is the same binding machinery.)
#[test]
fn in_env_binding_is_visible_to_run_cmd() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          on_trigger {
            if run_cmd "test ! -f done.marker" {
              in_env { GREETING "hello" } {
                run_cmd "printf '%s' \"$GREETING\" > env.txt"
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
        read_trimmed(dir.path(), "env.txt"),
        "hello",
        "the in_env binding reached the spawned run_cmd's environment"
    );
}

/// A `run_agent NAME` whose `NAME` names a defined top-level `agent` (with a
/// `worker claude { }` block) validates cleanly (exit 0): resolution routes
/// through the whole load path without ever spawning a worker. The e2e
/// complement to the engine-seam `run_agent_finished_proceeds` test.
#[test]
fn run_agent_referencing_a_defined_agent_validates() {
    let dir = dir_with_config(
        r#"
        agent helper { worker claude { } }

        service worker {
          trigger interval { every 1s }
          on_trigger { run_agent helper }
        }
        "#,
    );

    let out = run_subcommand(dir.path(), "validate");

    assert_eq!(
        out.status.code(),
        Some(0),
        "a defined agent reference validates; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A `run_cmd "…" { timeout … }` whose command outlasts a short timeout is cut
/// short through the real escalation ladder (ADR-0037): the timed-out step faults,
/// so the fire aborts before the step after it, and the run completes far under
/// the 30 s the command would otherwise block for.
///
/// The body's `if` guard makes the slow step run on the **first** fire only;
/// because interval fires are serial (no overlap), the next fire — which touches
/// `alive.marker` outside the guard — can only run once fire 1 has finished, which
/// proves the 300 ms timeout actually fired rather than waiting out the sleep.
/// `after.marker` (the step after the timed-out one, inside the faulting body) must
/// be **absent**, proving the timed-out command faulted the run.
#[test]
fn run_cmd_timeout_cuts_short_a_wedged_command() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          on_trigger {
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

    // `alive.marker` only appears on the fire AFTER the faulting one, so observing
    // it proves the timed-out fire already completed — well within the 10 s budget,
    // not the 30 s the `sleep` would take.
    let out = run_observing(dir.path(), "alive.marker");

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        !dir.path().join("after.marker").exists(),
        "the step after the timed-out run_cmd must not have run (the run faulted)"
    );
}

/// An `if file_exists "p" { … }` guard whose path **is present** runs its body:
/// `init` seeds `present.txt`, so the guarded branch writes `out.txt`. Proves the
/// `file_exists` command step acts as a satisfied guard through the whole binary
/// (the engine seam pins the pure gate; this proves it against a real filesystem).
#[test]
fn if_file_exists_true_branch_runs_when_the_path_is_present() {
    let dir = dir_with_config(
        r#"
        service worker {
          init { run_cmd "echo seed > present.txt" }
          trigger interval { every 100ms }
          on_trigger {
            if run_cmd "test ! -f done.marker" {
              if file_exists "present.txt" {
                run_cmd "echo yes > out.txt"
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
        read_trimmed(dir.path(), "out.txt"),
        "yes",
        "the file_exists guard held, so its body ran"
    );
}

/// An `if file_exists "p" { … }` guard whose path is **absent** skips its body:
/// nothing seeds `absent.txt`, so `out.txt` is never written, while the fire still
/// proceeds past the guard to touch the marker.
#[test]
fn if_file_exists_false_branch_skips_when_the_path_is_absent() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          on_trigger {
            if run_cmd "test ! -f done.marker" {
              if file_exists "absent.txt" {
                run_cmd "echo should_not_run > out.txt"
              }
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        !dir.path().join("out.txt").exists(),
        "the file_exists guard failed, so its body was skipped"
    );
}

/// A bare `create_dir "p"` command step (ADR-0033 §6) creates the directory as an
/// observable side effect, then the fire proceeds to the marker.
#[test]
fn create_dir_makes_the_directory() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          on_trigger {
            if run_cmd "test ! -f done.marker" {
              create_dir "made"
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        dir.path().join("made").is_dir(),
        "create_dir made the directory"
    );
}

/// A `delete_dir "p" { recurse true }` command step (ADR-0033 §6) removes a
/// **non-empty** tree that `init` seeded — the recursive reading, distinct from
/// the bare `rmdir` that would fault on a non-empty dir.
#[test]
fn delete_dir_recurse_removes_a_non_empty_tree() {
    let dir = dir_with_config(
        r#"
        service worker {
          init {
            run_cmd "mkdir -p tree/sub"
            run_cmd "touch tree/sub/leaf"
          }
          trigger interval { every 100ms }
          on_trigger {
            if run_cmd "test ! -f done.marker" {
              delete_dir "tree" { recurse true }
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    // `done.marker` is only reached after the recursive delete returned cleanly.
    assert!(
        wait_for(&dir.path().join(DONE), Duration::from_secs(0)),
        "the fire reached the marker after the recursive delete"
    );
    assert!(
        !dir.path().join("tree").exists(),
        "delete_dir recurse removed the whole non-empty tree"
    );
}

/// Characterization: a `run_agent NAME` naming **no** defined agent is *not*
/// rejected at load time — referential validation of `run_agent`/`run_workflow`
/// names is deliberately deferred (validate.rs `TODO(phase-2)`; app/lib.rs notes
/// "an unknown agent name is the interpreter's fault to report at run time"). The
/// undefined-agent fault is enforced at the engine seam instead
/// (`afkd-engine` `run_agent_unknown_agent_faults`).
///
/// This pins the *current* boundary honestly rather than asserting a rejection
/// the code does not perform; if load-time reference validation is added later
/// (the phase-2 work), this test is the intended place to flip to `code(1)` with
/// a diagnostic naming `ghost`.
#[test]
fn run_agent_referencing_an_undefined_agent_is_deferred_to_runtime_not_load() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 1s }
          on_trigger { run_agent ghost }
        }
        "#,
    );

    let out = run_subcommand(dir.path(), "validate");

    assert_eq!(
        out.status.code(),
        Some(0),
        "run_agent reference validation is deferred to runtime (validate.rs TODO phase-2); \
         stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
