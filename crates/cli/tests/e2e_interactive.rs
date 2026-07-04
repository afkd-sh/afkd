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
