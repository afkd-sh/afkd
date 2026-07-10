//! End-to-end **interactive-dashboard** tests: unlike the sibling `e2e_*` suites
//! (which drive `afkd -i` on a PTY but throw the painted frames away and assert
//! purely on on-disk side effects), these prove what the shipped binary actually
//! **renders** and how the user-facing keys change that render.
//!
//! ## The frame-capturing harness
//!
//! The reusable prerequisite lives in `common`: [`spawn_captured`] wires the child's
//! stdout onto the PTY slave, a reader thread drains the master into a `vt100::Parser`,
//! and [`CapturedTui::wait_until`] polls a **rendered-content predicate** against a
//! deadline. Settling is driven by *what has been painted*, never a fixed
//! `thread::sleep` — the crux the interpretation calls out. See `common/mod.rs`.
//!
//! ## State vocabulary
//!
//! Per-service render states are the `Badge` labels (`crates/tui/src/model.rs`), not
//! the header run-state. A service that is armed and running renders **`Idle`** (a long
//! `every 1h` interval keeps it there, never `Busy`); a stopped one renders
//! **`Stopped`**. Tests match the capitalized full word — the list footer uses lowercase
//! hints (`stop`) and the header lowercase `running`, so no chrome collides, and the
//! service names (`alpha`/`beta`/`svc`) never collide with chrome either. There is no
//! per-service literal "Running" label; that is why the mutation tests key on
//! `Idle`/`Stopped`.

mod common;

use std::path::Path;
use std::time::Duration;

use common::*;

/// A generous bounded budget for every rendered-content wait: a never-satisfied
/// predicate fails loudly (with the last-seen screen) well before the test binary's
/// own timeout, rather than hanging.
const RENDER_BUDGET: Duration = Duration::from_secs(10);

/// With a config declaring two services, a captured frame shows **both** service
/// names as rows. Both autostart (default) on a long interval, so they arm and settle
/// `Idle` without ever firing.
#[test]
fn interactive_dashboard_renders_the_service_rows() {
    let dir = dir_with_config(
        r#"
        service alpha {
          trigger interval { every 1h }
          on_trigger { run_cmd "true" }
        }
        service beta {
          trigger interval { every 1h }
          on_trigger { run_cmd "true" }
        }
        "#,
    );

    let tui = spawn_captured(dir.path(), &["-i"]);
    let rendered = tui.wait_until(RENDER_BUDGET, |s| s.contains("alpha") && s.contains("beta"));
    assert!(
        rendered,
        "both service rows never rendered; last screen:\n{}",
        tui.screen()
    );

    tui.send(b"q");
    let out = tui.wait_exit(RENDER_BUDGET);
    assert_eq!(out.status.code(), Some(0), "graceful quit exits 0");
}

/// After the service is observed running (rendered `Idle`), sending `x` stops it —
/// observable as the row settling to `Stopped`. Gating the keypress on the rendered
/// pre-state is exactly why the redraw-signal sync exists.
#[test]
fn interactive_stop_key_stops_a_running_service() {
    let dir = dir_with_config(
        r#"
        service svc {
          trigger interval { every 1h }
          on_trigger { run_cmd "true" }
        }
        "#,
    );

    let tui = spawn_captured(dir.path(), &["-i"]);
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("Idle")),
        "svc never rendered Idle (running); last screen:\n{}",
        tui.screen()
    );

    tui.send(b"x");
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("Stopped")),
        "svc never rendered Stopped after `x`; last screen:\n{}",
        tui.screen()
    );

    tui.send(b"q");
    let out = tui.wait_exit(RENDER_BUDGET);
    assert_eq!(out.status.code(), Some(0), "graceful quit exits 0");
}

/// A service seeded **`autostart false`** renders `Stopped`; sending `s` starts it,
/// observed as the row lifting to `Idle` (armed).
#[test]
fn interactive_start_key_starts_a_stopped_service() {
    let dir = dir_with_config(
        r#"
        service svc {
          autostart false
          trigger interval { every 1h }
          on_trigger { run_cmd "true" }
        }
        "#,
    );

    let tui = spawn_captured(dir.path(), &["-i"]);
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("Stopped")),
        "svc never rendered Stopped (autostart false seed); last screen:\n{}",
        tui.screen()
    );

    tui.send(b"s");
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("Idle")),
        "svc never rendered Idle after `s`; last screen:\n{}",
        tui.screen()
    );

    tui.send(b"q");
    let out = tui.wait_exit(RENDER_BUDGET);
    assert_eq!(out.status.code(), Some(0), "graceful quit exits 0");
}

/// Sending `r` restarts the selected service — proven by a **fresh run of its
/// `init`**. The `init` touches `armed.marker` on every arm (ADR-0028 stop-and-restart
/// re-runs `init`); we delete the first-arm marker and await its **reappearance** after
/// `r`. This deterministic on-disk observable is chosen over racing the transient
/// `Stopping → Starting` render flash between two `Idle`s.
#[test]
fn interactive_restart_key_restarts_a_service() {
    let dir = dir_with_config(
        r#"
        service svc {
          init { run_cmd "touch armed.marker" }
          trigger interval { every 1h }
          on_trigger { run_cmd "true" }
        }
        "#,
    );

    let tui = spawn_captured(dir.path(), &["-i"]);
    let marker = dir.path().join("armed.marker");
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("Idle")) && marker.exists(),
        "svc never armed (Idle + init marker); last screen:\n{}",
        tui.screen()
    );

    // Delete the first-arm marker so its reappearance can only come from a fresh arm.
    std::fs::remove_file(&marker).expect("remove armed.marker");
    tui.send(b"r");
    assert!(
        wait_for(&marker, RENDER_BUDGET),
        "the restart never re-ran init (armed.marker did not reappear); last screen:\n{}",
        tui.screen()
    );

    tui.send(b"q");
    let out = tui.wait_exit(RENDER_BUDGET);
    assert_eq!(out.status.code(), Some(0), "graceful quit exits 0");
}

