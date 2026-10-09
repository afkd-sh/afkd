//! End-to-end tests for the service-level `sandbox NAME` setting, driven through the
//! real `afkd` binary (ADR-0015 §2, ADR-0011 §2).
//!
//! Three layers:
//!
//! - **Hermetic (always-on):** the `validate` subcommand surface — a service
//!   `sandbox NAME` resolves (exit 0) or faults on an unknown name (exit 1). Both are
//!   load-time facts, provable without spawning a confined process.
//!
//! - **Live (gated):** the setting genuinely confines `on_start` / `on_run` / `on_stop`
//!   through the production `afkd` supervised-run lifecycle. Gated on `bwrap` + usable
//!   unprivileged user namespaces (skips loudly otherwise, exactly like
//!   `crates/app/tests/live_bwrap_confinement.rs`); the always-on structural wiring
//!   test (`afkd_app::service_sandbox_property_wraps_lifecycle_bodies_outermost`)
//!   plus that confiner suite carry the non-gated proof.
//!
//! - **Booted (lightly gated):** the property over **empty** lifecycle bodies mints no
//!   run dir and narrates no sandbox scope. Nothing ever spawns inside the sandbox
//!   there, so no namespace is created and the gate is only `bwrap` on `PATH` — what
//!   the daemon itself fails closed on (`confinement::bwrap_available`) before it will
//!   boot a config applying a policy.
//!
//! Note: a confined spawn needs an **absolute** working dir — bwrap can only bind
//! absolute paths. A *relative* `work_dir` (or the default `.`) leaves a confined body
//! with no writable cwd inside the sandbox, so the live test sets an absolute `work_dir`
//! and binds it `read_write` in the policy, which is also what keeps v2's "work_dir is not
//! under a path the sandbox binds" warning (lang-v2 §10.1) quiet.

mod common;

use std::time::Duration;

use common::*;

// ── The `validate` binary surface ───────────────────────────────────────────

