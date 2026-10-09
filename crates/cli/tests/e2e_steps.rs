//! End-to-end **statement** tests through the real binary for the constructs whose dispatch
//! is otherwise only pinned at the evaluator seam: proc calls and the failure that crosses
//! them, agent sends and sends on a session value, `with env.vars`, `parallel`, `if`/`else`
//! with the boolean guards (`&&`, `||`, `!`, parens), the terminal `fail`,
//! `sh(…, detached=true)`, `sh`'s list form and the `fs.*` predicates and actions. Plus the load-time **name
//! resolution** every reference shares (lang-v2 §3.5): that an undefined name is rejected
//! by `validate`, and that a bare one inside a package reaches its own package's definition
//! and runs — the send half over a `claude` stub, never the real binary.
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
/// A reference's trace label **is** the identity load resolved it to (`pkg.name`,
/// lang-v2 §3.6), so this is where a resolved send or sandbox name is observable —
/// without a real worker, and without depending on the statement succeeding.
/// `service` is the run-corpus segment, the service's own identity.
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

/// A **bare** agent send inside a package's service reaches its own package's agent and
/// the run proceeds past it. The prompt is non-ASCII and multi-word, so the send carries
/// real text rather than a placeholder. A `claude` stub on `PATH` stands in for the
/// worker: an unresolved or faulting send would abort the guarded body, and neither
/// `out.txt` nor the sentinel would ever be written.
#[test]
fn a_package_local_send_reaches_its_packages_agent() {
    let dir = dir_with_config(
        r#"

import "foo"
"#,
    );
    write_sibling(
        dir.path(),
        "foo/foo.afkd",
        r#"import "core"; import "core:interval"; import "vendor:claude"

editor :: agent(claude) {
  timeout 1m
}

bosse :: service(interval) {
  every 150ms

  on_run(run: core.Run) {
    if sh("test ! -f done.marker").ok {
      editor <- "レビューして — 日本"
      $ echo AGENT-RAN > out.txt
      $ touch done.marker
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
        "the bare send reached `foo.editor`; stderr=\n{stderr}"
    );
    let labels = opened_labels(dir.path(), "foo.bosse", "agent");
    assert!(
        labels.iter().all(|l| l == "foo.editor") && !labels.is_empty(),
        "every send node carries the package-qualified identity; got {labels:?}"
    );
}

/// A **bare** `with sandbox(jail)` inside a package's service resolves to that package's
/// sandbox at load, so the run-time registry — keyed on the qualified identity — finds
/// it, and the confined command runs.
///
/// Observed on the run's own `trace.jsonl` as well as on disk: the sandbox node's label
/// **is** the identity the scope was handed (`foo.jail`), and `ok.txt` is written from
/// inside the confined child. A second, unconfined service touches the sentinel, so the
/// observation does not depend on the confined statement succeeding. The same host gates
/// as `env_vars_overlay_crosses_the_sandbox_push`: `bwrap` on `PATH`, and a preflight
/// that a confined child can actually execute here.
// Proves, once the gap closes, that a package-local sandbox confines a command that runs.
#[test]
#[ignore = "select_confiner never walks v2 `with sandbox(…)` scopes (app/src/lib.rs Step::Code arm), so a confined spawn fails closed"]
fn a_package_local_sandbox_resolves_to_its_packages_sandbox() {
    if !bwrap_available() {
        eprintln!("skipping: `bwrap` not on PATH (with sandbox needs a confiner)");
        return;
    }
    if !sandbox_confinement_usable() {
        eprintln!("skipping: confined runs cannot execute here (user namespaces denied?)");
        return;
    }

    let dir = dir_with_config(
        r#"import "core"; import "core:interval"

import "foo"

ticker :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    if sh("test ! -f done.marker").ok {
      $ touch done.marker
    }
  }
}
"#,
    );
    write_sibling(
        dir.path(),
        "foo/foo.afkd",
        r#"import "core"; import "core:interval"

jail :: sandbox {
  network    none
  read_write [ "/tmp" ]
  read_only  [ "/usr" ]
}

bosse :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    $ echo before
    with sandbox(jail) {
      $ echo OK > ok.txt
    }
  }
}
"#,
    );

    let out = run_observing(dir.path(), DONE);
    let stderr = String::from_utf8_lossy(&out.stderr);

    let labels = opened_labels(dir.path(), "foo.bosse", "sandbox");
    assert!(
        !labels.is_empty(),
        "`foo.bosse` ran and opened its sandbox scope; stderr=\n{stderr}"
    );
    assert!(
        labels.iter().all(|l| l == "foo.jail"),
        "every sandbox node carries the package-qualified identity; got {labels:?}"
    );
    // A run-body fault is written to that run's `run.log`; only an `on_start`/`on_stop`
    // one is echoed to the console.
    let logs: String = run_logs(dir.path(), "foo.bosse")
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .collect();
    assert!(
        !logs.contains("unknown sandbox") && !stderr.contains("unknown sandbox"),
        "no run faulted on the reference; run.log=\n{logs}\nstderr=\n{stderr}"
    );
    assert_eq!(
        read_trimmed(dir.path(), "ok.txt"),
        "OK",
        "the confined command ran; run.log=\n{logs}"
    );
}

