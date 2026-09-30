//! End-to-end **step-language** tests through the real binary for constructs
//! whose dispatch was previously only pinned at the engine seam: `run_workflow`,
//! `in_env`, the `else` branch and the boolean guard expressions on `if` (`&&`,
//! `||`, `not`, parens), the terminal `fail` step, and the `detached true` prop on
//! `run_cmd`. Plus the load-time **name resolution** every reference-bearing step
//! shares (ADR-0072 §3): that an undefined name is rejected by `validate`, and that a
//! bare one inside a namespace reaches its own namespace's definition and runs — the
//! `run_agent` half over a `claude` stub, never the real binary.
//!
//! The run-driving tests use the sentinel-guard + `wait_or_kill` idioms from
//! `common`, so assertions are invariant to how many times the interval runs.

mod common;

use std::path::Path;
use std::time::Duration;

use common::*;

/// The `label` of every node of `kind` the service's runs opened, read off their
/// `trace.jsonl` (ADR-0068), in path order.
///
/// A reference step's trace label **is** the name the config handed the engine
/// (`interp::trace_descriptor` clones it straight off the step), so this is where a
/// stamped `run_workflow`/`run_agent`/`in_sandbox` name is observable — without a
/// confinement backend, without a real worker, and without depending on the step
/// succeeding. `service` is the `::` → `.` encoded run-corpus segment.
fn opened_labels(root: &Path, service: &str, kind: &str) -> Vec<String> {
    run_traces(root, service)
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .flat_map(|body| {
            body.lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .filter(|ev| ev["ev"] == "opened" && ev["kind"] == kind)
                .filter_map(|ev| ev["label"].as_str().map(str::to_string))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// `run { run_workflow NAME }` dispatches to the named top-level workflow
/// and runs its body in the same context: the workflow's `run_cmd`s produce the
/// artifact and touch the marker. (The engine seam pins the same-context
/// semantics; this proves dispatch through the whole binary.)
#[test]
fn on_trigger_run_workflow_executes_the_named_workflow() {
    let dir = v1::dir_with_config(
        r#"
        workflow build {
          if run_cmd "test ! -f done.marker" {
            run_cmd "echo built > out.txt"
            run_cmd "touch done.marker"
          }
        }

        service worker {
          trigger interval { every 100ms }
          run { run_workflow build }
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

/// Regression: a **bare** `run_workflow` inside a namespaced service reaches its own
/// namespace's workflow and *runs*. Before the load-time resolution landed, this
/// config validated clean and then crashed on its first run with
/// `unknown workflow 'task'` — a green `validate` in front of a service that could
/// never work. The bare reference is written exactly as an operator would, and the
/// workflow it names sits in the service's namespace.
#[test]
fn a_bare_local_run_workflow_inside_a_namespace_runs_clean() {
    let dir = v1::dir_with_config(
        r#"
        workflow foo::task {
          if run_cmd "test ! -f done.marker" {
            run_cmd "echo WORKFLOW-RAN > out.txt"
            run_cmd "touch done.marker"
          }
        }

        service foo::bosse {
          trigger interval { every 100ms }
          run { run_workflow task }
        }
        "#,
    );

    let out = run_observing(dir.path(), DONE);
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(
        read_trimmed(dir.path(), "out.txt"),
        "WORKFLOW-RAN",
        "the bare reference reached `foo::task`; stderr=\n{stderr}"
    );
    // …and the engine was handed the *stamped* name, not the bare one it cannot find.
    let labels = opened_labels(dir.path(), "foo.bosse", "workflow");
    assert!(
        labels.iter().all(|l| l == "foo::task") && !labels.is_empty(),
        "every `run_workflow` node carries the canonical name; got {labels:?}"
    );
    assert!(!stderr.contains("unknown workflow"), "stderr=\n{stderr}");
}

/// Regression, the `run_agent` half: a **bare** `run_agent` inside a namespaced service
/// reaches its own namespace's agent and the run proceeds past it. The agent's name is
/// non-ASCII so the bare/qualified split is exercised on `::` boundaries rather than on
/// bytes, and the call is written twice — plain, and *retuning* (`worker { … }`), which
/// is the app-side seam `run_workflow` has no equivalent of: `resolved_agents` keys its
/// variant registry on the step's name, so the stamp has to land there too.
///
/// A `claude` stub on `PATH` stands in for the worker. Red before the stamp landed: an
/// unresolved `run_agent` faults, the guarded body aborts, and neither `out.txt` nor the
/// sentinel is ever written.
#[test]
fn a_bare_local_run_agent_inside_a_namespace_runs_clean() {
    let dir = v1::dir_with_config(
        r#"
        agent foo::編集者 { worker claude }

        service foo::bosse {
          trigger interval { every 150ms }
          run {
            if run_cmd "test ! -f done.marker" {
              run_agent 編集者 { prompt "レビューして" }
              run_agent 編集者 { worker { model opus } }
              run_cmd "echo AGENT-RAN > out.txt"
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );
    let stub = stub_claude_dir(dir.path());
    let path = format!(
        "{}:{}",
        stub.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    let child = spawn_headless_with_env(dir.path(), &[], &[("PATH", &path)]);
    let appeared = wait_for(&dir.path().join(DONE), Duration::from_secs(10));
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert!(appeared, "the guarded body completed; stderr=\n{stderr}");
    assert_eq!(
        read_trimmed(dir.path(), "out.txt"),
        "AGENT-RAN",
        "both bare references reached `foo::編集者`; stderr=\n{stderr}"
    );
    let labels = opened_labels(dir.path(), "foo.bosse", "agent");
    assert!(
        labels.iter().all(|l| l == "foo::編集者") && labels.len() >= 2,
        "both `run_agent` nodes carry the canonical name; got {labels:?}"
    );
    assert!(!stderr.contains("unknown agent"), "stderr=\n{stderr}");
}

/// Regression, the `in_sandbox` half: a **bare** `in_sandbox box` inside a namespaced
/// service resolves to that namespace's sandbox at load, so the run-time registry —
/// keyed on the *qualified* definition name — finds it. Before the stamp landed this
/// crashed the first run past a green `validate` (and past a `doctor` that reported no
/// confinement needed at all).
///
/// Observed on the run's own `trace.jsonl`, not on stderr: a fault raised in a `run`
/// body never reaches the daemon console, so a bare `!contains("unknown sandbox")`
/// there could not fail even on the broken tree. The sandbox node's label **is** the
/// step's name as the config handed it over — `box` before this change, `foo::box`
/// after — so it is the stamp itself that is asserted, host-independently: whether a
/// confinement backend then honors the policy is not what this pins. A second,
/// unconfined service touches the sentinel, so the observation does not depend on the
/// confined step succeeding either.
///
/// Host-independent *assertions* still need a host **gate**: a config that declares a
/// sandbox is refused at daemon **start**, for the whole config (`confinement.rs`,
/// `select_confiner` → `Refused`, ADR-0011 §5), so on a `bwrap`-less host the
/// unconfined `ticker` never runs either and `run_observing` panics on the missing
/// sentinel before a label is ever read. `bwrap_available` **alone**, unlike
/// `in_env_binding_crosses_the_sandbox_push` below: that refusal is decided purely on
/// `bwrap` being on `PATH`, so `bwrap`-present-but-userns-denied still starts the
/// daemon, and the label is stamped when the scope *opens* (`interp::trace_descriptor`)
/// — before the confined body runs. The sibling needs the stronger
/// `sandbox_confinement_usable` preflight because it reads a value produced *inside*
/// the confined child; nothing here does.
#[test]
fn a_bare_local_in_sandbox_resolves_to_its_own_namespaces_sandbox() {
    if !bwrap_available() {
        eprintln!("skipping: `bwrap` not on PATH (in_sandbox needs a confiner)");
        return;
    }

    let dir = v1::dir_with_config(
        r#"
        sandbox foo::box {
          network    none
          read_write "/tmp"
          read_write "@{run:scratch_dir}"
          read_only  "/usr"
        }

        service foo::bosse {
          trigger interval { every 100ms }
          run { in_sandbox box { run_cmd "echo OK" } }
        }

        service ticker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" { run_cmd "touch done.marker" }
          }
        }
        "#,
    );

    let out = run_observing(dir.path(), DONE);
    let stderr = String::from_utf8_lossy(&out.stderr);

    let labels = opened_labels(dir.path(), "foo.bosse", "sandbox");
    assert!(
        !labels.is_empty(),
        "`foo::bosse` ran and opened its sandbox scope; stderr=\n{stderr}"
    );
    assert!(
        labels.iter().all(|l| l == "foo::box"),
        "every `in_sandbox` node carries the canonical name; got {labels:?}"
    );
    // The fault the stamp removes, read where it would actually land: a `run`-body
    // fault is written to that run's `run.log`, and only a `init`/`cleanup` one is
    // echoed to the console.
    let logs: String = run_logs(dir.path(), "foo.bosse")
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .collect();
    assert!(
        !logs.contains("unknown sandbox") && !stderr.contains("unknown sandbox"),
        "no run faulted on the reference; run.log=\n{logs}\nstderr=\n{stderr}"
    );
}

/// Write an executable `claude` shell stub under `root` and return its directory, for
/// a caller that leads the daemon's `PATH` with it. The stub answers `--version` (the
/// readiness probe's contract) and otherwise prints the terminal `stream-json` success
/// envelope, which `classify` maps to `Finished` so `run_agent` proceeds to the next
/// step — enough to drive a `run_agent` *reference* end to end without a real worker.
fn stub_claude_dir(root: &Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let stub = root.join("stub");
    std::fs::create_dir_all(&stub).expect("mk stub dir");
    let claude = stub.join("claude");
    std::fs::write(
        &claude,
        "#!/bin/sh\n\
         if [ \"$1\" = \"--version\" ]; then echo \"afkd-stub-claude 0.0.0\"; exit 0; fi\n\
         printf '%s\\n' '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"done\",\"num_turns\":1}'\n",
    )
    .expect("write stub claude");
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).expect("mark +x");
    stub
}

/// An `in_env` literal binding reaches the spawned command's environment: the
/// `run_cmd` inside the block sees `$GREETING` expanded to the bound value. (The
/// interp tests cover passthrough/scoping via doubles; this proves the binding
/// is wired through to a real spawned process e2e — and covers `env`/`pass`
/// indirectly, since `in_env` is the same binding machinery.)
#[test]
fn in_env_binding_is_visible_to_run_cmd() {
    let dir = v1::dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          run {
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

/// An `in_env` binding stays visible on **every** iteration of a nested `times`
/// loop — the boundary the container step introduces (looping the body) must not
/// drop the binding pushed outside it. Two iterations each `printf '%s' "$K"` (no
/// newline) append to `out`, so a binding present on both yields exactly `"vv"`.
/// The `== "vv"` check is load-bearing: a binding missing on either pass
/// would leave `"v"` or `""`, never `"vv"`. The first-run guard makes the whole
/// body run once overall, so the `>>` accumulation is deterministic regardless of
/// how many times the interval runs. No external capability — runs anywhere.
#[test]
fn in_env_binding_reaches_every_times_iteration() {
    let dir = v1::dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" {
              in_env { K "v" } {
                times 2 { run_cmd "printf '%s' \"$K\" >> out" }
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
        read_trimmed(dir.path(), "out"),
        "vv",
        "the in_env binding was visible on every times iteration"
    );
}

/// An `in_env` binding reaches **every** branch of a nested `in_parallel` fan-out.
/// The two branches write **distinct** files (`a`, `b`) — no write-collision, and
/// ordering is irrelevant since each is asserted independently. Asserting both
/// `a == "v"` **and** `b == "v"` proves the binding crossed the fan-out into every
/// branch: a branch that missed the binding would leave its file empty. No
/// external capability — runs anywhere.
#[test]
fn in_env_binding_reaches_every_parallel_branch() {
    let dir = v1::dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" {
              in_env { K "v" } {
                in_parallel {
                  run_cmd "printf '%s' \"$K\" > a"
                  run_cmd "printf '%s' \"$K\" > b"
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
    assert_eq!(
        read_trimmed(dir.path(), "a"),
        "v",
        "the in_env binding reached the first parallel branch"
    );
    assert_eq!(
        read_trimmed(dir.path(), "b"),
        "v",
        "the in_env binding reached the second parallel branch"
    );
}

/// An `in_env` binding survives the `in_sandbox locked` confinement push: the
/// binding is pushed *outside* the sandbox, and the confined `run_cmd` inside must
/// still see `$K`. The confined CWD is the run dir (absolute), so `out` lands in the
/// main dir and survives — a **direct value read** (`out == "v"`) is the proof the
/// binding crossed the `bwrap` boundary. Gated (loud-skip, in this order) on
/// `bwrap_available` then the `sandbox_confinement_usable` preflight (which also
/// skips when `bwrap` is present but user namespaces are denied); **no**
/// `git_available` — there is no worktree/HEAD here.
#[test]
fn in_env_binding_crosses_the_sandbox_push() {
    if !bwrap_available() {
        eprintln!("skipping: `bwrap` not on PATH (in_sandbox needs a confiner)");
        return;
    }
    if !sandbox_confinement_usable() {
        eprintln!("skipping: confined runs cannot execute here (user namespaces denied?)");
        return;
    }

    let dir = v1::dir_with_config(
        r#"
        sandbox locked { network none; read_only "/usr" "/etc" }
        service worker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" {
              in_env { K "v" } {
                in_sandbox locked { run_cmd "printf '%s' \"$K\" > out" }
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
        read_trimmed(dir.path(), "out"),
        "v",
        "the in_env binding crossed the sandbox confinement push"
    );
}

/// A `run_agent NAME` whose `NAME` names a defined top-level `agent` (with a
/// `worker claude { }` block) validates cleanly (exit 0): resolution routes
/// through the whole load path without ever spawning a worker. The e2e
/// complement to the engine-seam `run_agent_finished_proceeds` test.
#[test]
fn run_agent_referencing_a_defined_agent_validates() {
    let dir = v1::dir_with_config(
        r#"
        agent helper { worker claude { } }

        service worker {
          trigger interval { every 1s }
          run { run_agent helper }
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
/// so the run aborts before the step after it, and the run completes far under
/// the 30 s the command would otherwise block for.
///
/// The body's `if` guard makes the slow step run on the **first** run only;
/// because interval runs are serial (no overlap), the next run — which touches
/// `alive.marker` outside the guard — can only run once run 1 has finished, which
/// proves the 300 ms timeout actually fired rather than waiting out the sleep.
/// `after.marker` (the step after the timed-out one, inside the faulting body) must
/// be **absent**, proving the timed-out command faulted the run.
#[test]
fn run_cmd_timeout_cuts_short_a_wedged_command() {
    let dir = v1::dir_with_config(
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

    // `alive.marker` only appears on the run AFTER the faulting one, so observing
    // it proves the timed-out run already completed — well within the 10 s budget,
    // not the 30 s the `sleep` would take.
    let out = run_observing(dir.path(), "alive.marker");

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        !dir.path().join("after.marker").exists(),
        "the step after the timed-out run_cmd must not have run (the run faulted)"
    );
}

/// An `if is_file "p" { … }` guard whose path **is present** runs its body:
/// `init` seeds `present.txt`, so the guarded branch writes `out.txt`. Proves the
/// `is_file` command step acts as a satisfied guard through the whole binary
/// (the engine seam pins the pure gate; this proves it against a real filesystem).
#[test]
fn if_is_file_true_branch_runs_when_the_path_is_present() {
    let dir = v1::dir_with_config(
        r#"
        service worker {
          init { run_cmd "echo seed > present.txt" }
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" {
              if is_file "present.txt" {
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
        "the is_file guard held, so its body ran"
    );
}

/// An `if is_file "p" { … }` guard whose path is **absent** skips its body:
/// nothing seeds `absent.txt`, so `out.txt` is never written, while the run still
/// proceeds past the guard to touch the marker.
#[test]
fn if_is_file_false_branch_skips_when_the_path_is_absent() {
    let dir = v1::dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" {
              if is_file "absent.txt" {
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
        "the is_file guard failed, so its body was skipped"
    );
}

/// The predicate triad splits **existence** from **type**, against a real
/// filesystem: `init` seeds a regular file and a directory, then one run proves
///
/// - `path_exists` is kind-blind — it holds for both `afile` and `adir`;
/// - `path_exists "adir" && not is_file "adir"` holds, the exists-but-not-a-file
///   reading the old `file_exists`/`dir_exists` pair could not express;
/// - `is_dir "adir"` holds, so the type predicate agrees with the kind on disk.
#[test]
fn path_exists_holds_for_a_directory_where_is_file_does_not() {
    let dir = v1::dir_with_config(
        r#"
        service worker {
          init { run_cmd "mkdir -p adir && echo seed > afile" }
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" {
              if path_exists "afile" && path_exists "adir" {
                run_cmd "echo both > both.txt"
              }
              if path_exists "adir" && not is_file "adir" {
                run_cmd "echo split > split.txt"
              }
              if is_dir "adir" {
                run_cmd "echo dir > isdir.txt"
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
        read_trimmed(dir.path(), "both.txt"),
        "both",
        "path_exists is kind-blind: it holds for a regular file and a directory"
    );
    assert_eq!(
        read_trimmed(dir.path(), "split.txt"),
        "split",
        "a directory exists but is not a file — the case the old pair could not state"
    );
    assert_eq!(
        read_trimmed(dir.path(), "isdir.txt"),
        "dir",
        "is_dir holds for the directory"
    );
}

/// A bare `create_dir "p"` command step (ADR-0033 §6) creates the directory as an
/// observable side effect, then the run proceeds to the marker.
#[test]
fn create_dir_makes_the_directory() {
    let dir = v1::dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          run {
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
    let dir = v1::dir_with_config(
        r#"
        service worker {
          init {
            run_cmd "mkdir -p tree/sub"
            run_cmd "touch tree/sub/leaf"
          }
          trigger interval { every 100ms }
          run {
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
        "the run reached the marker after the recursive delete"
    );
    assert!(
        !dir.path().join("tree").exists(),
        "delete_dir recurse removed the whole non-empty tree"
    );
}

/// A `run_agent NAME` naming **no** defined agent is rejected at load: the
/// reference is resolved against the defined agents by `validate::resolve_step_refs`,
/// so `validate` exits 1 with a diagnostic naming the reference as written and a fix
/// line offering the defined agent it typos. The engine's `unknown agent` fault stays
/// as the unreachable backstop (`afkd-engine` `run_agent_unknown_agent_faults`).
///
/// This test used to pin the opposite — the deferral ADR-0004 left as `TODO(phase-2)`,
/// which let a service crash on its first run past a green `validate`.
#[test]
fn run_agent_referencing_an_undefined_agent_is_rejected_at_load() {
    let dir = v1::dir_with_config(
        r#"
        agent ghostwriter { worker claude { model sonnet } }
        service worker {
          trigger interval { every 1s }
          run { run_agent ghostwritter }
        }
        "#,
    );

    let out = run_subcommand(dir.path(), "validate");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    assert_eq!(out.status.code(), Some(1), "{combined}");
    assert!(
        combined.contains("Unknown agent `ghostwritter`"),
        "{combined}"
    );
    assert!(
        combined.contains("Did you mean `ghostwriter`?"),
        "the fix line offers the defined agent:\n{combined}"
    );
}

/// The `run_workflow` twin of the test above: an undefined procedure name is the
/// same load-time fault, in the same shape.
#[test]
fn run_workflow_referencing_an_undefined_workflow_is_rejected_at_load() {
    let dir = v1::dir_with_config(
        r#"
        workflow nightly_deploy { run_cmd "true" }
        service worker {
          trigger interval { every 1s }
          run { run_workflow nightly_deply }
        }
        "#,
    );

    let out = run_subcommand(dir.path(), "validate");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    assert_eq!(out.status.code(), Some(1), "{combined}");
    assert!(
        combined.contains("Unknown workflow `nightly_deply`"),
        "{combined}"
    );
    assert!(
        combined.contains("Did you mean `nightly_deploy`?"),
        "the fix line offers the defined workflow:\n{combined}"
    );
}

/// `if … { A } else { B }` with a **false** guard runs the `else` branch and not
/// the `then` branch (ADR-0039). The guard is `is_file "absent.txt"` on a path
/// nothing seeds, which collapses to a clean false, so the interpreter descends
/// `else_body`. Asserting `else.txt` is present **and** `then.txt` is absent pins
/// exactly-one-branch: the false guard took the else, never the then.
#[test]
fn if_else_runs_the_else_branch_when_the_guard_is_false() {
    let dir = v1::dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" {
              if is_file "absent.txt" {
                run_cmd "echo then > then.txt"
              } else {
                run_cmd "echo else > else.txt"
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
        read_trimmed(dir.path(), "else.txt"),
        "else",
        "the false guard ran the else branch"
    );
    assert!(
        !dir.path().join("then.txt").exists(),
        "the then branch must not run when the guard is false (exactly one branch)"
    );
}

/// `if not <guard> { … }` flips the guard's collapsed truthiness (ADR-0039), so
/// the body runs exactly when the guard did **not** cleanly succeed. `init` seeds
/// `present.txt`; two negated conditionals then pin both directions in one run:
/// `not is_file "absent.txt"` is a clean-false guard, so its negation is true
/// and `negated.txt` is written; `not is_file "present.txt"` is a true guard,
/// so its negation is false and `converse.txt` is skipped. The blessed `is_file`
/// predicate is used (not `if not run_cmd`) to sidestep the clean-false/error
/// collapse ADR-0039 flags.
#[test]
fn if_not_negates_the_guard() {
    let dir = v1::dir_with_config(
        r#"
        service worker {
          init { run_cmd "echo seed > present.txt" }
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" {
              if not is_file "absent.txt" {
                run_cmd "echo ran > negated.txt"
              }
              if not is_file "present.txt" {
                run_cmd "echo no > converse.txt"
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
        read_trimmed(dir.path(), "negated.txt"),
        "ran",
        "not on a clean-false guard ran the body the bare form would skip"
    );
    assert!(
        !dir.path().join("converse.txt").exists(),
        "not on a true guard skipped the body the bare form would run"
    );
}

/// Boolean expression guards (ADR-0053) through the real binary: `&&`, `||`,
/// `not`, and parens, plus the short-circuit contract on a **side-effecting**
/// right operand. `init` seeds `seed.txt`, and one run exercises all three shapes:
///
/// - `is_file "seed.txt" && not is_file "absent.txt"` holds, writing
///   `and.txt`;
/// - `run_cmd "true" || run_cmd "echo rhs > shortcircuit.txt"` holds on its left
///   operand, so `or.txt` is written and `shortcircuit.txt` is **never created** —
///   the right-hand command was not spawned;
/// - `not (is_file "absent.txt" || is_file "absent2.txt")` holds, writing
///   `paren.txt`.
///
/// The absent `shortcircuit.txt` is the only observation that proves short-circuit
/// rather than mere truthiness, which is why the `||` operands are commands.
#[test]
fn boolean_expression_guards_compose_and_short_circuit() {
    let dir = v1::dir_with_config(
        r#"
        service worker {
          init { run_cmd "echo seed > seed.txt" }
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" {
              if is_file "seed.txt" && not is_file "absent.txt" {
                run_cmd "echo and > and.txt"
              }
              if run_cmd "true" || run_cmd "echo rhs > shortcircuit.txt" {
                run_cmd "echo or > or.txt"
              }
              if not (is_file "absent.txt" || is_file "absent2.txt") {
                run_cmd "echo paren > paren.txt"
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
        read_trimmed(dir.path(), "and.txt"),
        "and",
        "`&&` with a `not` right operand held"
    );
    assert_eq!(
        read_trimmed(dir.path(), "or.txt"),
        "or",
        "`||` held on its left operand"
    );
    assert_eq!(
        read_trimmed(dir.path(), "paren.txt"),
        "paren",
        "`not (… || …)` held"
    );
    assert!(
        !dir.path().join("shortcircuit.txt").exists(),
        "`||` short-circuited: the side-effecting right operand was never spawned"
    );
}

/// A `fail "reason"` step is terminal (ADR-0039): it yields `Signal::Fault` and
/// aborts the enclosing sequence, so **no step after it in the same body runs**.
/// Because nothing after `fail` executes, there is no trailing sentinel inside the
/// faulting branch; instead the timeout-test liveness idiom is reused — the first
/// run does the fail-work under the guard, and `alive.marker` (touched *outside*
/// the guard, reached only on the next serial run) is the observable "the faulting
/// run completed" signal. Asserting `after.marker` absent proves the abort, while
/// `before.marker` present proves the pre-`fail` step ran. The `fail "boom"` form
/// exercises the reason-carrying path; the reason text is not e2e-observable (it
/// routes to the drained TUI scrollback), so it is not asserted.
#[test]
fn fail_step_aborts_the_run_with_its_reason() {
    let dir = v1::dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f before.marker" {
              run_cmd "touch before.marker"
              fail "boom"
              run_cmd "touch after.marker"
            }
            run_cmd "touch alive.marker"
          }
        }
        "#,
    );

    // `alive.marker` only appears on the run AFTER the faulting one, so observing
    // it proves the faulting run already completed.
    let out = run_observing(dir.path(), "alive.marker");

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        dir.path().join("before.marker").exists(),
        "the step before `fail` ran"
    );
    assert!(
        !dir.path().join("after.marker").exists(),
        "the step after `fail` must not run (the run faulted)"
    );
}

/// A `fail` inside a workflow invoked via `run_workflow` propagates *out of the
/// workflow* and faults the run (ADR-0039), so a step placed after the
/// `run_workflow` call in `on_trigger` does not run — the distinguishing behaviour
/// vs. the in-line `fail` test: here the fault crosses the `run_workflow` boundary.
/// Same liveness idiom as the in-line case: `wf_before.marker` (touched by the
/// workflow before its `fail`) both proves the pre-`fail` work ran and gates the
/// first run; `alive.marker` outside the guard, on the next serial run, is the
/// completion sentinel. Asserting `after_call.marker` absent proves the fault
/// aborted `on_trigger` after crossing the boundary.
#[test]
fn fail_in_a_workflow_propagates_to_the_trigger_on_fail() {
    let dir = v1::dir_with_config(
        r#"
        workflow boom {
          run_cmd "touch wf_before.marker"
          fail "kaboom"
          run_cmd "touch wf_after.marker"
        }

        service worker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f wf_before.marker" {
              run_workflow boom
              run_cmd "touch after_call.marker"
            }
            run_cmd "touch alive.marker"
          }
        }
        "#,
    );

    let out = run_observing(dir.path(), "alive.marker");

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        dir.path().join("wf_before.marker").exists(),
        "the workflow's step before `fail` ran"
    );
    assert!(
        !dir.path().join("after_call.marker").exists(),
        "the step after `run_workflow` must not run (the fail crossed the workflow boundary)"
    );
}

/// A `fail` inside a phase workflow propagates across **two** `run_workflow`
/// levels — the shape (`run → run_workflow orchestrator
/// → run_workflow phase_a`). `phase_a` fails, and the fault must cross *both*
/// boundaries: `phase_a → orchestrator` (so the orchestrator's later
/// `run_workflow phase_b` never runs) and `orchestrator → run` (so the step after
/// the outer `run_workflow` never runs). The single-level sibling above pins one
/// boundary; this pins the composition depth.
///
/// Same liveness idiom as the sibling: `phase_a_before.marker` (touched by
/// `phase_a` before its `fail`) both proves the pre-`fail` step ran and gates the
/// first run; `alive.marker`, touched *outside* the once-guard, lands on the next
/// serial run (the guard now sees the pre-`fail` marker and skips the faulting
/// block) as the completion sentinel that does not itself depend on the faulting
/// run. `phase_b.marker` and `after_orch.marker` absent are the two not-run
/// markers, one per boundary crossed. No sandbox, so no gating.
#[test]
fn fail_in_a_phase_propagates_across_two_run_workflow_levels() {
    let dir = v1::dir_with_config(
        r#"
        workflow phase_a {
          run_cmd "touch phase_a_before.marker"
          fail "boom"
          run_cmd "touch phase_a_after.marker"
        }

        workflow phase_b {
          run_cmd "touch phase_b.marker"
        }

        workflow orchestrator {
          run_workflow phase_a
          run_workflow phase_b
        }

        service worker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f phase_a_before.marker" {
              run_workflow orchestrator
              run_cmd "touch after_orch.marker"
            }
            run_cmd "touch alive.marker"
          }
        }
        "#,
    );

    let out = run_observing(dir.path(), "alive.marker");

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        dir.path().join("phase_a_before.marker").exists(),
        "the step before `fail` in the failing phase ran"
    );
    assert!(
        !dir.path().join("phase_b.marker").exists(),
        "the orchestrator's later `run_workflow phase_b` must not run \
         (the fault crossed phase_a → orchestrator)"
    );
    assert!(
        !dir.path().join("after_orch.marker").exists(),
        "the step after the outer `run_workflow` must not run \
         (the fault crossed orchestrator → run)"
    );
}

/// A `run_cmd "…" { detached true }` step launches the child and returns
/// immediately (ADR-0040), so the sequence does not block on it. The detached
/// child busy-waits on `release.marker`, which the sequence touches only *after* a
/// later step has already written `after.marker`. `after.marker` therefore lands
/// while the child is still blocked — proof the sequence did not wait for the
/// child. Synchronisation is purely file-based (never `sleep`); the sentinel is the
/// child's own `child.marker`, so by quit time the child has finished and nothing
/// lingers. Were `detached` to block, the run would wait on a child that waits on
/// a `release.marker` the run never reaches → deadlock → `wait_or_kill` fails the
/// test loudly.
#[test]
fn run_cmd_detached_does_not_block_the_sequence() {
    let dir = v1::dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" {
              run_cmd "until test -f release.marker; do :; done; touch child.marker" { detached true }
              run_cmd "touch after.marker"
              run_cmd "touch release.marker"
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    // `child.marker` is the child's own artifact: observing it proves the child ran
    // to completion, so no detached process lingers at graceful quit.
    let out = run_observing(dir.path(), "child.marker");

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        dir.path().join("after.marker").exists(),
        "the step after the detached run_cmd ran while the child was still blocked (non-blocking)"
    );
}

/// A `run_cmd "…" { detached true }` child keeps running past the step's return
/// and produces its own observable artifact independently (ADR-0040). The child
/// blocks on `gate.marker`, which the sequence touches in the step *after* the
/// detached `run_cmd` returned; the child can only write `child.marker` once the
/// gate exists. `child.marker` appearing therefore proves the child was still alive
/// and doing work after the detached step returned — a file-based happens-after
/// edge, never a `sleep`. The child self-terminates (write marker, exit) and its
/// marker is the sentinel, so it has finished before the graceful `q` drains.
#[test]
fn run_cmd_detached_child_outlives_the_step() {
    let dir = v1::dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          run {
            if run_cmd "test ! -f done.marker" {
              run_cmd "until test -f gate.marker; do :; done; touch child.marker" { detached true }
              run_cmd "touch gate.marker"
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let out = run_observing(dir.path(), "child.marker");

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        dir.path().join("child.marker").exists(),
        "the detached child produced its artifact after the step returned (outlives the step)"
    );
}
