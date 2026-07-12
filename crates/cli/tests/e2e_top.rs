//! End-to-end **`afkd top` client** tests (ADR-0060 §1/§3/§7): the effectful
//! attach-over-UDS path, driven the way `e2e_interactive.rs` drives `afkd -i` — a
//! headless daemon on one side, a frame-capturing PTY client on the other.
//!
//! Unlike the in-process interactive suite, the dashboard here is seeded and driven
//! **entirely over the wire**: the client attaches to the daemon's local control
//! socket, seeds its model from the attach snapshot, folds the event stream, and sends
//! the operator-subset controls back. The daemon is a strictly-additive peer — `afkd -i`
//! stays untouched — so the client detaching (`q`) must never wind the daemon down.
//!
//! ## The two-process harness
//!
//! [`spawn_headless`] starts a bare `afkd` (the server/daemon path) with `HOME` pinned to
//! the tempdir, so it binds `~/.afkd/afkd.sock`; [`wait_for`] the socket confirms it is
//! up. [`spawn_captured`] then attaches `afkd top` against the **same** `HOME`, so its
//! `socket_path()` resolves to the daemon's socket. Client keys drive the wire; daemon
//! side effects (a reload marker) and the client's rendered screen are the observables.

mod common;

use std::time::Duration;

use common::*;

/// A generous bounded budget for every rendered-content / on-disk wait (mirrors the
/// interactive suite's budget): a never-satisfied predicate fails loudly well before the
/// test binary's own timeout, rather than hanging.
const BUDGET: Duration = Duration::from_secs(10);

/// The daemon's per-home control socket under a pinned `HOME` (`<dir>/.afkd/afkd.sock`).
fn socket_path(dir: &std::path::Path) -> std::path::PathBuf {
    dir.join(".afkd").join("afkd.sock")
}

/// The core round-trip (attach + snapshot seed + event fold + wire control): a daemon
/// with one autostart `interval { every 1h }` service (settles `Idle`, never fires); the
/// client attaches, renders the service `Idle` (proving attach + snapshot + the arm event
/// folded), then `x` stops it over the wire and the row settles `Stopped` (proving a
/// control flows and its resulting events fold back). `q` detaches the client (exit 0),
/// and the daemon — untouched by the client's quit — still drains cleanly on SIGINT
/// (proving the client is a pure observer / `afkd -i` semantics are additive).
#[test]
fn top_attaches_seeds_and_round_trips_a_control() {
    let dir = dir_with_config(
        r#"
        service svc {
          trigger interval { every 1h }
          on_trigger { run_cmd "true" }
        }
        "#,
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = spawn_captured(dir.path(), &["top"]);
    // Attach + snapshot seed + the arm event fold: the service renders `Idle`.
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("svc") && s.contains("Idle")),
        "the client never rendered the svc row as Idle; last screen:\n{}",
        tui.screen()
    );

    // `x` sends a wire `Stop`; the daemon stops the service and the resulting events fold
    // back over the wire — the row settles `Stopped`.
    tui.send(b"x");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Stopped")),
        "the svc row never settled Stopped after `x`; last screen:\n{}",
        tui.screen()
    );

    // `q` detaches the client cleanly (exit 0) — a pure observer never drains the daemon.
    tui.send(b"q");
    let client = tui.wait_exit(BUDGET);
    assert_eq!(
        client.status.code(),
        Some(0),
        "the client detaches with exit 0"
    );

    // The daemon was untouched by the client's quit: it is still up and drains on SIGINT.
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly (exit 0), unaffected by the client's detach; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// No daemon reachable → exit 1 with a start-a-daemon pointer. A fresh `HOME` with no
/// running daemon (so `~/.afkd/afkd.sock` does not exist): `afkd top` refuses **before**
/// entering the TUI, so a plain piped `Command` (no PTY) captures the stderr pointer and
/// the exit code.
#[test]
fn top_with_no_daemon_exits_one_with_a_pointer() {
    let dir = dir_with_config(
        r#"
        service svc {
          trigger interval { every 1h }
          on_trigger { run_cmd "true" }
        }
        "#,
    );

    // A plain spawn (no PTY): with no socket, the client refuses on plain stderr and never
    // reaches raw mode.
    let out = run_subcommand(dir.path(), "top");
    assert_eq!(
        out.status.code(),
        Some(1),
        "no daemon reachable exits 1; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("no afkd daemon reachable") && stderr.contains("start one with `afkd`"),
        "stderr must point at how to start a daemon; stderr=\n{stderr}"
    );
}

/// `Ctrl-R` cold reload over the wire (the explicit AC): a daemon runs a service `a`; the
/// client attaches, the on-disk config is rewritten to add a service `b`, and `Ctrl-R`
/// (raw byte `0x12` / DC2) is sent. The client's `Ctrl-R` → wire `reload` command →
/// daemon config reconcile arms `b`, whose `init` touches `b.marker` — the deterministic
/// daemon-side observable that the whole chain ran end to end (the client does not render
/// `b`, an accepted D2 limitation, so the marker is asserted, not the row).
#[test]
fn top_ctrl_r_reloads_the_daemon_config() {
    let dir = dir_with_config(
        r#"
        service a {
          init { run_cmd "touch a.marker" }
          trigger interval { every 1h }
          on_trigger { run_cmd "true" }
        }
        "#,
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = spawn_captured(dir.path(), &["top"]);
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("a") && s.contains("Idle")),
        "the client never rendered service `a` as Idle; last screen:\n{}",
        tui.screen()
    );

    // Add service `b` (an autostart init-marker service) to the on-disk config, then reload.
    std::fs::write(
        dir.path().join(".afkd").join("afkd.conf"),
        r#"
        service a {
          init { run_cmd "touch a.marker" }
          trigger interval { every 1h }
          on_trigger { run_cmd "true" }
        }
        service b {
          init { run_cmd "touch b.marker" }
          trigger interval { every 1h }
          on_trigger { run_cmd "true" }
        }
        "#,
    )
    .expect("rewrite config with added service b");

    tui.send(b"\x12");
    // The client's Ctrl-R → wire `reload` → daemon reconcile arms `b`, running its `init`.
    assert!(
        wait_for(&dir.path().join("b.marker"), BUDGET),
        "Ctrl-R never reloaded the daemon (b.marker did not appear); last screen:\n{}",
        tui.screen()
    );

    tui.send(b"q");
    assert_eq!(
        tui.wait_exit(BUDGET).status.code(),
        Some(0),
        "the client detaches with exit 0"
    );
    signal_child(&daemon, libc::SIGINT);
    assert_eq!(
        wait_or_kill(daemon, BUDGET).status.code(),
        Some(0),
        "the daemon drains cleanly after the wire reload"
    );
}