/// The on-disk config is changed between spawn and the keypress, then `Ctrl-R`
/// (raw byte `0x12` / DC2) reloads it — observed as a newly-added `beta` row appearing.
/// A reload of an unchanged config renders nothing new, so the delta is the point.
#[test]
fn interactive_reload_key_reloads_the_config() {
    let dir = dir_with_config(
        r#"
        service alpha {
          trigger interval { every 1h }
          on_trigger { run_cmd "true" }
        }
        "#,
    );

    let tui = spawn_captured(dir.path(), &["-i"]);
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("alpha")),
        "alpha never rendered; last screen:\n{}",
        tui.screen()
    );

    // Add a second service to the config, then reload — the delta must render.
    std::fs::write(
        dir.path().join(".afkd").join("afkd.conf"),
        r#"
        service alpha {
          trigger interval { every 1h }
          on_trigger { run_cmd "true" }
        }
        service beta {
          trigger interval { every 1h }
          on_trigger { run_cmd "true" }
        }
        "#,
    )
    .expect("rewrite config with added service");

    tui.send(b"\x12");
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("beta")),
        "the reloaded `beta` row never appeared after Ctrl-R; last screen:\n{}",
        tui.screen()
    );

    tui.send(b"q");
    let out = tui.wait_exit(RENDER_BUDGET);
    assert_eq!(out.status.code(), Some(0), "graceful quit exits 0");
}

/// A service with a `none` trigger (no native source) never fires on its own — it arms
/// `Idle` and advertises the `[t] trigger` footer hint, but its `on_trigger` runs only when
/// the operator presses **`t`**. The service's `run_cmd` appends a line to `fires.log`;
/// before `t` the log does not exist, and one `t` produces **exactly one** line (which does
/// not grow — a `none` service does not re-fire on its own). Uses the braceless
/// `trigger none` form to prove it loads end-to-end. No worker stub is needed (a plain
/// `run_cmd`), and an on-demand fire is deterministic, so there is no timing flake.
#[test]
fn interactive_trigger_key_fires_a_none_service_once() {
    let dir = dir_with_config(
        r#"
        service svc {
          trigger none
          on_trigger { run_cmd "echo fired >> fires.log" }
        }
        "#,
    );

    let tui = spawn_captured(dir.path(), &["-i"]);
    let log = dir.path().join("fires.log");

    // The `none` service arms `Idle` and advertises `[t] trigger` (selected row 0), but
    // fires nothing on its own: the log must not exist yet.
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("Idle")
            && s.contains("[t] trigger")),
        "svc never armed Idle with the `[t] trigger` hint; last screen:\n{}",
        tui.screen()
    );
    assert!(
        !log.exists(),
        "a `none` service fired without `t` (fires.log exists); last screen:\n{}",
        tui.screen()
    );

    // `t` fires it once — the log appears.
    tui.send(b"t");
    assert!(
        wait_for(&log, RENDER_BUDGET),
        "`t` never fired the `none` service (fires.log did not appear); last screen:\n{}",
        tui.screen()
    );

    // Exactly one run, and the `none` service does not re-fire on its own: over a bounded
    // window the line count never exceeds one, and settles at exactly one.
    let lines = || {
        std::fs::read_to_string(&log)
            .map(|s| s.lines().count())
            .unwrap_or(0)
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    while std::time::Instant::now() < deadline {
        assert!(
            lines() <= 1,
            "a `none` service re-fired without `t`: {} lines",
            lines()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(lines(), 1, "one `t` produces exactly one fire");

    tui.send(b"q");
    let out = tui.wait_exit(RENDER_BUDGET);
    assert_eq!(out.status.code(), Some(0), "graceful quit exits 0");
}

/// The end-to-end **self-restart** proof (ADR-0049): a `none` service whose body is the
/// `afkd_quit_and_restart` step (ADR-0052 §2), fired with `t`, drains the supervisor on the
/// same path `q` uses and re-execs `main` into the freshly-installed binary at
/// `$HOME/.local/bin/afkd`.
/// Here that install path holds a stub that drops a marker and exits 0, so the marker's
/// appearance is the definitive proof the whole chain ran end-to-end: the step's
/// `restart_requested` breadcrumb → the drive-loop `RestartRequested` fold →
/// `inbox.raise()` drain → `Outcome::Restart` → the `execve` seam in `main` (which cannot
/// be asserted in-process — it replaces the image, so this PTY test is how it is observed).
#[test]
fn interactive_afkd_quit_and_restart_re_execs_the_installed_binary() {
    use std::os::unix::fs::PermissionsExt;

    let dir = dir_with_config(
        r#"
        service self_restart {
          trigger none
          run { afkd_quit_and_restart }
        }
        "#,
    );

    // Plant an executable stub at the install path `$HOME/.local/bin/afkd` (HOME is
    // pinned to `dir`, and `installed_binary_path` reads $HOME directly). The re-exec runs
    // this in place of the real binary; it drops a marker under $HOME and exits 0, so the
    // marker proves `main` execed exactly THIS install path — not `/proc/self/exe`.
    let bin_dir = dir.path().join(".local").join("bin");
    std::fs::create_dir_all(&bin_dir).expect("mk .local/bin");
    let stub = bin_dir.join("afkd");
    std::fs::write(
        &stub,
        "#!/bin/sh\ntouch \"$HOME/restarted.marker\"\nexit 0\n",
    )
    .expect("write install-path stub");
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).expect("mark +x");

    let tui = spawn_captured(dir.path(), &["-i"]);
    let marker = dir.path().join("restarted.marker");

    // The `none` service arms Idle with the `[t] trigger` hint and fires nothing on its
    // own — the marker must not exist yet.
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("Idle")
            && s.contains("[t] trigger")),
        "self_restart never armed Idle with `[t] trigger`; last screen:\n{}",
        tui.screen()
    );
    assert!(!marker.exists(), "restarted before `t` was pressed");

    // `t` fires `afkd_quit_and_restart`: the drain runs and `main` re-execs the install-path
    // stub, which drops the marker and exits 0.
    tui.send(b"t");
    assert!(
        wait_for(&marker, RENDER_BUDGET),
        "`afkd_quit_and_restart` never re-execed the installed binary (marker absent); \
         last screen:\n{}",
        tui.screen()
    );

    let out = tui.wait_exit(RENDER_BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the re-execed stub exits 0 (the restart drained and handed off cleanly)"
    );
}