/// A service whose `sandbox NAME` names a defined `sandbox` validates cleanly (exit 0):
/// the setting resolves exactly as a `with sandbox(…)` scope does.
#[test]
fn service_sandbox_property_referencing_a_defined_sandbox_validates() {
    let dir = dir_with_config(
        r#"import "core"; import "core:interval"

locked :: sandbox {
  network none
}

worker :: service(interval) {
  every   1s
  sandbox locked

  on_run(run: core.Run) {
    $ true
  }
}
"#,
    );

    let out = run_subcommand(dir.path(), "validate");

    assert_eq!(
        out.status.code(),
        Some(0),
        "a defined service sandbox reference validates; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A service whose `sandbox NAME` names no defined sandbox is rejected at load
/// (exit 1) with an `unknown name` diagnostic naming the ref and the near miss — the SAME
/// fault a `with sandbox(…)` scope raises (both are one name lookup).
#[test]
fn service_sandbox_property_referencing_an_undefined_sandbox_is_rejected() {
    let dir = dir_with_config(
        r#"import "core"; import "core:interval"

locked :: sandbox {
  network none
}

worker :: service(interval) {
  every   1s
  sandbox lockd

  on_run(run: core.Run) {
    $ true
  }
}
"#,
    );

    let out = run_subcommand(dir.path(), "validate");

    assert_eq!(
        out.status.code(),
        Some(1),
        "an undefined service sandbox reference fails validation"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("error: unknown name \"lockd\"")
            && stderr.contains("did you mean \"locked\""),
        "diagnostic names the unresolved sandbox and the near miss; stderr=\n{stderr}"
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("— 1 error, "),
        "the unknown name is the only error; stderr=\n{stderr}"
    );
}

// ── Live (gated): the property confines on_start / on_run / on_stop ──────────

/// Skip-or-run gate: `bwrap` present AND unprivileged user namespaces usable here
/// (a nested sandbox may deny `--unshare-net`/userns). Mirrors
/// `live_bwrap_confinement::can_run_live` — skips loudly rather than silently
/// passing or failing when the host cannot confine. The bind set **and the namespace
/// flags** mirror the real launch plan (the backend reconstructs the host's usrmerge
/// symlinks over `/usr`, and always unshares the pid namespace): a gate that probed
/// less than the real spawn needs would let a host that denies `CLONE_NEWPID` past
/// it, turning a legitimate skip into a red.
fn can_confine() -> bool {
    let ok = std::process::Command::new("bwrap")
        .args([
            "--ro-bind",
            "/usr",
            "/usr",
            "--symlink",
            "usr/bin",
            "/bin",
            "--symlink",
            "usr/lib",
            "/lib",
            "--symlink",
            "usr/lib",
            "/lib64",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--unshare-net",
            "--unshare-pid",
            "--unshare-user",
            "/usr/bin/true",
        ])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok {
        eprintln!(
            "SKIP e2e_service_sandbox live: `bwrap` + unprivileged user namespaces not \
             usable here. The structural wiring test \
             (afkd_app::service_sandbox_property_wraps_lifecycle_bodies_outermost) + the \
             live confiner suite (live_bwrap_confinement) remain the proof."
        );
    }
    ok
}

/// A home whose `worker` confines all three slots through the whole-service `sandbox NAME`
/// property: each body writes a permitted marker into its read-write working dir and
/// attempts a blocked write to an out-of-grant absolute path, under `network none` +
/// `read_only [ "/usr", "/etc/ssl" ]` + `read_write [ <work> ]`. Driven to the drain
/// (which runs `on_stop`), returning the home and its `work` and `leakzone` dirs.
///
/// `work_dir` is **absolute** (a confined spawn needs an absolute cwd to bind — see
/// the module note), so this builds its home dir by hand rather than through
/// `dir_with_config` (which cannot know the temp path in time to bake it into the
/// config).
fn run_confined_lifecycle() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let home = tempfile::TempDir::new().expect("home dir");
    let afkd = config_dir(home.path());
    std::fs::create_dir_all(&afkd).expect("mk the config dir");
    // The service working dir (granted read-write) — absolute so the confiner can bind it.
    let work = home.path().join("work");
    std::fs::create_dir_all(&work).expect("mk work");
    // An out-of-grant zone: a sibling of the working dir, created on the host so a
    // leak would be visible, but never named in the policy and not bound — so every
    // confined write to it must fail.
    let leak = home.path().join("leakzone");
    std::fs::create_dir_all(&leak).expect("mk leakzone");

    // Each body writes a permitted marker into the working dir, then attempts a
    // blocked write to the out-of-grant zone (`|| true` so the command still exits 0,
    // isolating the assertion to the on-disk effect). The `on_run` once-guard keeps the
    // marker set idempotent across however many times the 200ms interval runs.
    let config = format!(
        r#"import "core"; import "core:interval"

confined :: sandbox {{
  network    none
  read_only  [ "/usr", "/etc/ssl" ]
  read_write [ "{work}" ]
}}

worker :: service(interval) {{
  every    200ms
  work_dir "{work}"
  sandbox  confined

  on_start() {{
    $ touch on_start.ok; ( touch '{leak}/on_start.leak' ) 2>/dev/null || true
  }}

  on_run(run: core.Run) {{
    if sh("test ! -f on_run.ok").ok {{
      $ touch on_run.ok; ( touch '{leak}/on_run.leak' ) 2>/dev/null || true
    }}
  }}

  on_stop() {{
    $ touch on_stop.ok; ( touch '{leak}/on_stop.leak' ) 2>/dev/null || true
  }}
}}
"#,
        work = work.display(),
        leak = leak.display(),
    );
    std::fs::write(afkd.join("daemon.afkd"), &config).expect("write config");

    // Wait until the on_run run produced `on_run.ok` (relative to the home cwd, it
    // lands in the absolute working dir), then quit — the graceful drain runs on_stop.
    let out = run_observing(home.path(), "work/on_run.ok");
    assert_eq!(
        out.status.code(),
        Some(0),
        "graceful drain exits 0; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    (home, work, leak)
}

/// The whole-service `sandbox NAME` property confines **on_start AND on_run**
/// behaviourally: each permitted write lands and each blocked one is denied — proven
/// on-disk, not asserted structurally. The `on_stop` leg is its own test below.
#[test]
fn service_sandbox_property_confines_on_start_and_on_run() {
    if !can_confine() {
        return;
    }
    let (_home, work, leak) = run_confined_lifecycle();

    for slot in ["on_start", "on_run"] {
        assert!(
            work.join(format!("{slot}.ok")).exists(),
            "the confined `{slot}` body ran and its permitted write landed"
        );
        assert!(
            !leak.join(format!("{slot}.leak")).exists(),
            "an out-of-grant write leaked from `{slot}` — confinement breach"
        );
    }
}

/// …and **on_stop**, which runs on the drain: its permitted write lands and its blocked one
/// is denied. A drain only winds the service's stop down, so `on_stop` runs every statement.
#[test]
fn service_sandbox_property_confines_on_stop() {
    if !can_confine() {
        return;
    }
    let (_home, work, leak) = run_confined_lifecycle();

    // `on_stop` runs on the drain; give it a moment to land its marker.
    assert!(
        wait_for(&work.join("on_stop.ok"), Duration::from_secs(5)),
        "the on_stop body ran under confinement and wrote its permitted marker"
    );
    assert!(
        !leak.join("on_stop.leak").exists(),
        "an out-of-grant write leaked from `on_stop` — confinement breach"
    );
}

// ── Booted (gated on `bwrap` on PATH): empty bodies mint nothing ─────────────

/// Skip-or-run gate for the section below: `bwrap` merely **on `PATH`**, no exec.
/// Mirrors `afkd_app::confinement::bwrap_available`, which is the predicate the daemon
/// itself fails closed on (ADR-0011 §5) — a config applying a policy refuses to boot on
/// a host without the binary. Deliberately *not* [`can_confine`]: that execs a real
/// `--unshare-user` namespace, and these fixtures never spawn anything inside the
/// sandbox, so a host with unusable user namespaces still runs this test correctly.
fn bwrap_on_path() -> bool {
    let ok = cfg!(target_os = "linux")
        && std::env::var_os("PATH")
            .map(|path| std::env::split_paths(&path).any(|dir| dir.join("bwrap").is_file()))
            .unwrap_or(false);
    if !ok {
        eprintln!(
            "SKIP e2e_service_sandbox booted: no `bwrap` on PATH, so a config applying a \
             sandbox policy will not boot here. The hermetic app-crate tests \
             (afkd_app::the_service_sandbox_property_leaves_an_empty_lifecycle_body_empty \
             and ::wrap_service_sandbox_leaves_an_empty_body_unwrapped) remain the proof."
        );
    }
    ok
}

/// The whole-service `sandbox NAME` property over **empty** lifecycle bodies leaves
/// nothing on disk. This is the shape that produced 45 of one field service's 46 run
/// dirs: the property used to wrap an empty `on_start`/`on_stop` in one sandbox scope,
/// which made the body non-empty at the minting seam, so every arm and every stop wrote
/// a run dir holding a two-line `[sbox] enter`/`leave` `run.log` and a one-node
/// `trace.jsonl` — a record of nothing.
///
/// Three services, driven together so one daemon covers both halves: `boxed_none` never
/// runs, so *any* dir under it is lifecycle litter; `boxed_empty` runs an empty
/// `on_run(run: core.Run) { }` on a fast interval, so its dirs exist (a run is still a run) but must now
/// be free of the sandbox narration; `driver` is the unsandboxed sentinel that proves
/// the daemon actually booted and reached a run.
// Proves, once the gap closes, that the v2 setting over empty slots mints and narrates nothing.
#[test]
#[ignore = "wrap_service_sandbox (app/src/lib.rs) only skips an empty step list, and an empty v2 slot lowers to one Step::Code, so every empty on_start/on_run/on_stop is wrapped and mints a `[sbox]` run dir"]
fn service_sandbox_empty_bodies_mint_no_run_dir_and_narrate_no_sbox_scope() {
    if !bwrap_on_path() {
        return;
    }

    let dir = dir_with_config(
        r#"import "core"; import "core:interval"; import "core:manual"

locked :: sandbox {
  network none
}

boxed_none :: service(manual) {
  sandbox locked

  on_start() {
  }

  on_run(run: core.Run) {
    $ true
  }

  on_stop() {
  }
}

boxed_empty :: service(interval) {
  every   100ms
  sandbox locked

  on_run(run: core.Run) {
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
    assert_eq!(
        out.status.code(),
        Some(0),
        "graceful drain exits 0; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // The arm and the stop each called `run_body` for a body the property no longer
    // wraps, so the service segment was never created at all.
    let runs = runs_root(dir.path());
    assert!(
        !runs.join("boxed_none").exists(),
        "a sandboxed service with empty lifecycle bodies mints no run dir; it holds {:?}",
        std::fs::read_dir(runs.join("boxed_none"))
            .map(|d| d.map(|e| e.unwrap().file_name()).collect::<Vec<_>>())
            .unwrap_or_default(),
    );

    // The runs of an empty `on_run(run: core.Run) { }` still mint their dirs (`run_once` is untouched),
    // but the body is empty all the way down: no `[sbox]` pair narrated into the
    // `run.log`, and no node opened — so the lazily-created `trace.jsonl` never appears.
    let logs = run_logs(dir.path(), "boxed_empty");
    assert!(
        !logs.is_empty(),
        "the 100ms interval ran at least once, so the run dirs are there to inspect",
    );
    for log in &logs {
        let body = std::fs::read_to_string(log).expect("read a run's run.log");
        assert!(
            !body.contains("[sbox]"),
            "an empty `on_run(run: core.Run) {{ }}` under the property narrates no sandbox scope; {log:?} holds:\n{body}",
        );
    }
    assert!(
        run_traces(dir.path(), "boxed_empty").is_empty(),
        "…and opens no node, so no trace file is created: {:?}",
        run_traces(dir.path(), "boxed_empty"),
    );
}