/// Write an executable `claude` shell stub under `root` and return its directory, for
/// a caller that leads the daemon's `PATH` with it. The stub answers `--version` (the
/// readiness probe's contract) and otherwise prints the terminal `stream-json` success
/// envelope, which `classify` maps to `Finished` so the send succeeds and the run
/// proceeds — enough to drive a send end to end without a real worker.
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

/// A `with env.vars` overlay reaches **every** branch of a nested `parallel` fan-out.
/// The two branches write **distinct** files (`a`, `b`) — no write-collision, and
/// ordering is irrelevant since each is asserted independently. Asserting both
/// `a == "v"` **and** `b == "v"` proves the overlay crossed the fan-out into every
/// branch: a branch that missed it would leave its file empty. No external capability —
/// runs anywhere.
#[test]
fn env_vars_overlay_reaches_every_parallel_branch() {
    let dir = dir_with_config(
        r#"import "core"; import "core:env"; import "core:interval"

worker :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    if sh("test ! -f done.marker").ok {
      with env.vars({ K: "v" }) {
        parallel {
          $ printf '%s' "$K" > a
          $ printf '%s' "$K" > b
        }
      }
      $ touch done.marker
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
        "the overlay reached the first parallel branch"
    );
    assert_eq!(
        read_trimmed(dir.path(), "b"),
        "v",
        "the overlay reached the second parallel branch"
    );
}

/// A `with env.vars` overlay survives the `with sandbox(locked)` confinement push: the
/// overlay is pushed *outside* the sandbox, and the confined command inside must still
/// see `$K`. The confined CWD is the work dir (absolute), so `out` lands in the main dir
/// and survives — a **direct value read** (`out == "v"`) is the proof the overlay crossed
/// the `bwrap` boundary. Gated (loud-skip, in this order) on `bwrap_available` then the
/// `sandbox_confinement_usable` preflight (which also skips when `bwrap` is present but
/// user namespaces are denied); **no** `git_available` — there is no worktree here.
// Proves, once the gap closes, that an env overlay reaches a command confined inside it.
#[test]
#[ignore = "select_confiner never walks v2 `with sandbox(…)` scopes (app/src/lib.rs Step::Code arm), so a confined spawn fails closed"]
fn env_vars_overlay_crosses_the_sandbox_push() {
    if !bwrap_available() {
        eprintln!("skipping: `bwrap` not on PATH (with sandbox needs a confiner)");
        return;
    }
    if !sandbox_confinement_usable() {
        eprintln!("skipping: confined runs cannot execute here (user namespaces denied?)");
        return;
    }

    let dir = dir_with_config(
        r#"import "core"; import "core:env"; import "core:interval"

locked :: sandbox {
  network   none
  read_only [ "/usr", "/etc" ]
}

worker :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    if sh("test ! -f done.marker").ok {
      with env.vars({ K: "v" }) {
        with sandbox(locked) {
          $ printf '%s' "$K" > out
        }
      }
      $ touch done.marker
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
        "the overlay crossed the sandbox confinement push"
    );
}

/// The `fs` predicates split **existence** from **type**, against a real filesystem:
/// `on_start` seeds a regular file and a directory, then one run proves
///
/// - `fs.exists` is kind-blind — it holds for both `afile` and `adir`;
/// - `fs.exists("adir") && !fs.is_file("adir")` holds, the exists-but-not-a-file reading;
/// - `fs.is_dir("adir")` and `fs.is_file("afile")` hold, so each type predicate agrees
///   with the kind on disk;
/// - `!fs.is_file("absent.txt")` holds, so a missing path is a clean `false`, not a fault.
#[test]
fn fs_predicates_split_existence_from_type() {
    let dir = dir_with_config(
        r#"import "core"; import "core:fs"; import "core:interval"

worker :: service(interval) {
  every 100ms

  on_start() {
    $ mkdir -p adir && echo seed > afile
  }

  on_run(run: core.Run) {
    if sh("test ! -f done.marker").ok {
      if fs.exists("afile") && fs.exists("adir") {
        $ echo both > both.txt
      }
      if fs.exists("adir") && !fs.is_file("adir") {
        $ echo split > split.txt
      }
      if fs.is_dir("adir") {
        $ echo dir > isdir.txt
      }
      if fs.is_file("afile") {
        $ echo file > isfile.txt
      }
      if !fs.is_file("absent.txt") {
        $ echo no > absent.txt.no
      }
      $ touch done.marker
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
        "fs.exists is kind-blind: it holds for a regular file and a directory"
    );
    assert_eq!(
        read_trimmed(dir.path(), "split.txt"),
        "split",
        "a directory exists but is not a file"
    );
    assert_eq!(
        read_trimmed(dir.path(), "isdir.txt"),
        "dir",
        "fs.is_dir holds for the directory"
    );
    assert_eq!(
        read_trimmed(dir.path(), "isfile.txt"),
        "file",
        "fs.is_file holds for the regular file"
    );
    assert_eq!(
        read_trimmed(dir.path(), "absent.txt.no"),
        "no",
        "a missing path is a clean false"
    );
}

/// The `fs` actions (lang-v2 §14.2) act on the disk: `fs.make_dir(…, parents=true)`
/// creates a nested directory, `fs.remove_dir(…, recursive=true)` removes a **non-empty**
/// tree `on_start` seeded (the recursive reading, distinct from a bare `rmdir` that would
/// fault on it), and `fs.remove_file(…, force=true)` on a missing path is a no-op rather
/// than a fault. Each error is checked and fails the run before the marker (lang-v2 §7.9):
/// the marker is only reached once all three returned cleanly.
#[test]
fn fs_make_dir_remove_dir_and_remove_file_act_on_the_disk() {
    let dir = dir_with_config(
        r#"import "core"; import "core:fs"; import "core:interval"

worker :: service(interval) {
  every 100ms

  on_start() {
    $ mkdir -p tree/sub
    $ touch tree/sub/leaf
  }

  on_run(run: core.Run) {
    if sh("test ! -f done.marker").ok {
      made := fs.make_dir("made/deep", parents=true)
      if made != nil { fail("fs.make_dir: #{made.message}") }
      removed := fs.remove_dir("tree", recursive=true)
      if removed != nil { fail("fs.remove_dir: #{removed.message}") }
      gone := fs.remove_file("nope.txt", force=true)
      if gone != nil { fail("fs.remove_file: #{gone.message}") }
      $ touch done.marker
    }
  }
}
"#,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        dir.path().join("made/deep").is_dir(),
        "fs.make_dir with parents made the nested directory"
    );
    assert!(
        !dir.path().join("tree").exists(),
        "fs.remove_dir recursive removed the whole non-empty tree"
    );
}

/// `fs.write_file` (lang-v2 §14.2) writes through the real filesystem seam and
/// `fs.read_file` reads back the very text: multi-line, wide, with quotes, a `$`, a
/// backtick and a backslash that no shell got to touch. The write replaces a longer file
/// `on_start` seeded whole, leaves no temp file beside it, and into a missing directory
/// hands back `no such directory` without making the directory.
#[test]
fn fs_write_file_round_trips_through_fs_read_file_on_the_disk() {
    let dir = dir_with_config(
        r##"import "core"; import "core:fs"; import "core:interval"

NOTES :: "# 計画 — \"plan\" ✓\nit's $HOME and `ls` \\ tail\n\nlast line, 日本語\n"

worker :: service(interval) {
  every 100ms

  on_start() {
    $ mkdir -p out
    $ printf '%0300d\n' 0 > out/notes.md
  }

  on_run(run: core.Run) {
    if sh("test ! -f done.marker").ok {
      fs.write_file("out/notes.md", NOTES)
      back, read_err := fs.read_file("out/notes.md")
      if read_err == nil && back == NOTES {
        $ touch same.marker
      }
      err := fs.write_file("missing/notes.md", "x")
      if err != nil {
        $ printf %s #{err.message} > reason.txt
      }
      $ touch done.marker
    }
  }
}
"##,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        dir.path().join("same.marker").exists(),
        "fs.read_file read back what fs.write_file wrote"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("out/notes.md")).unwrap(),
        "# 計画 — \"plan\" ✓\nit's $HOME and `ls` \\ tail\n\nlast line, 日本語\n",
        "the disk holds the text byte for byte, none of the longer old file left"
    );
    assert_eq!(read_trimmed(dir.path(), "reason.txt"), "no such directory");
    assert!(
        !dir.path().join("missing").exists(),
        "a missing parent is never made"
    );
    let names: Vec<_> = std::fs::read_dir(dir.path().join("out"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(names, ["notes.md"], "no temp file is left beside it");
}

/// A send to, and a call of, a name that nothing defines are both rejected at load:
/// `validate` exits 1 with one §18.1 error per reference, each naming it as written and
/// hinting at the defined name it typos. The evaluator never meets either, so a service
/// cannot crash on its first run past a green `validate`.
#[test]
fn undefined_agent_and_proc_names_are_rejected_at_load() {
    let dir = dir_with_config(
        r#"import "core"; import "core:interval"; import "vendor:claude"

ghostwriter :: agent(claude) {
  model "sonnet"
}

nightly_deploy :: proc() {
  $ true
}

worker :: service(interval) {
  every 1s

  on_run(run: core.Run) {
    ghostwritter <- "draft the notes"
    nightly_deply()
  }
}
"#,
    );

    let out = run_subcommand(dir.path(), "validate");
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert_eq!(out.status.code(), Some(1), "{stderr}");
    for (typo, defined) in [
        ("ghostwritter", "ghostwriter"),
        ("nightly_deply", "nightly_deploy"),
    ] {
        assert!(
            stderr.contains(&format!("error: unknown name \"{typo}\"")),
            "{typo} is rejected:\n{stderr}"
        );
        assert!(
            stderr.contains(&format!("hint: did you mean \"{defined}\"")),
            "the hint offers {defined}:\n{stderr}"
        );
    }
}

/// `if`/`else`, `!` and the boolean guards (`&&`, `||`, parens) through the real binary,
/// plus the short-circuit contract on a **side-effecting** right operand. `on_start`
/// seeds `seed.txt`, and one run exercises every shape:
///
/// - `fs.is_file("seed.txt") && !fs.is_file("absent.txt")` holds, writing `and.txt`;
/// - `sh("true").ok || sh("echo rhs > shortcircuit.txt").ok` holds on its left operand,
///   so `or.txt` is written and `shortcircuit.txt` is **never created** — the right-hand
///   command was not spawned;
/// - `!(fs.is_file("absent.txt") || fs.is_file("absent2.txt"))` holds, writing
///   `paren.txt`;
/// - `if fs.is_file("absent.txt") { … } else { … }` takes the `else`, and only it;
/// - `if !fs.is_file("seed.txt")` is false, so `converse.txt` is skipped.
///
/// The absent `shortcircuit.txt` is the only observation that proves short-circuit
/// rather than mere truthiness, which is why the `||` operands are commands.
#[test]
fn if_else_negation_and_boolean_guards_compose_and_short_circuit() {
    let dir = dir_with_config(
        r#"import "core"; import "core:fs"; import "core:interval"

worker :: service(interval) {
  every 100ms

  on_start() {
    $ echo seed > seed.txt
  }

  on_run(run: core.Run) {
    if sh("test ! -f done.marker").ok {
      if fs.is_file("seed.txt") && !fs.is_file("absent.txt") {
        $ echo and > and.txt
      }
      if sh("true").ok || sh("echo rhs > shortcircuit.txt").ok {
        $ echo or > or.txt
      }
      if !(fs.is_file("absent.txt") || fs.is_file("absent2.txt")) {
        $ echo paren > paren.txt
      }
      if fs.is_file("absent.txt") {
        $ echo then > then.txt
      } else {
        $ echo else > else.txt
      }
      if !fs.is_file("seed.txt") {
        $ echo no > converse.txt
      }
      $ touch done.marker
    }
  }
}
"#,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    for (file, body, why) in [
        ("and.txt", "and", "`&&` with a `!` right operand held"),
        ("or.txt", "or", "`||` held on its left operand"),
        ("paren.txt", "paren", "`!(… || …)` held"),
        ("else.txt", "else", "the false guard ran the else branch"),
    ] {
        assert_eq!(read_trimmed(dir.path(), file), body, "{why}");
    }
    for (file, why) in [
        (
            "then.txt",
            "the then branch must not run when the guard is false (exactly one branch)",
        ),
        (
            "converse.txt",
            "`!` on a true guard skipped the body the bare form would run",
        ),
        (
            "shortcircuit.txt",
            "`||` short-circuited: the side-effecting right operand was never spawned",
        ),
    ] {
        assert!(!dir.path().join(file).exists(), "{why}");
    }
}

/// `fail("reason")` is terminal (lang-v2 §7.10): it ends the run with a fault, so **no
/// statement after it in the same body runs**. Because nothing after `fail` executes,
/// there is no trailing sentinel inside the faulting branch; instead the first run does
/// the fail-work under the guard, and `alive.marker` (touched *outside* the guard,
/// reached only on the next serial run) is the observable "the faulting run completed"
/// signal. `after.marker` absent proves the abort, `before.marker` present proves the
/// statement before `fail` ran.
#[test]
fn fail_step_aborts_the_run_with_its_reason() {
    let dir = dir_with_config(
        r#"import "core"; import "core:interval"

worker :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    if sh("test ! -f before.marker").ok {
      $ touch before.marker
      fail("boom")
      $ touch after.marker
    }
    $ touch alive.marker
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
        "the statement before `fail` ran"
    );
    assert!(
        !dir.path().join("after.marker").exists(),
        "the statement after `fail` must not run (the run faulted)"
    );
}

/// A `fail` inside a phase proc propagates across **two** proc levels (lang-v2 §8.2): the
/// shape `on_run → orchestrator() → phase_a()`. `phase_a` fails, and the fault must cross
/// *both* boundaries: `phase_a → orchestrator` (so the orchestrator's later `phase_b()`
/// never runs) and `orchestrator → on_run` (so the statement after the outer call never
/// runs).
///
/// `phase_a_before.marker` (touched by `phase_a` before its `fail`) both proves the
/// pre-`fail` statement ran and gates the first run; `alive.marker`, touched *outside*
/// the once-guard, lands on the next serial run as the completion sentinel that does not
/// itself depend on the faulting run. `phase_b.marker` and `after_orch.marker` absent are
/// the two not-run markers, one per boundary crossed.
#[test]
fn fail_in_a_phase_propagates_across_two_proc_levels() {
    let dir = dir_with_config(
        r#"import "core"; import "core:interval"

phase_a :: proc() {
  $ touch phase_a_before.marker
  fail("boom")
  $ touch phase_a_after.marker
}

phase_b :: proc() {
  $ touch phase_b.marker
}

orchestrator :: proc() {
  phase_a()
  phase_b()
}

worker :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    if sh("test ! -f phase_a_before.marker").ok {
      orchestrator()
      $ touch after_orch.marker
    }
    $ touch alive.marker
  }
}
"#,
    );

    let out = run_observing(dir.path(), "alive.marker");

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        dir.path().join("phase_a_before.marker").exists(),
        "the statement before `fail` in the failing phase ran"
    );
    assert!(
        !dir.path().join("phase_b.marker").exists(),
        "the orchestrator's later `phase_b()` must not run \
         (the fault crossed phase_a → orchestrator)"
    );
    assert!(
        !dir.path().join("after_orch.marker").exists(),
        "the statement after the outer `orchestrator()` must not run \
         (the fault crossed orchestrator → on_run)"
    );
}

/// `sh(…, detached=true)` launches the child and returns once it is spawned (lang-v2
/// §14.1), so the sequence does not block on it. The detached child busy-waits on
/// `release.marker`, which the sequence touches only *after* a later statement has
/// already written `after.marker`. `after.marker` therefore lands while the child is
/// still blocked — proof the sequence did not wait for the child. The sentinel is the
/// child's own `child.marker`, written only after the release, so its appearance also
/// proves the child outlived the statement that spawned it and did its own work; by quit
/// time it has finished and nothing lingers. Were `detached` to block, the run would wait
/// on a child that waits on a `release.marker` the run never reaches → deadlock →
/// `wait_or_kill` fails the test loudly.
#[test]
fn sh_detached_does_not_block_the_sequence() {
    let dir = dir_with_config(
        r#"import "core"; import "core:interval"

worker :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    if sh("test ! -f done.marker").ok {
      sh("until test -f release.marker; do :; done; touch child.marker", detached=true)
      $ touch after.marker
      $ touch release.marker
      $ touch done.marker
    }
  }
}
"#,
    );

    let out = run_observing(dir.path(), "child.marker");

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        dir.path().join("after.marker").exists(),
        "the statement after the detached sh ran while the child was still blocked"
    );
}