/// The dropped-service repro at the PTY level: a service removed from the config while it
/// is **not running** must leave the dashboard, with the flash reporting it as `removed`
/// (never `no changes`). `beta` is seeded `autostart false`, which parks it `Stopped`
/// deterministically — the exact not-running removed case (`dropped`, not `orphaned`).
#[test]
fn interactive_reload_drops_a_removed_stopped_service() {
    let dir = dir_with_config(
        r#"
        service alpha {
          trigger interval { every 1h }
          on_trigger { run_cmd "true" }
        }
        service beta {
          autostart false
          trigger interval { every 1h }
          on_trigger { run_cmd "true" }
        }
        "#,
    );

    let tui = spawn_captured(dir.path(), &["-i"]);
    // Both rows render, and `beta` has settled to `Stopped` (its `autostart false` seed) —
    // so removing it is the not-running dropped case, not a running orphan.
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("alpha")
            && s.contains("beta")
            && s.contains("Stopped")),
        "alpha + a Stopped beta never rendered; last screen:\n{}",
        tui.screen()
    );

    // Remove `beta` from the config, then reload.
    std::fs::write(
        dir.path().join(".afkd").join("afkd.conf"),
        r#"
        service alpha {
          trigger interval { every 1h }
          on_trigger { run_cmd "true" }
        }
        "#,
    )
    .expect("rewrite config with beta removed");

    tui.send(b"\x12");
    // Both signals in one poll (the flash is transient): `beta`'s row is gone and the
    // footer flash reports a removal.
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| !s.contains("beta")
            && s.contains("removed")),
        "beta never dropped with a `removed` flash after Ctrl-R; last screen:\n{}",
        tui.screen()
    );

    tui.send(b"q");
    let out = tui.wait_exit(RENDER_BUDGET);
    assert_eq!(out.status.code(), Some(0), "graceful quit exits 0");
}

/// The re-adopt at the PTY level (ADR-0028's orphan-stash amendment): a **running** service
/// cut out of the config becomes an orphan, and pasting the same block back adopts it. The
/// reload reports `1 service adopted` and nothing else — no `changed` count, no `*` sigil —
/// because the returning definition is compared against the one stashed when the service was
/// orphaned, and it is identical.
///
/// The second reload is also the one that would **panic** a real session if the summary still
/// counted `changed.len() - adopted.len()`: an adopted-and-unchanged id makes that `usize`
/// subtraction underflow. A dead TUI never renders the flash, so this test observes both.
#[test]
fn interactive_reload_re_adds_an_orphan_verbatim_and_adopts_it() {
    const BOTH: &str = r#"
        service alpha {
          trigger interval { every 1h }
          on_trigger { run_cmd "true" }
        }
        service beta {
          trigger interval { every 1h }
          on_trigger { run_cmd "true" }
        }
        "#;
    const ALPHA_ONLY: &str = r#"
        service alpha {
          trigger interval { every 1h }
          on_trigger { run_cmd "true" }
        }
        "#;
    let dir = dir_with_config(BOTH);
    let conf = dir.path().join(".afkd").join("afkd.conf");

    let tui = spawn_captured(dir.path(), &["-i"]);
    // Both services arm and settle `Idle` on their long interval: `beta` is in the running
    // set, so removing it orphans it rather than dropping it.
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("alpha")
            && s.contains("beta")
            && s.contains("Idle")),
        "alpha + an Idle beta never rendered; last screen:\n{}",
        tui.screen()
    );

    // Cut `beta` out: it keeps running as an orphan, and the reload stashes its definition.
    std::fs::write(&conf, ALPHA_ONLY).expect("rewrite config with beta removed");
    tui.send(b"\x12");
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("beta")
            && s.contains("removed")),
        "beta never orphaned with a `removed` flash after Ctrl-R; last screen:\n{}",
        tui.screen()
    );

    // Paste it back verbatim: adopted, and drifted nothing. A reconcile that presumed the
    // adopted id stale would flash `1 changed, 1 adopted` and render `beta*`.
    std::fs::write(&conf, BOTH).expect("rewrite config with beta restored");
    tui.send(b"\x12");
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("1 service adopted")
            && !s.contains("beta*")),
        "a verbatim re-add must flash `1 service adopted` with no `beta*` sigil; last screen:\n{}",
        tui.screen()
    );

    tui.send(b"q");
    let out = tui.wait_exit(RENDER_BUDGET);
    assert_eq!(out.status.code(), Some(0), "graceful quit exits 0");
}

