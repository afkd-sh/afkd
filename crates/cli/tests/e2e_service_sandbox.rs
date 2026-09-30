//! End-to-end tests for the service-level `sandbox NAME` property and the
//! looser-nested-in-stricter **widening** validation warning, driven through the
//! real `afkd` binary (ADR-0015 §2, ADR-0011 §2).
//!
//! Three layers:
//!
//! - **Hermetic (always-on):** the `validate` subcommand surface — a service
//!   `sandbox NAME` resolves (exit 0) or faults on an unknown name (exit 1); a
//!   looser-in-stricter config loads (exit 0) and prints a widening warning naming
//!   both scopes and the axis, while a purely-tightening config prints none. All are
//!   load-time facts, provable without spawning a confined process.
//!
//! - **Live (gated):** the property genuinely confines `init` / `run` / `cleanup`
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
//! absolute paths, and `compose` folds `SpawnSpec::working_dir` into the grant as
//! read-write (ADR-0011 §4.3). A *relative* `work_dir` (or the default `.`) leaves a
//! confined body with no writable cwd inside the sandbox, so the live test sets an
//! absolute `work_dir` (as real configs do).

mod common;

use std::time::Duration;

use common::*;

// ── The `validate` binary surface ───────────────────────────────────────────

/// A service whose `sandbox NAME` names a defined top-level `sandbox` validates
/// cleanly (exit 0): the property resolves exactly as an `in_sandbox` step does.
#[test]
fn service_sandbox_property_referencing_a_defined_sandbox_validates() {
    let dir = v1::dir_with_config(
        r#"
        sandbox locked { network none }

        service worker {
          sandbox locked
          trigger interval { every 1s }
          run { run_cmd "true" }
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
/// (exit 1) with an `unknown sandbox` diagnostic naming the ref — the SAME fault an
/// `in_sandbox` step raises (the property is sugar over one).
#[test]
fn service_sandbox_property_referencing_an_undefined_sandbox_is_rejected() {
    let dir = v1::dir_with_config(
        r#"
        sandbox locked { network none }

        service worker {
          sandbox lockd
          trigger interval { every 1s }
          run { run_cmd "true" }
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
        stderr.contains("Unknown sandbox") && stderr.contains("lockd"),
        "diagnostic names the unresolved sandbox; stderr=\n{stderr}"
    );
}

/// A looser sandbox nested inside a stricter one **loads** (exit 0) and prints a
/// widening warning to stderr naming both scopes and the widening axis — a warning,
/// never a fault (the run still proceeds).
#[test]
fn a_looser_sandbox_nested_in_a_stricter_one_warns_but_validates() {
    let dir = v1::dir_with_config(
        r#"
        sandbox strict { network none }
        sandbox loose  { network host }

        service worker {
          trigger interval { every 1s }
          run {
            in_sandbox strict {
              in_sandbox loose { run_cmd "true" }
            }
          }
        }
        "#,
    );

    let out = run_subcommand(dir.path(), "validate");

    assert_eq!(
        out.status.code(),
        Some(0),
        "a widening nest is a warning, not a fault — it still validates; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("loose")
            && stderr.contains("strict")
            && stderr.contains("asks for `network host`")
            && stderr.contains("the meet keeps `none`"),
        "the widening warning names both scopes and the axis; stderr=\n{stderr}"
    );
}

/// A purely-tightening nest (inner narrows the enclosing meet) validates with **no**
/// widening warning — the lint fires only on a genuine widening.
#[test]
fn a_purely_tightening_nest_prints_no_widening_warning() {
    let dir = v1::dir_with_config(
        r#"
        sandbox wide   { network host }
        sandbox narrow { network none }

        service worker {
          trigger interval { every 1s }
          run {
            in_sandbox wide {
              in_sandbox narrow { run_cmd "true" }
            }
          }
        }
        "#,
    );

    let out = run_subcommand(dir.path(), "validate");

    assert_eq!(out.status.code(), Some(0), "a tightening nest validates");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains('⚠'),
        "a tightening nest must print no warning at all; stderr=\n{stderr}"
    );
}

// ── Live (gated): the property confines init / run / cleanup ─────────────────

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

/// The whole-service `sandbox NAME` property confines **init, run, AND cleanup**
/// behaviourally: each body writes a permitted marker into its (structural,
/// read-write) working dir and attempts a blocked write to an out-of-grant absolute
/// path. Under `network none` + `read_only /usr /etc/ssl` the permitted write lands
/// and the blocked one is denied — proven on-disk for all three lifecycle phases
///, not asserted structurally.
///
/// `work_dir` is **absolute** (a confined spawn needs an absolute cwd to bind — see
/// the module note), so this test builds its home dir by hand rather than through
/// `dir_with_config` (which cannot know the temp path in time to bake it into the
/// config).
#[test]
fn service_sandbox_property_confines_init_run_and_cleanup() {
    if !can_confine() {
        return;
    }

    let home = tempfile::TempDir::new().expect("home dir");
    let afkd = config_dir(home.path());
    std::fs::create_dir_all(&afkd).expect("mk the config dir");
    // The service working dir (granted read-write, structurally) — absolute so the
    // confiner can bind it.
    let work = home.path().join("work");
    std::fs::create_dir_all(&work).expect("mk work");
    // An out-of-grant zone: a sibling of the working dir, created on the host so a
    // leak would be visible, but never named in the policy and not bound — so every
    // confined write to it must fail.
    let leak = home.path().join("leakzone");
    std::fs::create_dir_all(&leak).expect("mk leakzone");

    // Each body writes a permitted marker into the working dir, then attempts a
    // blocked write to the out-of-grant zone (`|| true` so the run_cmd still exits 0,
    // isolating the assertion to the on-disk effect). The `run` once-guard keeps the
    // marker set idempotent across however many times the 200ms interval runs.
    let config = format!(
        r#"
        sandbox confined {{ network none; read_only "/usr" "/etc/ssl" }}

        service worker {{
          work_dir "{work}"
          sandbox confined

          init {{
            run_cmd "touch init.ok; ( touch '{leak}/init.leak' ) 2>/dev/null || true"
          }}

          trigger interval {{ every 200ms }}

          run {{
            if run_cmd "test ! -f run.ok" {{
              run_cmd "touch run.ok; ( touch '{leak}/run.leak' ) 2>/dev/null || true"
            }}
          }}

          cleanup {{
            run_cmd "touch cleanup.ok; ( touch '{leak}/cleanup.leak' ) 2>/dev/null || true"
          }}
        }}
        "#,
        work = work.display(),
        leak = leak.display(),
    );
    std::fs::write(afkd.join("afkd.conf"), &config).expect("write config");

    // Wait until the on_trigger run produced `run.ok` (relative to the home cwd, it
    // lands in the absolute working dir), then quit — the graceful drain runs cleanup.
    let out = run_observing(home.path(), "work/run.ok");
    assert_eq!(
        out.status.code(),
        Some(0),
        "graceful drain exits 0; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // `cleanup` runs on the drain; give it a moment to land its marker.
    assert!(
        wait_for(&work.join("cleanup.ok"), Duration::from_secs(5)),
        "cleanup body ran under confinement and wrote its permitted marker"
    );

    // Each of init / run / cleanup ran and its permitted (structural RW) write landed.
    for marker in ["init.ok", "run.ok", "cleanup.ok"] {
        assert!(
            work.join(marker).exists(),
            "the confined `{marker}` body ran and its permitted write landed"
        );
    }

    // No body's blocked out-of-grant write succeeded — confinement held in all three.
    for leaked in ["init.leak", "run.leak", "cleanup.leak"] {
        assert!(
            !leak.join(leaked).exists(),
            "an out-of-grant write leaked (`{leaked}`) — confinement breach in a \
             lifecycle body"
        );
    }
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
/// dirs: the property used to wrap an empty `init`/`cleanup` in one `in_sandbox` step,
/// which made the body non-empty at the minting seam, so every arm and every stop wrote
/// a run dir holding a two-line `[sbox] enter`/`leave` `run.log` and a one-node
/// `trace.jsonl` — a record of nothing.
///
/// Three services, driven together so one daemon covers both halves: `boxed_none` never
/// runs, so *any* dir under it is lifecycle litter; `boxed_empty` runs an empty
/// `run { }` on a fast interval, so its dirs exist (a run is still a run) but must now
/// be free of the sandbox narration; `driver` is the unsandboxed sentinel that proves
/// the daemon actually booted and reached a run.
#[test]
fn service_sandbox_empty_bodies_mint_no_run_dir_and_narrate_no_sbox_scope() {
    if !bwrap_on_path() {
        return;
    }

    let dir = v1::dir_with_config(
        r#"
        sandbox locked { network none }

        service boxed_none {
          sandbox locked
          trigger none
          init { }
          run { run_cmd "true" }
          cleanup { }
        }

        service boxed_empty {
          sandbox locked
          trigger interval { every 100ms }
          run { }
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

    // The runs of an empty `run { }` still mint their dirs (`run_once` is untouched),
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
            "an empty `run {{ }}` under the property narrates no sandbox scope; {log:?} holds:\n{body}",
        );
    }
    assert!(
        run_traces(dir.path(), "boxed_empty").is_empty(),
        "…and opens no node, so no trace file is created: {:?}",
        run_traces(dir.path(), "boxed_empty"),
    );
}