/// `sh`'s list form (lang-v2 §14.1) through the real binary and `/bin/sh`: each item
/// reaches the program as exactly one argument, a space, a `$`, a `;` and wide text
/// included, and nothing in one is shell syntax. A program that does not exist reads as
/// the string form's would: `ok=false`, `code=127`, `exit status 127`, and the shell's
/// `not found` line in `stderr`. The run log and the run tree show each call as its
/// shell-quoted command line.
#[test]
fn sh_list_form_passes_each_item_as_one_argument() {
    let dir = dir_with_config(
        r##"import "core"; import "core:fs"; import "core:interval"

worker :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    if sh("test ! -f done.marker").ok {
      printed := sh([ "printf", "[%s]\n", "a b", "$HOME", ";ls", "日本 ✓" ])
      _ = fs.write_file("printed.txt", printed.stdout)
      nf := sh([ "afkd-no-such-program", "--flag" ])
      _ = fs.write_file("nf.txt", "#{nf.ok} #{nf.code} #{nf.error}")
      _ = fs.write_file("nf-stderr.txt", nf.stderr)
      _ = sh([ "touch", "done.marker" ])
    }
  }
}
"##,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(
        read_trimmed(dir.path(), "printed.txt"),
        "[a b]\n[$HOME]\n[;ls]\n[日本 ✓]"
    );
    assert_eq!(
        read_trimmed(dir.path(), "nf.txt"),
        "false 127 exit status 127"
    );
    let stderr = read_trimmed(dir.path(), "nf-stderr.txt");
    assert!(
        stderr.contains("afkd-no-such-program") && stderr.contains("not found"),
        "{stderr}"
    );
    let label = "printf '[%s]\n' 'a b' '$HOME' ';ls' '日本 ✓'";
    let labels = opened_labels(dir.path(), "worker", "cmd");
    assert!(labels.iter().any(|l| l == label), "{labels:?}");
    assert!(
        labels.iter().any(|l| l == "afkd-no-such-program --flag"),
        "{labels:?}"
    );
    let logs: String = run_logs(dir.path(), "worker")
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .collect();
    // The `\n` item is a real newline, quoted as it is, so the line breaks in the log as
    // a multi-line string-form command's does.
    assert!(logs.contains("[RUN] sh: printf '[%s]\n"), "{logs}");
    assert!(logs.contains("' 'a b' '$HOME' ';ls' '日本 ✓'\n"), "{logs}");
    assert!(logs.contains("[printf] [;ls]"), "{logs}");
    assert!(
        logs.contains("[ERR] sh: afkd-no-such-program --flag (exit 127"),
        "{logs}"
    );
}