/// The `autostart` carve-out at the PTY level (ADR-0028's `changed` vs `stale` amendment):
/// flipping `autostart` on a **running** service is a real definition edit — the flash counts
/// it as changed — but the row grows no `*` stale sigil, because `autostart` is
/// initial-state-only and the running instance never reads it. A restart would deliver
/// nothing, so the badge must not ask for one. The service also keeps running (`Idle`), as
/// ADR-0043 requires.
#[test]
fn interactive_reload_flipping_autostart_is_changed_but_not_stale() {
    let dir = dir_with_config(
        r#"
        service svc {
          autostart true
          trigger interval { every 1h }
          on_trigger { run_cmd "true" }
        }
        "#,
    );

    let tui = spawn_captured(dir.path(), &["-i"]);
    // The service arms and settles `Idle` on its long interval, so the reload sees it in the
    // running set — the only run state where a `*` could appear.
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("svc") && s.contains("Idle")),
        "the svc row never settled Idle; last screen:\n{}",
        tui.screen()
    );

    std::fs::write(
        dir.path().join(".afkd").join("afkd.conf"),
        r#"
        service svc {
          autostart false
          trigger interval { every 1h }
          on_trigger { run_cmd "true" }
        }
        "#,
    )
    .expect("rewrite config with autostart flipped");

    tui.send(b"\x12");
    // All three signals in one poll (the flash is transient): the reload observed the drift
    // and counted it, the service still runs, and its name carries no stale sigil. A
    // regression that re-adds `autostart` to `stale` renders `svc*` and never satisfies this.
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("1 service changed")
            && s.contains("Idle")
            && !s.contains("svc*")),
        "an autostart flip must flash `1 service changed` with no `svc*` sigil; last screen:\n{}",
        tui.screen()
    );
    // The selected card spells the word out in the footer when it is stale, so its absence
    // is the same claim from the other side, asserted once the flash has been and gone.
    let after = tui.screen();
    assert!(
        !after.contains("stale"),
        "an autostart flip marked the card stale; screen:\n{after}"
    );

    tui.send(b"q");
    let out = tui.wait_exit(RENDER_BUDGET);
    assert_eq!(out.status.code(), Some(0), "graceful quit exits 0");
}

/// Once the dashboard is up, sending `q` drains the supervisor and the process
/// **exits 0**.
#[test]
fn interactive_quit_key_drains_and_exits_zero() {
    let dir = dir_with_config(
        r#"
        service svc {
          trigger interval { every 1h }
          on_trigger { run_cmd "true" }
        }
        "#,
    );

    let tui = spawn_captured(dir.path(), &["-i"]);
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("svc")),
        "the dashboard never rendered the svc row; last screen:\n{}",
        tui.screen()
    );

    tui.send(b"q");
    let out = tui.wait_exit(RENDER_BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "graceful quit exits 0; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Write an executable `claude` stub into a fresh tempdir and return it (kept alive by
/// the caller). The stub answers the `--version` readiness probe cheaply, then — for a
/// real invocation — `exec sleep 3600`, becoming an **external** worker process that
/// blocks indefinitely. Unlike the DSL `sleep` step (which rides afkd's cooperative stop
/// token), this external child does not cancel on a per-service stop, so `x` leaves the
/// card `Stopping` with its fire genuinely in flight; only the force-kill reaps it. Reuses
/// the PATH-stub-`claude` mechanism established in `e2e_pipeline.rs`.
fn slow_claude_dir() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::TempDir::new().expect("tempdir for a slow stub claude");
    let claude = dir.path().join("claude");
    std::fs::write(
        &claude,
        "#!/bin/sh\n\
         if [ \"$1\" = \"--version\" ]; then echo \"afkd-stub-claude 0.0.0\"; exit 0; fi\n\
         exec sleep 3600\n",
    )
    .expect("write slow stub claude");
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).expect("mark +x");
    dir
}

/// Like [`slow_claude_dir`], but the worker stays in flight only until a `release` sentinel
/// appears in its working directory (the service root), then exits 0 cleanly. This lets a
/// test hold the fire in flight across a `Stopping` transition and then *deterministically*
/// settle it (by creating `release`) at a chosen moment — as opposed to `slow_claude_dir`'s
/// `sleep 3600`, which never reaches the stop edge inside the render budget. Used to
/// distinguish the fixed vs buggy `r`-on-`Stopping` behaviour at the stop edge.
fn gated_claude_dir() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::TempDir::new().expect("tempdir for a gated stub claude");
    let claude = dir.path().join("claude");
    std::fs::write(
        &claude,
        "#!/bin/sh\n\
         if [ \"$1\" = \"--version\" ]; then echo \"afkd-stub-claude 0.0.0\"; exit 0; fi\n\
         while [ ! -f release ]; do sleep 0.05; done\n\
         exit 0\n",
    )
    .expect("write gated stub claude");
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).expect("mark +x");
    dir
}

/// Spawn the captured TUI with `stub_dir` leading the child's `PATH` (so `claude` resolves
/// to the slow stub) and the inherited tail preserved (so `sh`/`sleep` still resolve).
fn spawn_with_stub_claude(dir: &Path, stub_dir: &Path) -> CapturedTui {
    let host_path = std::env::var("PATH").unwrap_or_default();
    let path = format!("{}:{host_path}", stub_dir.display());
    spawn_captured_with_env(dir, &["-i"], &[("PATH", &path)])
}

/// The end-to-end drain proof (AC-E2E): a service whose fire is genuinely in flight (a
/// slow external `claude` worker) is `x`-ed so its card is `Stopping` at drain start, then
/// `q … q` is driven over the controlling PTY. One drain-frame snapshot must show the
/// header counting the still-in-flight service (`draining 1 in-flight`, Fix A), no `> `
/// selection marker (Fix B), and the bracketed `[q]` footer hint (Fix C); the second `q`
/// opens the force-confirm modal reading `force-kill 1 in-flight service(s)?` listing the
/// service. The whitening is proven at unit level — screen text is the e2e-appropriate
/// proxy. Teardown `y` force-kills the stub (SIGKILL), so the run exits the forced 130.
#[test]
fn interactive_quit_drain_counts_and_styles_a_stopping_service() {
    let dir = dir_with_config(
        r#"
        agent worker { worker claude { } }

        service svc {
          trigger interval { every 100ms }
          on_trigger { run_agent worker }
        }
        "#,
    );
    let stub = slow_claude_dir();

    let tui = spawn_with_stub_claude(dir.path(), stub.path());
    // The fire spawns the slow stub and parks in flight: the row renders `Busy`.
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("Busy")),
        "svc never rendered Busy (fire in flight); last screen:\n{}",
        tui.screen()
    );

    // `x` stops the service; the external fire is not reaped, so the row settles `Stopping`
    // with its fire still in flight — the exact card a force-kill would interrupt.
    tui.send(b"x");
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("Stopping")),
        "svc never rendered Stopping after `x`; last screen:\n{}",
        tui.screen()
    );

    // `q` begins the drain. One snapshot proves all three fixes at once: the header counts
    // the stopping in-flight service, no selection marker is drawn, and the footer is the
    // bracketed `[q]` legend.
    tui.send(b"q");
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| {
            s.contains("draining 1 in-flight")
                && s.contains("[q]")
                && !s.lines().any(|l| l.starts_with("> "))
        }),
        "the drain frame never showed `draining 1 in-flight` + `[q]` + no selection marker; \
         last screen:\n{}",
        tui.screen()
    );

    // The second `q` raises the force-confirm modal, which reads the same aggregate.
    tui.send(b"q");
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s
            .contains("force-kill 1 in-flight service(s)?")
            && s.contains("svc")),
        "the force modal never showed `force-kill 1 in-flight service(s)?` listing svc; \
         last screen:\n{}",
        tui.screen()
    );

    // `y` confirms the force-kill (SIGKILL the stub): a forced quit exits 130.
    tui.send(b"y");
    let out = tui.wait_exit(RENDER_BUDGET);
    assert_eq!(
        out.status.code(),
        Some(130),
        "the forced quit exits 130; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The end-to-end **restart-gate** proof: `r` on a `Stopping` service is a no-op. A service
/// whose `init` touches `armed.marker` fires a gated worker; `x` leaves it `Stopping` with
/// the fire in flight. We delete the marker, press `r`, then release the worker so the fire
/// settles at the stop edge. Under the bug, `r` queues a `pending_restart` that fires at the
/// edge → re-arm → `init` re-runs → `armed.marker` reappears and the row returns to a live
/// badge; under the fix, `r` does nothing, so the row settles `Stopped` and the marker never
/// comes back. The on-disk marker is the deterministic observable (over racing a badge flash).
#[test]
fn interactive_restart_key_is_a_no_op_on_a_stopping_service() {
    let dir = dir_with_config(
        r#"
        agent worker { worker claude { } }

        service svc {
          init { run_cmd "touch armed.marker" }
          trigger interval { every 100ms }
          on_trigger { run_agent worker }
        }
        "#,
    );
    let stub = gated_claude_dir();

    let tui = spawn_with_stub_claude(dir.path(), stub.path());
    let marker = dir.path().join("armed.marker");
    // The service arms (init touches the marker) and its first fire parks in flight: `Busy`.
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("Busy")) && marker.exists(),
        "svc never rendered Busy with the init marker present; last screen:\n{}",
        tui.screen()
    );

    // Delete the first-arm marker so any reappearance can only come from a fresh re-arm.
    std::fs::remove_file(&marker).expect("remove armed.marker");

    // `x` stops the service; the external fire is not reaped, so the row settles `Stopping`.
    tui.send(b"x");
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("Stopping")),
        "svc never rendered Stopping after `x`; last screen:\n{}",
        tui.screen()
    );

    // `r` on the `Stopping` card must be inert (no queued restart at the stop edge).
    tui.send(b"r");
    // Release the worker so its fire completes and the stop edge fires.
    std::fs::write(dir.path().join("release"), b"").expect("write release sentinel");

    // Under the fix nothing re-arms: the marker never reappears and the row settles `Stopped`.
    assert!(
        !wait_for(&marker, RENDER_BUDGET),
        "`r` on a Stopping service re-armed it (armed.marker reappeared); last screen:\n{}",
        tui.screen()
    );
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("Stopped")),
        "svc never settled Stopped after the gated fire drained; last screen:\n{}",
        tui.screen()
    );

    tui.send(b"q");
    let out = tui.wait_exit(RENDER_BUDGET);
    assert_eq!(out.status.code(), Some(0), "graceful quit exits 0");
}