/// Write a `claude` stub under `root` that remembers its conversations, as the real CLI
/// does, and return its directory. Each invocation appends its argv, one line, to
/// `root/argv.log` (a newline inside an argument folded to a space); `--session-id X`
/// mints X, and `--resume X` continues a minted X and otherwise fails with the CLI's
/// not-found marker, so afkd respawns it in create mode.
fn session_claude_dir(root: &Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let stub = root.join("stub");
    std::fs::create_dir_all(&stub).expect("mk stub dir");
    let log = root.join("argv.log");
    let minted = root.join("minted");
    let ok = r#"printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"done","num_turns":1}'; exit 0"#;
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo "afkd-stub-claude 0.0.0"; exit 0; fi
printf '%s ' "$@" | tr '\n' ' ' >> '{log}'
echo >> '{log}'
known=$(cat '{minted}' 2>/dev/null)
prev=''
for a in "$@"; do
  case "$prev" in
    --resume)
      case "
$known
" in
        *"
$a
"*) {ok} ;;
      esac
      echo 'No conversation found with session ID: x' >&2; exit 1 ;;
    --session-id) echo "$a" >> '{minted}'; {ok} ;;
  esac
  prev="$a"
done
{ok}
"#,
        log = log.display(),
        minted = minted.display(),
    );
    let claude = stub.join("claude");
    std::fs::write(&claude, script).expect("write stub claude");
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).expect("mark +x");
    stub
}