/// Two services make the abort land deterministically — a slow-worker `keeper` (`run_agent`
/// on the PATH-stub `claude`) whose external fire is genuinely in flight, so the drain stays
/// in-flight (`draining 1 in-flight`) and `a` reliably lands before the drain can complete;
/// and a cooperative `drainer` (config row 0, `init` touches `armed.marker`, a `1h`
/// interval) that actually reaches `Stopped`. `q` drains; `a` aborts → the header reverts to
/// `Running`, the process does NOT exit, the `> ` selection cursor is drawn again, and
/// `armed.marker` does NOT reappear (abort re-ran no `init`); then `s` re-arms the drained
/// service by hand, re-running its `init`. Teardown `q q y` force-kills the still-parked
/// keeper stub → 130.
#[test]
fn interactive_abort_key_returns_to_dashboard_without_restarting() {
    let dir = dir_with_config(
        r#"
        agent worker { worker claude { } }

        service drainer {
          init { run_cmd "touch armed.marker" }
          trigger interval { every 1h }
          on_trigger { run_cmd "true" }
        }
        service keeper {
          trigger interval { every 100ms }
          on_trigger { run_agent worker }
        }
        "#,
    );
    let stub = slow_claude_dir();
    let tui = spawn_with_stub_claude(dir.path(), stub.path());
    let marker = dir.path().join("armed.marker");

    // keeper's fire parks in flight (Busy); drainer arms Idle and ran its init (marker).
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("Busy") && s.contains("Idle"))
            && marker.exists(),
        "keeper Busy + drainer Idle + init marker never reached; last screen:\n{}",
        tui.screen()
    );

    // `q` begins the drain: drainer drains cooperatively to `Stopped`; keeper's external
    // fire is not reaped, so it holds the drain in-flight (`draining 1 in-flight`).
    tui.send(b"q");
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("Stopped")
            && s.contains("draining 1 in-flight")),
        "the drain frame never showed a Stopped drainer + `draining 1 in-flight`; \
         last screen:\n{}",
        tui.screen()
    );

    // Delete the first-arm marker so a re-run of drainer's `init` would be observable.
    std::fs::remove_file(&marker).expect("remove armed.marker");

    tui.send(b"a");
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("Running")
            && !s.contains("Quitting")
            && s.lines().any(|l| l.starts_with("> "))),
        "abort never returned to the running dashboard with a selection cursor; \
         last screen:\n{}",
        tui.screen()
    );
    // Abort re-ran no `init` — the deleted marker did not reappear as a side effect.
    assert!(
        !marker.exists(),
        "abort must not re-run init; armed.marker reappeared"
    );

    // Full manual control is restored — `s` (row 0 = drainer, `Stopped`) re-arms it, so
    // it renders `Idle` again AND re-runs its `init` (armed.marker reappears).
    tui.send(b"s");
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("Idle")) && wait_for(&marker, RENDER_BUDGET),
        "`s` never re-armed drainer (Idle + re-run init marker); last screen:\n{}",
        tui.screen()
    );

    // Teardown: `q q y` force-kills the still-parked keeper stub (SIGKILL) → forced exit 130.
    tui.send(b"q");
    tui.send(b"q");
    tui.send(b"y");
    let out = tui.wait_exit(RENDER_BUDGET);
    assert_eq!(
        out.status.code(),
        Some(130),
        "the forced quit exits 130; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The end-to-end **abort-state** proof: the regression is a
/// still-running card jumping `Stopping → Busy` when `a` aborts the drain. With the model
/// now holding a genuine `Stopping` (the engine's `service_stopping` → `ServiceEvent::
/// Draining`, no `is_quitting()` remap), abort is a badge no-op: the drained `keeper` card
/// stays `Stopping` and is **never** `Busy` across the post-abort frames. Modelled on
/// `interactive_abort_key_returns_to_dashboard_without_restarting`: a slow-worker `keeper`
/// (`run_agent` on the PATH-stub `claude`) holds its fire in flight across `q → a`, and a
/// cooperative `drainer` (config row 0) drains to `Stopped`. After abort, `s` re-arms the
/// drained `drainer` (start-again works); teardown `q q y` force-kills the still-parked
/// keeper stub → 130.
#[test]
fn interactive_abort_keeps_a_drained_service_stopping_never_busy() {
    let dir = dir_with_config(
        r#"
        agent worker { worker claude { } }

        service drainer {
          trigger interval { every 1h }
          on_trigger { run_cmd "true" }
        }
        service keeper {
          trigger interval { every 100ms }
          on_trigger { run_agent worker }
        }
        "#,
    );
    let stub = slow_claude_dir();
    let tui = spawn_with_stub_claude(dir.path(), stub.path());

    // keeper's fire parks in flight (Busy); drainer arms Idle.
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("Busy") && s.contains("Idle")),
        "keeper Busy + drainer Idle never reached; last screen:\n{}",
        tui.screen()
    );

    // `q` begins the drain: drainer drains cooperatively to `Stopped`; keeper's external fire
    // is not reaped, so it flips to a real `Stopping` (the engine's `service_stopping`, folded
    // from `ServiceEvent::Draining` — not the old remap) and holds the drain in-flight.
    tui.send(b"q");
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("Stopping")
            && s.contains("Stopped")
            && s.contains("draining 1 in-flight")),
        "the drain frame never showed keeper Stopping + drainer Stopped + `draining 1 \
         in-flight`; last screen:\n{}",
        tui.screen()
    );

    // `a` aborts: the header reverts to `Running` and keeper still reads `Stopping`.
    tui.send(b"a");
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("Running")
            && !s.contains("Quitting")
            && s.contains("Stopping")),
        "abort never returned to the running dashboard with keeper still Stopping; \
         last screen:\n{}",
        tui.screen()
    );

    // NEGATIVE (the regression): across the post-abort frames keeper must NEVER flash back to
    // `Busy`. With the old `is_quitting()` remap, abort exposed keeper's stale `Busy` badge;
    // with the truthful model it stays `Stopping`. Scan a bounded window of rendered frames.
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        let s = tui.screen();
        assert!(
            !s.contains("Busy"),
            "keeper flashed Busy after abort (the regression); screen:\n{s}"
        );
        assert!(
            s.contains("Stopping"),
            "keeper must stay Stopping after abort; screen:\n{s}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // Start-again works: `s` (row 0 = drainer, `Stopped`) re-arms it, so it renders `Idle`.
    tui.send(b"s");
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("Idle")),
        "`s` never re-armed drainer (Idle) after abort; last screen:\n{}",
        tui.screen()
    );

    // Teardown: `q q y` force-kills the still-parked keeper stub (SIGKILL) → forced exit 130.
    tui.send(b"q");
    tui.send(b"q");
    tui.send(b"y");
    let out = tui.wait_exit(RENDER_BUDGET);
    assert_eq!(
        out.status.code(),
        Some(130),
        "the forced quit exits 130; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The width-derived column set, observed on a **real terminal** rather than a
/// `TestBackend`: at 86 columns the list drops `Runs` and `Errors` so the `Activity`
/// sparkline keeps its floor; one column wider, both are back. The boundary is inclusive
/// (86 hides, 87 shows), and it is the off-by-one that is the whole feature — so the
/// shipped binary is driven on both sides of it.
///
/// The service is named `svc` and the header/footer chrome is lowercase (`running`,
/// `stop`), so neither `Runs` nor `Errors` can appear anywhere but the column header.
#[test]
fn narrow_terminal_hides_the_runs_and_errors_columns() {
    const CONFIG: &str = r#"
        service svc {
          trigger interval { every 1h }
          on_trigger { run_cmd "true" }
        }
        "#;

    // The columns that survive at every width — the header row is fully painted once the
    // last of them lands, so this doubles as the redraw signal.
    let painted = |s: &str| s.contains("Service") && s.contains("Elapsed") && s.contains("svc");

    let dir = dir_with_config(CONFIG);
    let tui = spawn_captured_sized(dir.path(), &["-i"], &[], 86, 24);
    assert!(
        tui.wait_until(RENDER_BUDGET, painted),
        "the list never painted at 86 cols; last screen:\n{}",
        tui.screen()
    );
    let narrow = tui.screen();
    assert!(
        !narrow.contains("Runs"),
        "the Runs column must be hidden at 86 cols; screen:\n{narrow}"
    );
    assert!(
        !narrow.contains("Errors"),
        "the Errors column must be hidden at 86 cols; screen:\n{narrow}"
    );
    assert!(
        narrow.contains("Activity"),
        "Activity survives the narrow layout; screen:\n{narrow}"
    );
    tui.send(b"q");
    assert_eq!(
        tui.wait_exit(RENDER_BUDGET).status.code(),
        Some(0),
        "graceful quit exits 0"
    );

    // One cell wider, the eight-column layout is back — unchanged from today.
    let dir = dir_with_config(CONFIG);
    let tui = spawn_captured_sized(dir.path(), &["-i"], &[], 87, 24);
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| painted(s) && s.contains("Errors")),
        "the eight-column list never painted at 87 cols; last screen:\n{}",
        tui.screen()
    );
    let wide = tui.screen();
    assert!(
        wide.contains("Runs"),
        "the Runs column returns at 87 cols; screen:\n{wide}"
    );
    tui.send(b"q");
    assert_eq!(
        tui.wait_exit(RENDER_BUDGET).status.code(),
        Some(0),
        "graceful quit exits 0"
    );
}

/// The per-service **log view** (ADR-0027), observed on a real terminal: pressing `l` on
/// the selected row flips the dashboard into the log view — a titled `afkd › svc …` pane
/// with the log-view key legend (`[f] follow`, `scroll`, `top/bot`) in its footer, chrome
/// the list never shows. A second `l` toggles back to the list (whose `Service` column
/// header the log view lacks). This drives `shell.rs::draw_log` / `render_log` and the
/// `is_log_view` redraw dispatch — plus `interactive.rs`'s `LogToggle` intent path — end
/// to end, where before only the pure `log_view` layer was unit-tested.
#[test]
fn interactive_log_view_opens_and_renders_the_service_log() {
    let dir = dir_with_config(
        r#"
        service svc {
          trigger interval { every 1h }
          on_trigger { run_cmd "true" }
        }
        "#,
    );

    let tui = spawn_captured(dir.path(), &["-i"]);
    // Arm the row first (the list is up, `svc` selected at row 0) so the `l` lands on a
    // rendered, selected service rather than racing the first frame.
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("svc") && s.contains("Idle")),
        "the svc row never armed Idle; last screen:\n{}",
        tui.screen()
    );

    // `l` opens the log view: its footer legend (`[f] follow`) is unique to this pane, and
    // the title bar reads `afkd › svc`. An unfired service has an empty log, but the pane
    // chrome renders regardless.
    tui.send(b"l");
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("afkd › svc")
            && s.contains("[f] follow")),
        "the log view never rendered its `afkd › svc` title + `[f] follow` footer; \
         last screen:\n{}",
        tui.screen()
    );

    // `l` again toggles back to the list — the `Service` column header returns and the
    // log-view footer is gone.
    tui.send(b"l");
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("Service")
            && !s.contains("[f] follow")),
        "the log view never toggled back to the list; last screen:\n{}",
        tui.screen()
    );

    tui.send(b"q");
    let out = tui.wait_exit(RENDER_BUDGET);
    assert_eq!(out.status.code(), Some(0), "graceful quit exits 0");
}