#[test]
fn session_values_continue_and_resume_over_the_claude_stub() {
    let dir = dir_with_config(
        r##"import "core"; import "core:fs"; import "core:interval"; import "vendor:claude"

coder :: agent(claude) {
  timeout 1m
}

review :: proc(chat: claude.Session) {
  r := chat <- "list the risks in what you just wrote — リスク"
  if !r.ok { fail(r.error) }
}

ticker :: service(interval) {
  every 150ms

  on_run(run: core.Run) {
    if sh("test ! -f done.marker").ok {
      $ echo RUN >> argv.log
      chat := claude.session_open(coder)
      chat <- "read task.md and plan the change — 計画"
      chat <- `
        now implement the plan
        and run the tests ✓
        `
      review(chat)

      memory := claude.session_open(coder, "notes-日本")
      memory <- "the reviewer asked for changes, apply them"

      coder <- "summarise the repo"
      if fs.is_file("first.marker") {
        $ touch done.marker
      } else {
        $ touch first.marker
      }
    }
  }
}
"##,
    );
    let stub = session_claude_dir(dir.path());
    let path = format!(
        "{}:{}",
        stub.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    let child = spawn_headless_with_env(dir.path(), &[], &[("PATH", &path)]);
    let appeared = wait_for(&dir.path().join(DONE), Duration::from_secs(20));
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(appeared, "both runs completed; stderr=\n{stderr}");

    let log = std::fs::read_to_string(dir.path().join("argv.log")).expect("argv.log");
    let runs: Vec<Vec<&str>> = log
        .split("RUN\n")
        .skip(1)
        .map(|run| run.lines().collect())
        .collect();
    assert_eq!(runs.len(), 2, "two guarded runs:\n{log}");
    // Each invocation as the flag it carried and the id after it.
    let flag = |line: &str| -> (&'static str, String) {
        let words: Vec<&str> = line.split_whitespace().collect();
        for name in ["--resume", "--session-id"] {
            if let Some(at) = words.iter().position(|w| *w == name) {
                return (name, words[at + 1].to_string());
            }
        }
        ("", String::new())
    };
    let flags: Vec<Vec<(&str, String)>> = runs
        .iter()
        .map(|run| run.iter().map(|line| flag(line)).collect())
        .collect();
    let id = |run: usize, at: usize| flags[run][at].1.clone();
    let (a, k, b) = (id(0, 0), id(0, 4), id(1, 0));
    let plain = ("", String::new());
    assert_eq!(
        flags[0],
        [
            ("--resume", a.clone()),
            ("--session-id", a.clone()),
            ("--resume", a.clone()),
            ("--resume", a.clone()),
            ("--resume", k.clone()),
            ("--session-id", k.clone()),
            plain.clone(),
        ],
        "run 1:\n{log}"
    );
    assert_eq!(
        flags[1],
        [
            ("--resume", b.clone()),
            ("--session-id", b.clone()),
            ("--resume", b.clone()),
            ("--resume", b.clone()),
            ("--resume", k.clone()),
            plain,
        ],
        "run 2 resumes memory's conversation and opens a new chat:\n{log}"
    );
    assert_ne!(a, b, "each run's chat is its own conversation");
    assert!(![&a, &b].contains(&&k));
    // The multi-line prompt reached the stub whole, on the conversation's resume.
    assert!(
        runs[0][2].contains("now implement the plan and run the tests ✓"),
        "{}",
        runs[0][2]
    );
}