/// The per-service **info/detail view** (ADR-0030), observed on a real terminal: pressing
/// `i` on the selected row flips the dashboard into the detail pane — the labelled rows
/// (`Total run time`, `Diagnostics (swallowed)`) that only this view surfaces, under an
/// `afkd › svc` title. A second `i` toggles back to the list. This drives
/// `shell.rs::draw_info` / `render_info` and the `is_info_view` dispatch — plus
/// `interactive.rs`'s `InfoToggle` intent path — end to end.
#[test]
fn interactive_info_view_opens_and_renders_the_service_detail() {
    let dir = dir_with_config(
        r#"
        service svc {
          trigger interval { every 1h }
          on_trigger { run_cmd "true" }
        }
        "#,
    );

    let tui = spawn_captured(dir.path(), &["-i"]);
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("svc") && s.contains("Idle")),
        "the svc row never armed Idle; last screen:\n{}",
        tui.screen()
    );

    // `i` opens the info view: `Total run time` + `Diagnostics (swallowed)` are detail rows
    // the list never renders.
    tui.send(b"i");
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("afkd › svc")
            && s.contains("Total run time")
            && s.contains("Diagnostics (swallowed)")),
        "the info view never rendered its detail rows; last screen:\n{}",
        tui.screen()
    );

    // `i` again toggles back to the list.
    tui.send(b"i");
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s.contains("Service")
            && !s.contains("Total run time")),
        "the info view never toggled back to the list; last screen:\n{}",
        tui.screen()
    );

    tui.send(b"q");
    let out = tui.wait_exit(RENDER_BUDGET);
    assert_eq!(out.status.code(), Some(0), "graceful quit exits 0");
}

/// A config that **builds to Refused** (ADR-0011 §5): a service declares an `in_sandbox`
/// scope but no confinement backend is available, so the run is refused *before it
/// starts* rather than run unconfined. The child is spawned with a `PATH` that excludes
/// `bwrap`, so `bwrap_available()` is false and `build_first` returns `FirstBuild::Refused`.
/// The dashboard pins the refusal flash (there is no live supervisor to drain, so the
/// header sits `Stopped`), and `q` exits **failure (1)** — proving the refusal short-circuit
/// (`interactive.rs`'s `FirstBuild::Refused` arm, the `handle.is_none()` return, and the
/// `Outcome::Failure` map) end to end, not merely at unit level.
#[test]
fn interactive_refused_config_shows_the_refusal_and_quits_failure() {
    let dir = dir_with_config(
        r#"
        sandbox locked { network none }
        service refused_svc {
          trigger interval { every 1h }
          on_trigger { in_sandbox locked { run_cmd "true" } }
        }
        "#,
    );

    // An empty dir as the whole `PATH`: the binary is spawned by absolute path (so it still
    // launches), but `bwrap` resolves nowhere, forcing the fail-closed refusal.
    let empty_path = tempfile::TempDir::new().expect("tempdir for an empty PATH");
    let tui = spawn_captured_with_env(
        dir.path(),
        &["-i"],
        &[("PATH", &empty_path.path().display().to_string())],
    );

    // The refusal is pinned to the footer flash; its opening clause is stable and short
    // enough to survive the 100-col frame.
    assert!(
        tui.wait_until(RENDER_BUDGET, |s| s
            .contains("sandbox isolation required but unavailable")),
        "the refusal flash never rendered; last screen:\n{}",
        tui.screen()
    );

    // `q` exits at once (no supervisor to drain) with the failure code — a refused config
    // never runs.
    tui.send(b"q");
    let out = tui.wait_exit(RENDER_BUDGET);
    assert_eq!(
        out.status.code(),
        Some(1),
        "a refused config quits failure (1); stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
