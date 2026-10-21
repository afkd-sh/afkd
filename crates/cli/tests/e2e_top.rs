//! End-to-end **`afkd top` client** tests (ADR-0060 §1/§3/§7): the effectful
//! attach-over-UDS path, driven the way the retired `e2e_interactive.rs` drove the
//! in-process dashboard — a headless daemon on one side, a frame-capturing PTY client
//! on the other.
//!
//! Unlike the retired in-process interactive suite, the dashboard here is seeded and
//! driven **entirely over the wire**: the client attaches to the daemon's local control
//! socket, seeds its model from the attach snapshot, folds the event stream, and sends
//! the operator-subset controls back. The client is a pure observer — the client
//! detaching (`q`) must never wind the daemon down.
//!
//! ## The two-process harness
//!
//! [`spawn_headless`] starts a bare `afkd` (the server/daemon path) with `HOME` pinned to
//! the tempdir, so it binds `~/.local/state/afkd/sock`; [`wait_for`] the socket confirms it is
//! up. [`spawn_captured`] then attaches `afkd top` against the **same** `HOME`, so its
//! `socket_path()` resolves to the daemon's socket. Client keys drive the wire; daemon
//! side effects (a reload marker) and the client's rendered screen are the observables.
//!
//! ## Ported dashboard-render coverage
//!
//! This suite is also the two-process home of the dashboard-render cases that used to live
//! only in `e2e_interactive.rs` (which drove the in-process dashboard, retired together
//! with `afkd -i` by ADR-0060 [D3]). Every case that survived the client/server split has
//! a `top_…` sibling below: rows, `s`/`x`/`r`/`t` controls, narrow-column layout, and the
//! client-side `l`/`i` view toggles. `interactive_stop_key_stops_a_running_service` was the
//! one control without a same-named sibling — its `x`-stop port is the stop leg of
//! [`top_attaches_seeds_and_round_trips_a_control`]. This suite is now the sole front-end
//! for that shared render code.
//!
//! ## Retired interactive cases (lost their meaning under the split — no port)
//!
//! Some `e2e_interactive.rs` cases assert observables the `afkd top` client never produces,
//! because a client `q` **detaches** (it never drains the daemon and never loads config).
//! Each is retired here with its rationale rather than force-fit:
//!
//! - `interactive_reload_key_reloads_the_config` — renders a newly-added `beta` row after a
//!   reload. The client **now** renders reload deltas (the reconcile outcome crosses the
//!   split as `Meta::Reloaded` verdicts): [`top_ctrl_r_reloads_the_daemon_config`] asserts
//!   the added row with its real trigger label, and
//!   [`top_ctrl_r_orphans_a_removed_running_service`] asserts the 🪦 orphan marker.
//! - `interactive_reload_drops_a_removed_stopped_service`,
//!   `interactive_reload_re_adds_an_orphan_verbatim_and_adopts_it`,
//!   `interactive_reload_flipping_autostart_is_changed_but_not_stale` — all assert the
//!   in-process **reload-summary flash** (`removed` / `1 service adopted` / `1 service
//!   changed`) computed by the reconcile front-end and not shipped to the client (the
//!   client renders the per-service verdicts, not the summary counts). No client analogue;
//!   the 🕸️ stale marker is retired (a headless reload *applies* a drift, never marks it).
//! - `interactive_quit_key_drains_and_exits_zero` — asserts the in-process `q`-**drain**
//!   followed by a clean exit 0. The client `q` **detaches** (no daemon drain), so the drain
//!   half is `-i`-only; the clean-exit tail is the `detach_and_drain` assertion every `top_…`
//!   test already carries.
//! - `interactive_quit_drain_counts_and_styles_a_stopping_service` — asserts the **drain
//!   frame** (`Quitting <elapsed> (N busy)`, forced exit 130). The client `q` detaches, so there is
//!   no drain path. The force-confirm modal and the `a` abort escape hatch have been
//!   **removed** end to end (there is no TUI force/abort surface and no wire verb for it).
//! - `interactive_abort_key_returns_to_dashboard_without_restarting`,
//!   `interactive_abort_keeps_a_drained_service_stopping_never_busy` — both drove the `a`
//!   **abort-a-drain** path, which has been **removed**: a drain is no longer cancellable
//!   from any TUI surface.
//! - `interactive_restart_key_is_a_no_op_on_a_stopping_service` — the client's `top_command`
//!   gate resolves `RestartSelected` on a `Stopping` card to `None` (`can_stop()` excludes
//!   `Stopping`), so `r`-on-`Stopping` never reaches the wire. The daemon-side restart-gate
//!   this asserted is unreachable through `top`; it is covered by supervisor-level tests.
//! - `interactive_afkd_quit_drains_the_daemon` — the drain runs on the `q`-drain path the
//!   client lacks; running the step over the wire would quit the **daemon**, a headless
//!   concern already covered by the sentinel-observing self-quit e2e, not a dashboard-render
//!   assertion.
//! - `interactive_refused_config_shows_the_refusal_and_quits_failure` — a `FirstBuild::
//!   Refused` config never binds a socket, so there is no daemon to attach to; `afkd top`
//!   would hit the already-covered no-daemon exit-1 path ([`top_with_no_daemon_exits_one_
//!   with_a_pointer`]). The refusal flash is an in-process front-end concern.

mod common;

use std::time::Duration;

use common::*;

/// A generous bounded budget for every rendered-content / on-disk wait (mirrors the
/// interactive suite's budget): a never-satisfied predicate fails loudly well before the
/// test binary's own timeout, rather than hanging.
const BUDGET: Duration = Duration::from_secs(10);

/// A **sub-heartbeat** budget for the one assertion that must catch a paint the 1 Hz heartbeat
/// would otherwise mask (`top_tcp_attach_paints_the_restored_peek_before_the_heartbeat`). The
/// client's first heartbeat fires at `attach + 1s` (`Shell::enter` anchors the bucket), so a
/// window that closes comfortably below 1s cannot be satisfied by the heartbeat — only by the
/// backfill painting itself promptly. Kept well under 1s (margin ≈ 300 ms) so the bug's
/// heartbeat paint is out of reach, and well over the tens of ms the fix needs over loopback.
const SUB_HEARTBEAT: Duration = Duration::from_millis(700);

/// How long the poller plugin ([`plant_poller_plugin`]) holds each poll before answering, for
/// the tests that watch a poller's `◎ Checking` window on a real screen. It stands in for what
/// a real board read costs (tens of seconds), and it
/// is chosen against three bounds at once: ≥ 3 s so a `◎ Checking 2s` dwell is observable at
/// all, ≤ the ten-second hold a lane-mate's `sleep 10` gives, and well inside [`BUDGET`] so
/// the `● Idle` the close brings back is still reached inside one wait. It is also the margin
/// a teardown taken *inside* the window has to land in.
const CHECK_DELAY: Duration = Duration::from_secs(6);

/// Rewrite the tree [`dir_with_tree`] seeded, the edit a Ctrl-R reload test makes. A package
/// dropped from `packages` stays on disk but is no longer imported, so it no longer loads
/// (lang-v2 §3.4).
fn rewrite_tree(dir: &std::path::Path, main: &str, packages: &[(&str, &str)]) {
    write_tree(dir, main, packages);
}

/// An idle hourly interval service `name` running `$ true` — it arms, settles `Idle` and never
/// runs inside a test. The fixture most tests here share.
fn hourly(name: &str) -> String {
    format!("{name} :: service(interval) {{\n  every 1h\n\n  on_run(run: core.Run) {{\n    $ true\n  }}\n}}\n")
}

/// Poll the daemon's **own** transcript (ADR-0065, `<state dir>/daemon.log`) until `needle`
/// has been recorded at least `count` times, returning whether it was inside [`BUDGET`].
/// A daemon-side observable, independent of what the client's screen happens to show at a
/// given poll — the way a crash-window test pins "the daemon has reached this point" without
/// racing a badge that only lives for a few milliseconds.
fn wait_for_log_count(dir: &std::path::Path, needle: &str, count: usize) -> bool {
    let log = daemon_log(dir);
    let seen = || {
        std::fs::read_to_string(&log)
            .unwrap_or_default()
            .matches(needle)
            .count()
    };
    let deadline = std::time::Instant::now() + BUDGET;
    loop {
        if seen() >= count {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The `afkd status` line naming `service`, polled until it contains `needle` (or [`BUDGET`]
/// expires) and returned either way, so a failure prints what the daemon actually said. The
/// status file is folded by the daemon's own reporter, which runs *after* the control frame
/// the transcript records — so a single read straight after a keypress races the fold, and
/// this poll is what makes the second operator surface a deterministic assertion rather than
/// a timing one.
fn status_line_containing(dir: &std::path::Path, service: &str, needle: &str) -> String {
    let deadline = std::time::Instant::now() + BUDGET;
    loop {
        let out = run_subcommand(dir, "status");
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        let line = text
            .lines()
            .find(|l| l.contains(service))
            .unwrap_or("<no line for the service>")
            .to_string();
        if line.contains(needle) || std::time::Instant::now() >= deadline {
            return line;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Attach `afkd top` and wait for the painted board. The overview boots **flat** (ADR-0066
/// amendment), so every service is already a top-level, fully-qualified row and the boot cursor
/// is on the first one — there is no header to expand and **no key is sent**. A case that needs
/// the grouped tree sends `v` itself (which enters *expanded*, since `seed` seeds every group
/// path); one that needs a *collapsed* chevron sends `v` then `H`.
///
/// The wait is two signals, not one: the `Service` column header proves the list painted, and a
/// row carrying the **selection bar** proves a row exists *and* is selected. That is the
/// guarantee the retired chevron wait gave for free, so a caller's prologue keys can never race
/// an unpainted model. Selection is style-only (the list has carried no cursor glyph since
/// `9a41833`, and the footer names nothing), so the second signal is read off the vt100 cell
/// attributes via `CapturedTui::selection_bar_rows`, never off the screen text.
fn attach_and_wait_for_board(dir: &std::path::Path) -> CapturedTui {
    let tui = spawn_captured(dir, &["top"]);
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Service")),
        "the board never painted its column header on attach; last screen:\n{}",
        tui.screen()
    );
    tui.wait_for_selection(BUDGET, |rows| !rows.is_empty())
        .unwrap_or_else(|rows| {
            panic!(
                "no row carried the selection bar on attach (bar rows {rows:?}); last screen:\n{}",
                tui.screen()
            )
        });
    tui
}

/// True when the row for `name` carries `marker` — the compact reconcile glyph the list paints
/// beside a service's status diamond (🪦 orphan, 🕸️ stale). Read **per line**, which is stronger
/// than the screen-wide `contains` it replaced: the marker has to land on that service's own
/// row, not merely somewhere on the frame. Matched on the base char, since `🕸️` carries a VS16
/// the vt100 grid may or may not hand back (cf. `CapturedTui::glyph_columns`).
fn row_marked(screen: &str, name: &str, marker: char) -> bool {
    screen
        .lines()
        .any(|l| l.contains(name) && l.contains(marker))
}

/// Whether the footer cell whose text begins `needle` (`"t run now"`, `"s start"`) is
/// painted **live** — its key glyph carrying the same hue as a key that is live in this very
/// frame by construction, the `?` of `? help`. A state-gated key the selection cannot take is
/// no longer withdrawn from the footer; it is printed muted, so a `contains` check would pass
/// vacuously and only the *weight* still carries the claim.
///
/// Comparing against a live reference rather than naming a `vt100::Color` constant is the
/// pattern the drain-header parity assertion below already uses: it survives whatever palette
/// index ratatui's `DarkGray` lands on, and it fails loudly if the whitening itself regresses.
/// `None` when either cell is not on screen.
fn footer_key_is_live(tui: &CapturedTui, needle: &str) -> Option<bool> {
    let hue = |needle: &str| -> Option<vt100::Color> {
        (0..40u16).find_map(|r| {
            let cells = tui.row_cells(r);
            // The key glyph is the cell the run starts at, so locate the run by **column**
            // (a wide glyph left of it would slew a byte index).
            let at = (0..cells.len()).find(|&x| {
                let mut got = String::new();
                for (cell, _) in &cells[x..] {
                    got.push_str(if cell.is_empty() { " " } else { cell.as_str() });
                    if got.len() >= needle.len() {
                        break;
                    }
                }
                got.starts_with(needle)
            })?;
            Some(cells[at].1)
        })
    };
    Some(hue(needle)? == hue("? help")?)
}

/// The daemon binds and the client connects through the *same* resolver, so a split that
/// repointed only one side would leave the client refusing "no afkd daemon reachable".
/// Drive the real pair — a headless daemon and a real `afkd top` on a PTY — once per
/// shape:
///
/// 1. the bare `$HOME` default (`~/.local/state/afkd/sock`),
/// 2. both `$XDG_*_HOME` pointed at **distinct** temp dirs (so a resolver that read one
///    var for every family would bind and look in different places), and
/// 3. `$AFKD_HOME`, where both families collapse flat into one directory.
///
/// Each leg asserts the socket landed at the path *that shape* predicts before attaching,
/// so a pass cannot come from two sides agreeing on the wrong place.
#[test]
fn top_attaches_in_all_three_layout_shapes() {
    // One file per shape, so the service sits in package main: the shapes differ in where the
    // entry lives, not in the tree beside it.
    let config = package_file(&hourly("svc"));

    // Each shape: the extra env the daemon AND the client both run under, and the socket
    // path that shape predicts. The XDG leg points the two vars at two distinct dirs and
    // predicts the socket under the **state** one — the assertion a one-var resolver
    // fails.
    let bare = dir_with_config(&config);
    let xdg_home = dir_with_config(&config);
    let xdg_config = tempfile::TempDir::new().expect("xdg config home");
    let xdg_state = tempfile::TempDir::new().expect("xdg state home");
    // The XDG leg's config must sit where `$XDG_CONFIG_HOME` points, not under `$HOME`.
    std::fs::create_dir_all(xdg_config.path().join("afkd")).expect("mk the xdg config dir");
    std::fs::write(xdg_config.path().join("afkd").join("daemon.afkd"), &config)
        .expect("seed the xdg config");
    let flat = tempfile::TempDir::new().expect("afkd home");
    std::fs::write(flat.path().join("daemon.afkd"), &config).expect("seed the flat config");

    /// One layout shape: the label a failure names it by, the `$HOME` both processes are
    /// pinned to, the extra env they both run under, and the socket path that shape
    /// predicts.
    struct Shape<'a> {
        label: &'a str,
        home: &'a std::path::Path,
        env: Vec<(&'a str, String)>,
        socket: std::path::PathBuf,
    }

    let shapes = vec![
        Shape {
            label: "bare $HOME",
            home: bare.path(),
            env: vec![],
            socket: socket_path(bare.path()),
        },
        Shape {
            label: "$XDG_*_HOME",
            home: xdg_home.path(),
            env: vec![
                ("XDG_CONFIG_HOME", xdg_config.path().display().to_string()),
                ("XDG_STATE_HOME", xdg_state.path().display().to_string()),
            ],
            socket: xdg_state.path().join("afkd").join("sock"),
        },
        Shape {
            label: "$AFKD_HOME",
            home: flat.path(),
            env: vec![("AFKD_HOME", flat.path().display().to_string())],
            socket: flat.path().join("sock"),
        },
    ];

    for Shape {
        label: shape,
        home,
        env,
        socket: expected_socket,
    } in shapes
    {
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let daemon = spawn_headless_with_env(home, &[], &env);
        assert!(
            wait_for(&expected_socket, BUDGET),
            "[{shape}] the daemon never bound {}",
            expected_socket.display()
        );

        let tui = spawn_captured_with_env(home, &["top"], &env);
        assert!(
            tui.wait_until(BUDGET, |s| s.contains("Service") && s.contains("svc")),
            "[{shape}] `afkd top` never attached to the daemon's board; last screen:\n{}",
            tui.screen()
        );
        detach_and_drain(tui, daemon);
        assert!(
            !expected_socket.exists(),
            "[{shape}] a clean shutdown unlinks the socket"
        );
    }
}

/// The core round-trip (attach + snapshot seed + event fold + wire control): a daemon
/// with one autostart `service(interval)` `every 1h` service (settles `Idle`, never runs); the
/// client attaches, renders the service `Idle` (proving attach + snapshot + the arm event
/// folded), then `x` stops it over the wire and the row settles `Stopped` (proving a
/// control flows and its resulting events fold back). `q` detaches the client (exit 0),
/// and the daemon — untouched by the client's quit — still drains cleanly on SIGINT
/// (proving the client is a pure observer, additive to the daemon's supervised run).
#[test]
fn top_attaches_seeds_and_round_trips_a_control() {
    let dir = dir_with_tree("", &[("grp", &hourly("svc"))]);

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    // Attach + snapshot seed + the arm event fold: the service renders `Idle` under its
    // (now-expanded) group header.
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("svc") && s.contains("Idle")),
        "the client never rendered the svc row as Idle; last screen:\n{}",
        tui.screen()
    );

    // The split title bar, end-to-end: the header names the run state + up-down health left
    // (`Running … · 1 up`) and hides the default local socket (it is definitionally known, so
    // it never appears). Scrape the title row (row 0) so a stray socket path anywhere on the
    // header fails the assertion. The needle is the containing *directory*, not the leaf, so
    // it keeps its meaning for any leaf the socket is ever named.
    assert!(
        tui.wait_until(BUDGET, |s| {
            let title = s.lines().next().unwrap_or("");
            title.contains("Running") && title.contains("1 up") && !title.contains("state/afkd")
        }),
        "the title never rendered the split header (Running + `1 up`, no socket); last screen:\n{}",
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

/// ADR-0080 — **the host-load strip, end to end against a real daemon.** The client samples
/// nothing: the numbers come off the wire from the daemon's own `/proc`, once a second, and
/// land on row 1 of the list's band.
///
/// The assertion is on the strip's **shape**, never on values: this runs on whatever machine
/// CI hands it, and an idle box legitimately reads `CPU ▁▁▁▁▁▁   0%` with `↓0/s ↑0/s`. The
/// 100×40 grid is well above the width four lanes need, and every lane floors at `▁`, so an
/// idle CI box satisfies it.
#[test]
fn top_paints_the_daemons_host_load_strip() {
    let dir = dir_with_tree("", &[("grp", &hourly("svc"))]);

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    // The first *broadcast* reading is the sampler's second pass (the first primes its
    // counters), so the strip lands a second or two after the board — the seed covers a
    // client attaching later, and this one attaches first.
    assert!(
        tui.wait_until(BUDGET, |s| {
            let strip = s.lines().nth(1).unwrap_or("");
            // Read at column 0, not past an indent: the row is left-anchored at every
            // width, so this is also the live-app half of that guarantee.
            strip.starts_with("CPU ")
                && strip.contains('%')
                && strip.chars().any(|c| ('▁'..='█').contains(&c))
                && strip.contains('↓')
                && strip.contains('↑')
                && strip.contains("/s")
        }),
        "row 1 never carried the host-load strip; last screen:\n{}",
        tui.screen()
    );

    // The strip took row 1, the blank spacer kept its
    // place directly above the body, and the column headers moved down to row 3.
    let screen = tui.screen();
    let rows: Vec<&str> = screen.lines().collect();
    assert!(
        rows[0].contains("afkd"),
        "row 0 is the title; screen:\n{screen}"
    );
    assert_eq!(
        rows[2].trim(),
        "",
        "row 2 is the blank spacer; screen:\n{screen}"
    );
    assert!(
        rows[3].contains("Service") && rows[3].contains("Trigger"),
        "row 3 is the column-header row; screen:\n{screen}"
    );

    // `q` detaches; the daemon — whose sampler thread is joined on the drain — still exits 0.
    tui.send(b"q");
    assert_eq!(
        tui.wait_exit(BUDGET).status.code(),
        Some(0),
        "the client detaches with exit 0"
    );
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly with the sampler thread joined; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A parked service's `on_start` faults (`test -f ready` with no `ready` file), so its thread
/// reports `crashed` and exits — and nothing joined it, so the supervisor entry stayed
/// `Running` and the `Start` guard turned every later `[s]` into a silent no-op. Three legs,
/// all observed on the client's screen:
///
/// 1. `s` → `Crashed`: the alarm lands while the crashed arm's `on_stop` (a `sleep 3`, the
///    `docker stop`-shaped teardown of the field case) is still running.
/// 2. `s` **inside that crash window** → the `Start` meets the still-`Running` entry and is
///    silently refused, so the optimistic `Starting` badge has no event to settle it. The
///    card comes back to the startable `Crashed` anyway: the daemon's `control_no_op`
///    answer reverts it at once (see [`top_reverts_a_stranded_starting_badge_on_a_no_op`],
///    which proves that edge in isolation), with the park's re-announced crash behind it.
/// 3. `ready` created, `s` → `Idle`: the entry really was parked `Stopped`, so the `Start`
///    is admitted and the service arms on a genuinely fresh thread.
#[test]
fn top_s_recovers_a_service_that_crashed_on_init() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "core"; import "core:interval"
svc :: service(interval) {
  every 1h

  autostart false

  on_start() {
    $ test -f ready
  }
  on_run(run: core.Run) {
    $ true
  }
  on_stop() {
    $ sleep 3
  }
}
"#,
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    // The board boots flat with the cursor on the one service (ADR-0066 amendment).
    let tui = attach_and_wait_for_board(dir.path());
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("svc") && s.contains("Stopped")),
        "the parked svc row never rendered Stopped; last screen:\n{}",
        tui.screen()
    );

    // Leg 1 — `s` arms it, `on_start` faults, the alarm lands (its `on_stop` is still running).
    tui.send(b"s");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Crashed")),
        "the init fault never surfaced as the Crashed alarm; last screen:\n{}",
        tui.screen()
    );

    // Leg 2 — `[s]` inside the crash window. The `Start` is refused (the entry is still
    // `Running` over the dead thread) and emits no event, so the optimistic `Starting` the
    // keypress painted has nothing to settle it — and on `Starting` a second `[s]` is gated
    // off, so the card would be stuck short of reattaching. The daemon's
    // `control_no_op` answer takes the badge straight back (the fast path); the park's
    // re-announced crash is the backstop behind it. The optimistic badge is now too short-lived
    // to observe reliably, so this waits on the settled end state, not the transient.
    tui.send(b"s");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Crashed") && !s.contains("Starting")),
        "the racing `s` left the card wedged mid-transition; last screen:\n{}",
        tui.screen()
    );

    // Leg 3 — the operator fixes what `on_start` needed and starts it for real. The re-`Start`
    // is only admissible once the crash window has *closed*: wait for the park to join the dead
    // thread, which the daemon logs as its second announcement of the same crash.
    assert!(
        wait_for_log_count(dir.path(), "service grp.svc: crashed", 2),
        "the park never joined the crashed thread; last screen:\n{}",
        tui.screen()
    );
    std::fs::write(dir.path().join("ready"), b"").expect("create the init's precondition");
    tui.send(b"s");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Idle")),
        "the re-`Start` never re-armed the crashed service; last screen:\n{}",
        tui.screen()
    );

    detach_and_drain(tui, daemon);
}

/// `[s]` mints `Starting` locally the moment it is pressed; a `Start` the daemon resolves
/// `NoOp` emits **no** event, so before this fix nothing could supersede that badge.
///
/// The no-op is made **deterministic**, not raced: the service's `on_start` faults, and its
/// crashed arm's `on_stop` blocks on a `go` sentinel that does not exist. So the supervisor
/// entry is stuck `Running` on the dead thread for as long as the test wants — every `[s]` in
/// that window is a guaranteed `NoOp`, and the park (the *other* edge that could clear the
/// badge) provably cannot happen, because the thread it would join is still in `on_stop`.
/// The card returning to `Crashed` while `go` is absent therefore has exactly one
/// explanation: the daemon's `control_no_op` frame reverted it.
#[test]
fn top_reverts_a_stranded_starting_badge_on_a_no_op() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "core"; import "core:interval"
svc :: service(interval) {
  every 1h

  autostart false

  on_start() {
    $ test -f ready
  }
  on_run(run: core.Run) {
    $ true
  }
  on_stop() {
    $ until [ -f go ]; do sleep 0.05; done
  }
}
"#,
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    // The board boots flat with the cursor on the one service (ADR-0066 amendment).
    let tui = attach_and_wait_for_board(dir.path());
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("svc") && s.contains("Stopped")),
        "the parked svc row never rendered Stopped; last screen:\n{}",
        tui.screen()
    );

    // Arm it: `on_start` faults, the crash alarm lands, and the arm's `on_stop` now blocks on the
    // absent `go` sentinel — the crash window is open until this test closes it.
    tui.send(b"s");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Crashed")),
        "the init fault never surfaced as the Crashed alarm; last screen:\n{}",
        tui.screen()
    );

    // The press whose `Start` the daemon can only no-op. Wait for the daemon's own transcript
    // to record the second `start` control (ADR-0065): that is proof the keypress crossed the
    // socket and reached `dispatch_control`, independent of anything on screen — the client
    // paints its optimistic badge and the revert lands within a few milliseconds of each
    // other, far inside one screen poll.
    tui.send(b"s");
    assert!(
        wait_for_log_count(dir.path(), "start grp.svc", 2),
        "the second `s` never reached the daemon as a control; last screen:\n{}",
        tui.screen()
    );

    // The card is back on the badge the press found it on — while `on_stop` is provably still
    // blocked, so the park cannot be what cleared it — and the footer says the daemon did
    // nothing, naming the badge the revert put back (the frame carries no verb, so the
    // restored badge is the one fact there is to name). That line replaces the `Starting`
    // ack, so no row of the screen still reads `Starting`.
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Crashed")
            && !s.contains("Starting")
            && s.lines()
                .any(|l| l.trim() == "✕ grp.svc is already crashed")),
        "the no-op'd `Start` left the card wedged in Starting, or said nothing; last \
         screen:\n{}",
        tui.screen()
    );
    assert!(
        !dir.path().join("go").exists(),
        "the on_stop gate is still shut: the crashed thread was never joined, so no park \
         could have folded this card"
    );

    // Release the gate so the arm's `on_stop` finishes and the daemon can drain inside BUDGET.
    std::fs::write(dir.path().join("go"), b"").expect("release the on_stop gate");
    detach_and_drain(tui, daemon);
}

/// Keybindings slice 2, end-to-end: a `keys { }` rebind in the client's own `top.afkd`
/// **actually drives dispatch**. The file binds `overview.service_stop` to `[ "d" ]` (moving it
/// off the stock `x`); the client reads that block into its `Keymap` at boot
/// ([`Shell::enter`]) and `translate_key` resolves the pressed key through it. So pressing
/// `d` — a key that does *nothing* under the default keymap — stops the service over the
/// wire, and the row settles `Stopped`. This is the whole slice-2 chain observed on a real
/// PTY client: config → lowered keymap → `chord_of` → `action_for(overview, d)` →
/// `StopSelected` → wire `Stop`. (The old-key-is-dead and unbound-inert halves are unit-proven
/// in `shell.rs`; a negative "x did nothing" wait is inherently racy, so this observes the
/// positive rebind.) The daemon never reads `top.afkd` (lang-v2 §17.2), so only the client's
/// load can make `d` stop anything.
#[test]
fn top_dispatches_through_a_rebound_keymap_from_config() {
    let dir = dir_with_tree("", &[("grp", &hourly("svc"))]);
    write_sibling(
        dir.path(),
        "top.afkd",
        "keys {\n  overview { service_stop [ \"d\" ] }\n}\n",
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("svc") && s.contains("Idle")),
        "the client never rendered the svc row as Idle; last screen:\n{}",
        tui.screen()
    );

    // `d` is the rebound stop key — inert under the default keymap, but the client loaded the
    // `keys {}` block, so it sends a wire `Stop` and the row settles `Stopped`.
    tui.send(b"d");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Stopped")),
        "the svc row never settled Stopped after the rebound `d`; last screen:\n{}",
        tui.screen()
    );

    tui.send(b"q");
    let client = tui.wait_exit(BUDGET);
    assert_eq!(
        client.status.code(),
        Some(0),
        "the client detaches with exit 0"
    );

    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly (exit 0); stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Keybindings slice 3, end-to-end: the same `keys { }` rebind that drives dispatch is what
/// the **footer and the `?` help overlay display**. The config moves
/// `overview.service_stop` off `x` to `d`; the client renders `d stop` in its footer and
/// `d  Stop service` in the overlay, with the stock `x` gone from both. This is the whole
/// slice-3 chain on a real terminal: config → lowered `Keymap` → `Keys` → rendered glyph.
///
/// The overlay needle is **line-shaped**, not a substring: `help_overlay_lines` pads the key
/// cell to the widest glyph in the legend, so `d Stop service` never appears contiguously.
#[test]
fn top_footer_and_help_show_the_rebound_key() {
    let dir = dir_with_tree("", &[("grp", &hourly("svc"))]);
    write_sibling(
        dir.path(),
        "top.afkd",
        "keys {\n  overview { service_stop [ \"d\" ] }\n}\n",
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    // The contextual footer for the selected `Idle` service names the *bound* stop key.
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("d stop")),
        "the footer never showed the rebound stop key; last screen:\n{}",
        tui.screen()
    );
    assert!(
        !tui.screen().contains("x stop"),
        "the footer still shows the stale default glyph; last screen:\n{}",
        tui.screen()
    );

    // The `?` overlay pads its key column to the widest glyph in the legend and frames each
    // row in the popup border, so `d Stop service` never appears contiguously. Read the key
    // cell out of the row instead: strip the border, take the leading word.
    tui.send(b"?");
    let stop_key = |s: &str| -> Option<String> {
        s.lines()
            .find(|line| line.contains("Stop service"))
            .map(|line| {
                line.trim()
                    .trim_matches('\u{2502}')
                    .split_whitespace()
                    .next()
                    .unwrap_or_default()
                    .to_string()
            })
    };
    assert!(
        tui.wait_until(BUDGET, |s| stop_key(s).as_deref() == Some("d")),
        "the help overlay never showed the rebound stop key; last screen:\n{}",
        tui.screen()
    );

    tui.send(b"?");
    tui.send(b"q");
    let client = tui.wait_exit(BUDGET);
    assert_eq!(
        client.status.code(),
        Some(0),
        "the client detaches with exit 0"
    );

    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly (exit 0); stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The status line follows the operator into the **run** and **info** views: a reload verdict
/// posted while either is on screen paints that view's footer — it used to be lost, since
/// neither footer could render a flash — and gives the contextual legend back when it expires.
///
/// Only `Scope::Global` keys are live in those views, so `Ctrl-R` from *inside* each one is
/// the race-free poster; each leg makes a real config delta, so the verdict is a known
/// sentence. The waits are on the verdict, never on the absence of the `Reloading config`
/// ack the verdict overwrites within milliseconds.
#[test]
fn top_a_flash_shows_in_the_run_and_info_views() {
    let deploy = "import \"core\"; import \"core:manual\"\ndeploy :: service(manual) {\n  on_run(run: core.Run) {\n    $ true\n  }\n}\n";
    let dir = dir_with_tree("", &[("lunchbox", deploy)]);
    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );
    let tui = attach_and_wait_for_board(dir.path());
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Idle") && s.contains("x stop")),
        "the board never settled Idle; last screen:\n{}",
        tui.screen()
    );

    // The run view: add a service under the operator's feet and reload from inside it.
    tui.send(b"o");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Log ·") && s.contains("o/Esc back")),
        "`o` never opened the run view; last screen:\n{}",
        tui.screen()
    );
    rewrite_tree(
        dir.path(),
        "",
        &[("lunchbox", &format!("{deploy}\n{}", hourly("reindex")))],
    );
    tui.send(b"\x12");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Log ·")
            && s.lines().any(|l| l.trim() == "Config reloaded · 1 added")),
        "the reload verdict never reached the run view's footer; last screen:\n{}",
        tui.screen()
    );
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Log ·")
            && s.contains("o/Esc back")
            && !s.contains("Config reloaded")),
        "the run view's flash never expired back to its legend; last screen:\n{}",
        tui.screen()
    );

    // The info view: back to the list, `i`, and reload the add away again from inside it.
    tui.send(b"o");
    tui.send(b"i");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("afkd › lunchbox.deploy")
            && s.contains("i/Esc back")),
        "`i` never opened the info view; last screen:\n{}",
        tui.screen()
    );
    rewrite_tree(dir.path(), "", &[("lunchbox", deploy)]);
    tui.send(b"\x12");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("afkd › lunchbox.deploy")
            && s.lines().any(|l| l.trim() == "Config reloaded · 1 removed")),
        "the reload verdict never reached the info view's footer; last screen:\n{}",
        tui.screen()
    );
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("afkd › lunchbox.deploy")
            && s.contains("i/Esc back")
            && !s.contains("Config reloaded")),
        "the info view's flash never expired back to its legend; last screen:\n{}",
        tui.screen()
    );

    detach_and_drain(tui, daemon);
}

/// The operator **status line** on a real screen: every key acks in the footer, and a key a
/// gate swallows says why.
///
/// `s`/`x` used to acknowledge themselves through the badge flip alone, and a refused key said
/// nothing at all. Here the daemon is real, the keys ride the wire, and the observable is the
/// footer: `t` **replaces** the contextual `x stop …` legend with `Running <name>`, which
/// expires back to that legend; `x` reads `Stopping <name>`; a second `x` on the now stopped
/// card writes nothing and reads `✕ <name> is stopped`; `s` reads `Starting <name>` and `r`
/// on the stopped row `Restarting <name>`. The service sits in a package, so the message
/// names its qualified `pkg.name` identity. (It used to carry a wide-glyph leaf through the
/// footer's width accounting too; a v2 name is ASCII (lang-v2 §2.4), so that input is gone.)
#[test]
fn top_operator_keys_ack_or_refuse_in_the_footer() {
    // `service(manual)` never runs on its own, so the row is `Idle` and quiet until `t`; the run
    // is a silent `true`, so the run settles straight back without a log line stealing the frame.
    let dir = dir_with_tree(
        "",
        &[(
            "lunchbox",
            "import \"core\"; import \"core:manual\"\ndeploy :: service(manual) {\n  on_run(run: core.Run) {\n    $ true\n  }\n}\n",
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    // The selected `Idle` row's contextual footer advertises the stop key — the line the flash
    // has to replace, and the line it has to give back.
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Idle") && s.contains("x stop")),
        "the board never settled Idle with its contextual footer; last screen:\n{}",
        tui.screen()
    );

    // `t`: the run reaches the wire and the footer says so, in place of the legend.
    tui.send(b"t");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Running lunchbox.deploy")),
        "`t` never acked itself in the footer; last screen:\n{}",
        tui.screen()
    );
    assert!(
        !tui.screen().contains("x stop"),
        "the ack must *replace* the contextual legend, not sit beside it; last screen:\n{}",
        tui.screen()
    );

    // …and it is transient: past `FLASH_TIMEOUT` the contextual legend is back and no trace of
    // the ack is left behind.
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("x stop")
            && !s.contains("Running lunchbox.deploy")),
        "the ack never expired back to the contextual footer; last screen:\n{}",
        tui.screen()
    );

    // `x` parks it, and says so.
    tui.send(b"x");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Stopping lunchbox.deploy")),
        "`x` never acked itself in the footer; last screen:\n{}",
        tui.screen()
    );
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Stopped")),
        "the service never parked; last screen:\n{}",
        tui.screen()
    );
    // A second `x` on the stopped card is swallowed by the gate — and the footer says why,
    // on its own last row, in place of the legend.
    tui.send(b"x");
    assert!(
        tui.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.trim() == "✕ lunchbox.deploy is stopped")),
        "the refused `x` never said why; last screen:\n{}",
        tui.screen()
    );
    // `s` re-arms it: the ack, then the row back to `Idle`.
    tui.send(b"s");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Starting lunchbox.deploy")),
        "`s` never acked itself in the footer; last screen:\n{}",
        tui.screen()
    );
    assert!(
        tui.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("deploy") && l.contains("Idle"))),
        "the service never re-armed; last screen:\n{}",
        tui.screen()
    );
    // …and `x` again, so `r` takes the edge-less re-arm branch of a stopped row.
    tui.send(b"x");
    assert!(
        tui.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("deploy") && l.contains("Stopped"))),
        "the service never parked again; last screen:\n{}",
        tui.screen()
    );
    tui.send(b"r");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Restarting lunchbox.deploy")),
        "`r` on a stopped row never acked itself in the footer; last screen:\n{}",
        tui.screen()
    );

    tui.send(b"q");
    let client = tui.wait_exit(BUDGET);
    assert_eq!(
        client.status.code(),
        Some(0),
        "the client detaches with exit 0"
    );

    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly (exit 0); stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// ADR-0070 Proof-3: the `Next` countdown, end-to-end over the wire, **re-arming live after a
/// run**. A daemon runs one autostart `service(interval)` `every 5s` scheduler `svc`; the client
/// attaches and the snapshot seeds a **bare** next-run countdown (`\d+s`, no leading `~` —
/// proving `is_poller = false` crosses for a scheduler and `next_ms` is read into the client
/// model). The countdown ticks off the client's own 1 Hz heartbeat down toward `0s`; when the
/// service runs, `enter(Busy)`/`enter(Idle)` clear the client's deadline — but the daemon now
/// re-reports the fresh next-run as a **live** `Event::ServiceNextRun` frame
/// (`host::service_next_run`), so the countdown **re-arms** and jumps back up rather than
/// freezing/blanking at `0s`. Exercises the whole live chain: daemon `service_next_run` →
/// `ServiceNextRun` frame → client `stamp_next_run` → `next_cell` render, on top of the
/// snapshot seed and `enter`'s clear-on-run. (A poller renders the identical bare countdown —
/// the `~` sigil was dropped, ADR-0070 §4b — unit-proven by the layout test and headless-proven
/// by `top.rs`'s seed-fold test.)
#[test]
fn top_renders_a_next_countdown_that_re_arms_live_after_a_run() {
    // A 5 s interval runs `true` instantly, so it re-arms every ~5 s (two full cycles inside
    // the budget). The label reads `interval 5s`; the countdown tokens {4s,3s,2s,1s} never
    // collide with the label's `5s`. (The `Last Activity` cell also cycles a low age off each
    // run's trace and co-exists on the row, rendering the *same* bare `format_elapsed` token in
    // the same seconds band — so the read below takes the **Next Run** cell out of its own
    // column, the one thing that tells a countdown from an age.)
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            "import \"core\"; import \"core:interval\"\nsvc :: service(interval) {\n  every 5s\n\n  on_run(run: core.Run) {\n    $ true\n  }\n}\n",
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    // Whether the svc row currently shows exactly the given bare sub-5 s countdown token in its
    // `Next Run` cell (no poller `~` — this is a scheduler). Sliced off the grid at that
    // column, so the neighbouring `Last Activity` age can never masquerade as the countdown;
    // exact equality also rejects a `14s` that `ends_with("4s")` would have accepted. Only an
    // `Idle` card populates `Next Run` at all, so a populated cell *is* the Idle case.
    let shows = |tok: &str| tui.column_cell("Next Run", "svc").as_deref() == Some(tok);

    // Armed: the snapshot-seeded countdown renders as a bare token (no poller `~`).
    assert!(
        tui.wait_until(BUDGET, |s| ["4s", "3s", "2s", "1s"]
            .iter()
            .any(|t| shows(t))
            && !s.contains('~')),
        "the svc row never rendered a bare Next countdown while armed; last screen:\n{}",
        tui.screen()
    );

    // Let the countdown decay to its trough (`1s`, one heartbeat before the run), so the peak
    // check below can only be satisfied by a *re-arm*, never the residual descent.
    assert!(
        tui.wait_until(BUDGET, |_| shows("1s")),
        "the svc Next countdown never reached its pre-run trough; last screen:\n{}",
        tui.screen()
    );

    // Run → clear → the daemon's post-run re-report lands as a live frame and re-stamps the
    // deadline, so the countdown jumps back up to a full `4s`. Without the live push it would
    // freeze/blank at `0s` and never show `4s` again — this wait would then time out.
    assert!(
        tui.wait_until(BUDGET, |s| shows("4s") && !s.contains('~')),
        "the svc Next countdown never re-armed after the run; last screen:\n{}",
        tui.screen()
    );

    tui.send(b"q");
    let client = tui.wait_exit(BUDGET);
    assert_eq!(client.status.code(), Some(0), "the client detaches cleanly");

    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// ADR-0070 §3 (amended): the `Next` countdown renders the **two-unit** form end-to-end, and
/// the info view's `Next run` row renders the *same* token. The sibling proof above only ever
/// sees a sub-minute countdown (`4s`…`1s`), which is bare seconds in either shape and so cannot
/// tell the two-unit form from the superseded coarse one — this case arms an `interval { every
/// 2m }` service, whose countdown lives in the `1m 0s`–`1m 59s` band the old formatter
/// flattened to a misleading `1m`.
#[test]
fn top_renders_the_next_countdown_in_the_two_unit_form() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            "import \"core\"; import \"core:interval\"\nsvc :: service(interval) {\n  every 2m\n\n  on_run(run: core.Run) {\n    $ true\n  }\n}\n",
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    // The `Next Run` cell is read out of its own grid column: it and the `Last Activity` age
    // beside it render the identical bare `format_elapsed` token, so position — not the text — is
    // what isolates the `1m 40s` countdown from an age sharing the band.
    let next_cell = || -> Option<String> {
        tui.column_cell("Next Run", "svc")
            .filter(|cell| !cell.is_empty())
    };
    // A 2-minute interval arms at ~`2m` and descends through the whole `1m Ns` band, so this
    // lands within a heartbeat or two and then holds for ~a minute.
    let two_unit = |cell: &str| {
        cell.strip_prefix("1m ")
            .and_then(|secs| secs.strip_suffix('s'))
            .is_some_and(|secs| !secs.is_empty() && secs.bytes().all(|b| b.is_ascii_digit()))
    };
    assert!(
        tui.wait_until(BUDGET, |_| next_cell().is_some_and(|c| two_unit(&c))),
        "the svc Next cell never rendered a two-unit `1m Ns` countdown; last screen:\n{}",
        tui.screen()
    );
    let listed = next_cell().expect("the Idle svc row carries a Next cell");

    // The same card's info view (`i` on the boot-selected service): its `Next run` row reads
    // `HH:MM (in <countdown>)` through the one shared formatter, so it must carry a token of the
    // same two-unit shape.
    tui.send(b"i");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Next run")
            && s.split("(in ")
                .nth(1)
                .and_then(|tail| tail.split(')').next())
                .is_some_and(two_unit)),
        "the info view's Next run countdown never rendered the two-unit form (the list read \
         {listed:?}); last screen:\n{}",
        tui.screen()
    );

    tui.send(b"q");
    let client = tui.wait_exit(BUDGET);
    assert_eq!(client.status.code(), Some(0), "the client detaches cleanly");

    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A `[t]` forced run **re-bases** an interval service's gap, watched where an operator watches
/// it: the `Next Run` countdown. A daemon runs one autostart `service(interval)` `every 5m` service; the
/// client attaches, and the countdown descends off its own 1 Hz heartbeat. Once it has visibly
/// decayed a clear margin below the full period, `t` forces a run — and the beat after that run
/// re-anchors on a **fresh** period measured from it, which the daemon re-reports live
/// (`service_next_run` → `ServiceNextRun` → `stamp_next_run`), so the cell snaps back to the
/// **whole 5 minutes**. Nothing else can put it there inside the budget: the countdown otherwise
/// only descends, and the natural run is five minutes out. Before the fix the forced run left
/// the pending deadline standing and the cell carried on down through it — observed at `4m 53s`
/// before the press and `4m 53s`…`4m 47s` after, against `5m` here.
#[test]
fn top_trigger_key_re_bases_an_interval_services_next_countdown() {
    // A `Fixed` period, not a range: the assertion is that the cell returns to the *full* period,
    // and a jittered draw would spread the post-run read across a band instead. `every 5m` also
    // puts the natural re-arm far past the budget, so the jump is the forced run's alone.
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            "import \"core\"; import \"core:interval\"\nsvc :: service(interval) {\n  every 5m\n\n  on_run(run: core.Run) {\n    $ true\n  }\n}\n",
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    // `Next Run` renders `format_elapsed` — `4m 55s`, and `5m` at the whole minute — read out of
    // its own grid column (the `Last Activity` age beside it renders the same shape) and parsed
    // back to seconds, so the two reads compare as numbers rather than as strings.
    let countdown = || -> Option<u64> {
        let cell = tui.column_cell("Next Run", "svc")?;
        (!cell.is_empty())
            .then(|| {
                cell.split_whitespace().try_fold(0u64, |acc, tok| {
                    let (n, unit) = tok.split_at(tok.len() - 1);
                    let n: u64 = n.parse().ok()?;
                    Some(acc + n * if unit == "m" { 60 } else { 1 })
                })
            })
            .flatten()
    };

    // Let the countdown decay a clear margin below the full 300 s period before pressing. The
    // margin is what makes the read below decisive: re-stamping a deadline rounds, so even the
    // *unfixed* daemon blips the rendered token up by a second on the beat after a forced run
    // (observed: `4m 53s` → `4m 54s` → back down). A bare "rose at all" would pass on that
    // rounding artefact; "came back to within `SLACK` of the whole period" cannot.
    const PRE_RUN_CEILING: u64 = 294;
    const SLACK: u64 = 2;
    assert!(
        tui.wait_until(BUDGET, |_| countdown()
            .is_some_and(|secs| secs <= PRE_RUN_CEILING)),
        "the svc Next countdown never decayed to {PRE_RUN_CEILING}s; last screen:\n{}",
        tui.screen()
    );
    let before = countdown().expect("the Idle svc row carries a Next countdown");

    // `t` → wire `Run` → the daemon runs the body and re-anchors on a fresh 5 minutes measured
    // from that run, which it re-reports live: the cell snaps back to `5m`/`4m 59s` instead of
    // resuming its descent from `before`.
    tui.send(b"t");
    assert!(
        tui.wait_until(BUDGET, |_| countdown()
            .is_some_and(|secs| secs >= 5 * 60 - SLACK)),
        "the svc Next countdown never re-based to a fresh period after the forced run (pre-run \
         read {before}s); last screen:\n{}",
        tui.screen()
    );

    detach_and_drain(tui, daemon);
}

/// The **one-pane output view** end-to-end (ADR-0076): `o` opens ONE view showing ONE pane —
/// a pinned list-row **header** over the full-screen **log** — and `Tab` swaps the body to the
/// full-screen **tree**, the log gone from the screen entirely. A daemon runs a short-interval
/// service whose `on_run` echoes `SIBLINGOUT` then `FAILOUT` (and fails), so both a tree node
/// label and streamed log output are present. The discriminators are the **pane titles** plus
/// each pane's own footer legend (`scroll` ↔ `collapse/expand`) — a failed leaf's output is
/// auto-expanded inline in the *tree*, so a log *line* alone would not tell the two apart.
/// This drives the full production wire path: the child firehose fanned out tagged with its
/// node (ADR-0068 §0), the trace tree folded, and one pane rendered full height. The
/// `FAI''LOUT` quote-concat makes the *output* (`FAILOUT`) distinct from the node's command
/// *label* (`echo FAI''LOUT`).
#[test]
fn top_o_opens_one_full_screen_pane_and_tab_swaps_it() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "core"; import "core:interval"
svc :: service(interval) {
  every 200ms

  on_run(run: core.Run) {
    $ echo SIB''LINGOUT
    $ echo FAI''LOUT; false
  }
}
"#,
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    // Attach + seed: the service renders (Idle between the fast runs, or Busy mid-run).
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("svc")),
        "the client never rendered the svc row; last screen:\n{}",
        tui.screen()
    );
    // The board boots flat with the cursor on the one service (ADR-0066 amendment), so `o` opens the output view for it.
    tui.send(b"o");
    // (1) The log alone: the header (`svc`), the `Log ·` pane title, a streamed line
    // (`FAILOUT`) and the log-nav legend (`scroll`) — with NO `Tree` pane title on screen and
    // no tree-nav legend. The footer's `Tab tree` names where the switch key goes.
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("svc")
            && s.contains("Log ·")
            && s.contains("FAILOUT")
            && s.contains("scroll")
            && s.contains("Tab tree")
            && !s.contains("Tree")
            && !s.contains("collapse/expand")),
        "`o` never opened on the full-screen log alone; last screen:\n{}",
        tui.screen()
    );
    // (2) `Tab` swaps the body to the tree: the `Tree` title and a node label render, the
    // `Log ·` title is gone, and the one footer switches to the tree-nav legend with
    // `Tab log` naming its destination.
    tui.send(b"\t");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("svc")
            && s.contains("Tree")
            && s.contains("echo SIB")
            && s.contains("collapse/expand")
            && s.contains("Tab log")
            && !s.contains("Log ·")
            && !s.contains("scroll")),
        "`Tab` never swapped to the full-screen tree; last screen:\n{}",
        tui.screen()
    );
    // (3) `Tab` again returns to the log — the round trip, one pane throughout.
    tui.send(b"\t");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Log ·")
            && s.contains("FAILOUT")
            && s.contains("Tab tree")
            && !s.contains("Tree")),
        "`Tab` never returned to the full-screen log; last screen:\n{}",
        tui.screen()
    );

    tui.send(b"q");
    let client = tui.wait_exit(BUDGET);
    assert_eq!(
        client.status.code(),
        Some(0),
        "the client detaches with exit 0"
    );

    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly (exit 0); stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The run-view **node→log scoping** end to end (ADR-0071 slice C, ADR-0076): with the tree
/// shown, `s` scopes the log to the tree cursor node's own output **and lands on it** in one
/// keystroke; moving the cursor with the tree shown re-scopes the log BEHIND it, so the next
/// `Tab` arrives already scoped with no further `s`; and `s` on the log un-scopes back to the
/// whole service in place. Two leaves emit distinct output — `echo A''OUT` and `echo B''OUT` — where the
/// `''` keeps the tree *labels* (`echo A''OUT`) from matching the output *needles* (`AOUT`), so
/// the log-pane content is the sole discriminator. `B` then wedges on a `RELEASE` sentinel so the
/// service stays Busy and the node ids/cursor are stable across the key sequence; the teardown
/// releases it mid-drain so the daemon exits 0. Drives the real attach → run → split render →
/// key path, so the follow is *observed* over the wire, not asserted on a fixture.
#[test]
fn top_scope_follows_the_tree_cursor_across_nodes() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "core"; import "core:interval"
svc :: service(interval) {
  every 200ms

  on_run(run: core.Run) {
    $ echo A''OUT
    $ echo B''OUT; until [ -f RELEASE ]; do sleep 0.05; done
  }
}
"#,
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("svc")),
        "the client never rendered the svc row; last screen:\n{}",
        tui.screen()
    );
    // The board boots flat with the cursor on the one service (ADR-0066 amendment): `o` opens
    // the output view on the full-screen log (ADR-0076).
    tui.send(b"o");
    // Unscoped: the log shows the WHOLE service — both leaves' output — and titles `Log · all`.
    // This also proves both leaves have run (A closed, B echoed then wedged).
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Log · all")
            && s.contains("AOUT")
            && s.contains("BOUT")),
        "the run view never opened showing the whole service log; last screen:\n{}",
        tui.screen()
    );

    // `Tab` shows the tree; `G` jumps the cursor to the frontier (the newest-opened node — the
    // running `B` leaf); `s` scopes the log to it **and lands on it** in ONE keystroke. The log
    // now shows only `BOUT`, its title names the node, and `AOUT` is filtered out.
    tui.send(b"\t");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Tree") && !s.contains("Log ·")),
        "Tab never showed the tree pane; last screen:\n{}",
        tui.screen()
    );
    tui.send(b"G");
    tui.send(b"s");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Log · echo B")
            && s.contains("BOUT")
            && !s.contains("AOUT")
            && !s.contains("Tree")),
        "`s` on the tree never landed on the log scoped to node B; last screen:\n{}",
        tui.screen()
    );

    // `Tab` back to the tree and move the cursor UP one node onto the sibling `A` leaf: the log
    // re-scopes BEHIND the tree, so the next `Tab` arrives showing `AOUT` only with its title
    // renamed to node A — no further `s`.
    tui.send(b"\t");
    tui.send(b"k");
    tui.send(b"\t");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Log · echo A")
            && s.contains("AOUT")
            && !s.contains("BOUT")),
        "the cursor move never re-scoped the log behind the tree; last screen:\n{}",
        tui.screen()
    );

    // `s` on the log un-scopes back to the whole service, in place — both outputs return under
    // `Log · all` and the log is still the shown pane.
    tui.send(b"s");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Log · all")
            && s.contains("AOUT")
            && s.contains("BOUT")
            && !s.contains("Tree")),
        "un-scoping never returned the whole service log in place; last screen:\n{}",
        tui.screen()
    );

    // Detach, then drain: SIGINT begins the drain (no new runs), and releasing the wedged `B`
    // lets the in-flight run finish so the daemon exits 0 rather than lingering on the sleep.
    tui.send(b"q");
    assert_eq!(
        tui.wait_exit(BUDGET).status.code(),
        Some(0),
        "the client detaches with exit 0"
    );
    signal_child(&daemon, libc::SIGINT);
    std::fs::write(dir.path().join("RELEASE"), b"").expect("create RELEASE sentinel");
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly once the wedged run is released; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The run-tree **scrollbar**: a run tree taller than the pane shows the
/// `░`/`█` gutter in its last column — the same 1-column scrollbar the log view carries
/// (ADR-0027), driven by the *shared* `scrollbar` thumb helper. A short PTY (14 rows → a
/// handful of body rows) plus a run of a dozen-plus `$` steps — one with a long label
/// that must truncate — overflows the pane, so the proportional thumb renders over the
/// wire. Drives the real attach → run → tree render path, not a canned fixture.
#[test]
fn top_run_tree_shows_a_scrollbar_when_it_overflows() {
    // A long first command so its node label overflows the pane and must budget-truncate
    // against the reduced (gutter-reserved) width — the adversarial input for the rail.
    let mut run = String::from("    $ echo ");
    run.push_str(&"long".repeat(30));
    run.push('\n');
    // Then a dozen more short leaves so the flattened tree is far taller than the body.
    for i in 0..14 {
        run.push_str(&format!("    $ echo step{i:02}\n"));
    }
    let svc = format!(
        "import \"core\"; import \"core:interval\"\nsvc :: service(interval) {{\n  every 300ms\n\n  on_run(run: core.Run) {{\n{run}  }}\n}}\n"
    );

    let dir = dir_with_tree("", &[("grp", &svc)]);
    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    // A short PTY (14 rows) so the body cannot hold the ~15 leaves → the tree overflows.
    let tui = spawn_captured_sized(dir.path(), &["top"], &[], 100, 14);
    // The board boots flat (ADR-0066 amendment): the service is a top-level qualified row and the
    // boot cursor is already on it, so no header has to be opened or stepped off.
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("svc")),
        "the svc row never rendered; last screen:\n{}",
        tui.screen()
    );
    // Open the selected service's run view (`o`) and `Tab` to its tree pane (ADR-0076: `o`
    // lands on the log).
    tui.send(b"o");
    tui.send(b"\t");
    // A run's trace crosses the wire; the tree pane, taller than its half of the body, paints
    // the `░`/`█` scrollbar gutter (the thumb `█` is always present when a scrollbar shows).
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Tree") && s.contains('█')),
        "the overflowing run tree never painted a scrollbar thumb; last screen:\n{}",
        tui.screen()
    );
    // The gutter sits in the last column (col 99 on a 100-wide PTY), exactly like the log
    // view's — proving the split reserved the rightmost column for the bar.
    let track = tui.glyph_columns('░');
    let thumb = tui.glyph_columns('█');
    assert!(
        track.contains(&99) || thumb.contains(&99),
        "the scrollbar gutter must sit in the last column; track={track:?} thumb={thumb:?}; last screen:\n{}",
        tui.screen()
    );

    tui.send(b"q");
    let client = tui.wait_exit(BUDGET);
    assert_eq!(
        client.status.code(),
        Some(0),
        "the client detaches with exit 0"
    );

    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly (exit 0); stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The default-icon failed-run cue end-to-end: a default-icon service whose
/// fast run **fails** flips its 🔹 (small blue diamond) to 🔸 (small orange diamond) in the
/// live list, riding the fail counter's lifetime. `svc` (default icon, no config `icon`) runs
/// every 200ms and its lone `$` line fails, so the client — parked on the list view — watches
/// the row that opened 🔹 repaint to 🔸 the moment the first run faults, alongside a non-zero
/// fail count. Proves the flip crosses the real wire (`card.fail` stamped daemon-side, folded
/// client-side) at the single render chokepoint, not just in a unit view.
#[test]
fn top_default_icon_flips_to_warning_on_a_failed_run() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            "import \"core\"; import \"core:interval\"\nsvc :: service(interval) {\n  every 200ms\n\n  on_run(run: core.Run) {\n    $ false\n  }\n}\n",
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    // On attach — before any run has faulted — the default-icon svc row wears the clean 🔹.
    assert!(
        tui.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("svc") && l.contains("🔹"))),
        "the svc row never rendered its clean 🔹 icon; last screen:\n{}",
        tui.screen()
    );
    // The first failed run flips the icon to 🔸 on the *same* row, with a non-zero fail count.
    assert!(
        tui.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("svc") && l.contains("🔸"))),
        "the svc row never flipped to 🔸 after a failed run; last screen:\n{}",
        tui.screen()
    );
    let svc_line = tui
        .screen()
        .lines()
        .find(|l| l.contains("svc"))
        .expect("a svc row")
        .to_string();
    assert!(
        !svc_line.contains("🔹"),
        "the failed svc row still carries the clean 🔹; line: {svc_line:?}"
    );

    tui.send(b"q");
    let client = tui.wait_exit(BUDGET);
    assert_eq!(
        client.status.code(),
        Some(0),
        "the client detaches with exit 0"
    );

    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly (exit 0); stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The default-icon **switched-off** flip end-to-end (the third sibling of the color
/// and size flips above): a stopped service leaves the diamonds entirely for ▪️, so the icon strip
/// answers "is anything switched off?" — which it could not while a stopped service and an armed,
/// idle one both wore 🔹. Two default-icon services on one board (a `service(interval)` `every 1h` pair
/// that settles `Idle` and never runs) so the flip is watched *against a live control*: `x` stops
/// the selected one over the real wire, its row repaints 🔹 → ▪️ while its sibling keeps 🔹 on the
/// same screen, and `s` starts it back to 🔹 — proving the cue rides the badge's real lifetime at
/// the single `card_icon` chokepoint, not just in a unit view.
#[test]
fn top_default_icon_becomes_the_off_square_when_a_service_is_stopped() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            &format!("{}\n{}", hourly("svc"), hourly("staubchen")),
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    // The row for `name`, once the screen has one — the icon assertions read the whole line so a
    // glyph landing on the *other* service's row can never satisfy them.
    let row = |s: &str, name: &str| -> Option<String> {
        s.lines()
            .find(|l| l.contains(name))
            .map(std::string::ToString::to_string)
    };

    let tui = attach_and_wait_for_board(dir.path());
    // Both default-icon services arm and park: two 🔹 rows, indistinguishable — which is exactly
    // the state the stop has to break.
    assert!(
        tui.wait_until(BUDGET, |s| ["svc", "staubchen"].iter().all(
            |n| row(s, n).is_some_and(|l| l.contains("🔹") && l.contains("Idle"))
        )),
        "the two armed, idle rows never both rendered 🔹; last screen:\n{}",
        tui.screen()
    );

    // The flat boot cursor is already on the first service (ADR-0066 amendment), so `x` is a
    // *service* stop — no header to step off, and none to fan out over — and the sibling stays
    // armed.
    // Selection is style-only, so it is read off the bar's vt100 attributes. The sibling is
    // `grp.staubchen`, so the needle cannot false-positive onto the wrong row.
    tui.wait_for_selection(BUDGET, |rows| rows.iter().any(|r| r.contains("grp.svc")))
        .unwrap_or_else(|rows| {
            panic!(
                "the cursor never landed on the svc row (bar rows {rows:?}); last screen:\n{}",
                tui.screen()
            )
        });

    // `x` stops the selected `svc` over the wire; its row repaints to ▪️ …
    tui.send(b"x");
    assert!(
        tui.wait_until(BUDGET, |s| row(s, "svc")
            .is_some_and(|l| l.contains("▪️") && l.contains("Stopped"))),
        "the stopped svc row never wore the ▪️ switched-off square; last screen:\n{}",
        tui.screen()
    );
    let screen = tui.screen();
    let stopped = row(&screen, "svc").expect("the stopped svc row");
    assert!(
        !stopped.contains("🔹"),
        "the stopped row still carries the armed-idle 🔹; line: {stopped:?}"
    );
    // … while its untouched sibling still reads 🔹 on the same frame: off is now distinguishable
    // from armed-and-waiting at a glance, which is the whole point of the glyph.
    let armed = row(&screen, "staubchen").expect("the sibling row");
    assert!(
        armed.contains("🔹") && !armed.contains("▪️"),
        "the untouched sibling should still read 🔹; line: {armed:?}"
    );

    // `s` starts it back: the square is not sticky — it rides the badge, and a re-armed service
    // is an armed, idle one again.
    tui.send(b"s");
    assert!(
        tui.wait_until(BUDGET, |s| row(s, "svc")
            .is_some_and(|l| l.contains("🔹") && !l.contains("▪️"))),
        "the restarted svc row never went back to 🔹; last screen:\n{}",
        tui.screen()
    );

    tui.send(b"q");
    let client = tui.wait_exit(BUDGET);
    assert_eq!(
        client.status.code(),
        Some(0),
        "the client detaches with exit 0"
    );

    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly (exit 0); stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The palette depth switch end-to-end (ADR-0060 §7): `color truecolor` in the
/// **client's own** `top.afkd` makes a live `afkd top` paint the `▶ Busy` state cell in
/// the terminal blue `#2eb8f8` — the same blue the 🔹/🔷 row icons already carry as
/// self-coloured emoji, which is what the TUI's accent has to match — instead of the
/// terminal-defined ANSI cyan.
///
/// Driven the way `top_default_icon_grows_the_diamond_while_a_run_executes` drives a catchable
/// Busy window: a `service(manual)` with a slow `on_run` (`sleep 4`), forced to run with `t`.
/// The hue is read off the **vt100 grid** at the badge glyph's own column (never a byte index —
/// the `▶` is multi-byte), so this is the real SGR the client emitted, not a `TestBackend`
/// value. The absence sweep on the other side is what makes it a *move*: no cell on the frame
/// carries ANSI cyan any more, so the accent left the 16-colour palette rather than gaining a
/// second spelling.
///
/// The same run proves two more halves of the switch at no extra cost. The **daemon** never
/// reads `top.afkd` (lang-v2 §17.2), so it drains cleanly at exit 0 whatever depth the client
/// paints at. And the client's selection bar is found by
/// `selection_bar_rows` before any key is sent, which at this depth is the 24-bit `#0d4a63`
/// bar: the helper really is palette-independent, not quietly pinned to `Indexed(24)`.
#[test]
fn top_paints_busy_in_the_brand_blue_under_truecolor() {
    /// The TUI's accent at 24-bit depth: `#2eb8f8`, the 🔹/🔷 row icons' own blue.
    const BRAND_BLUE: vt100::Color = vt100::Color::Rgb(0x2e, 0xb8, 0xf8);
    /// The ANSI cyan the accent used to be (SGR 36), which must now appear nowhere.
    const ANSI_CYAN: vt100::Color = vt100::Color::Idx(6);

    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            "import \"core\"; import \"core:manual\"\nsvc :: service(manual) {\n  on_run(run: core.Run) {\n    $ sleep 4\n  }\n}\n",
        )],
    );
    write_sibling(dir.path(), "top.afkd", "color truecolor\n");

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    // `NO_COLOR` is set empty rather than left to the ambient environment: the convention
    // counts a *non-empty* value as "suppress", so this pins the precedence's top rung open
    // without depending on how the suite was launched.
    let tui = spawn_captured_with_env(dir.path(), &["top"], &[("NO_COLOR", "")]);
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Service")),
        "the board never painted its column header on attach; last screen:\n{}",
        tui.screen()
    );
    tui.wait_for_selection(BUDGET, |rows| !rows.is_empty())
        .unwrap_or_else(|rows| {
            panic!(
                "no row carried the 24-bit selection bar on attach (bar rows {rows:?}); last \
                 screen:\n{}",
                tui.screen()
            )
        });

    // Force a run of the parked service: the `sleep 4` holds it `▶ Busy` for a catchable window.
    tui.send(b"t");
    assert!(
        tui.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("svc") && l.contains("▶ Busy"))),
        "the svc row never rendered its `▶ Busy` badge after the forced run; last screen:\n{}",
        tui.screen()
    );

    // The badge glyph's cell, located by **column position** on the row that carries the
    // badge — the same grid-first read the drain-header parity test takes.
    let (row, col) = (0..40u16)
        .find_map(|r| {
            let cells = tui.row_cells(r);
            let text: String = cells
                .iter()
                .map(|(c, _)| if c.is_empty() { " " } else { c.as_str() })
                .collect();
            (text.contains("svc") && text.contains("▶ Busy"))
                .then(|| cells.iter().position(|(c, _)| c == "▶").map(|c| (r, c)))
                .flatten()
        })
        .unwrap_or_else(|| {
            panic!(
                "the busy svc row renders its badge glyph; last screen:\n{}",
                tui.screen()
            )
        });
    let cells = tui.row_cells(row);
    assert_eq!(
        cells[col].1,
        BRAND_BLUE,
        "the `▶ Busy` state cell paints the terminal blue under `color truecolor`; \
         last screen:\n{}",
        tui.screen()
    );
    // The label rides the same hue as its glyph — the accent is the whole `State` cell, not
    // one decorated character.
    assert_eq!(
        cells[col + 2].0,
        "B",
        "the badge label follows its glyph one space later"
    );
    assert_eq!(
        cells[col + 2].1,
        BRAND_BLUE,
        "the badge label carries the accent too"
    );

    // The move, not an addition: the 16-colour cyan is gone from the whole frame.
    for r in 0..40u16 {
        for (x, (cell, fg)) in tui.row_cells(r).into_iter().enumerate() {
            assert_ne!(
                fg, ANSI_CYAN,
                "cell ({x},{r}) {cell:?} still paints the ANSI cyan the accent moved off"
            );
        }
    }

    tui.send(b"q");
    let client = tui.wait_exit(BUDGET);
    assert_eq!(
        client.status.code(),
        Some(0),
        "the client detaches with exit 0"
    );
    assert!(
        client.stderr.is_empty(),
        "a well-formed `color` value prints nothing on stderr: {}",
        String::from_utf8_lossy(&client.stderr)
    );

    // The daemon never read the client's file.
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon ignores the client's `color` and drains cleanly (exit 0); \
         stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The pre-run tier's own hue, end-to-end: at `color truecolor` a `▷ Queued` cell and
/// the `▶ Busy` cell beside it carry **different foreground colours** — `#298ab9`, a darker step
/// of the accent, against the accent's own `#2eb8f8` — rather than one hue told apart by a `DIM`
/// attribute a terminal is free to ignore.
///
/// Driven on the only board a real daemon puts a waiter on: two services on one `heavy :: queue`
/// lane, the holder pinned inside a slow run and the waiter forced to run behind it (the same
/// fixture `top_shows_a_queue_blocked_run_as_queued_then_re_anchors_busy_on_acquire` uses). So
/// the two tiers are on screen **in the same frame**, which is the comparison the contract is
/// about — a hue read from two separate frames would prove nothing about telling them apart.
///
/// Both cells are read off the **vt100 grid** at their own badge glyph's column, so these are
/// the SGR triples the client actually emitted. The `DIM` is asserted still present on the
/// queued cell, so the new hue was *added* to the weight cue rather than traded for it — the
/// `truecolor` arm keeps the `ansi` arm's modifier baseline exactly (`docs/tui-style.md` §5).
#[test]
fn top_paints_the_pre_run_tier_a_darker_step_of_the_accent_under_truecolor() {
    /// afkd's accent at 24-bit: `▶ Busy`, the one thing that shouts.
    const ACCENT: vt100::Color = vt100::Color::Rgb(0x2e, 0xb8, 0xf8);
    const ACCENT_DIM: vt100::Color = vt100::Color::Rgb(0x29, 0x8a, 0xb9);

    let dir = dir_with_config(
        r#"import "core"; import "core:interval"

heavy :: queue

holder :: service(interval) {
  every 1h

  queue heavy

  on_run(run: core.Run) {
    $ sleep 6
  }
}

waiter :: service(interval) {
  every 1h

  queue heavy

  on_run(run: core.Run) {
    $ sleep 4
  }
}
"#,
    );
    write_sibling(dir.path(), "top.afkd", "color truecolor\n");

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    // `NO_COLOR` is pinned empty, as the sibling depth test does: the convention counts only a
    // *non-empty* value as "suppress", so this holds the precedence's top rung open however the
    // suite was launched.
    let tui = spawn_captured_with_env(dir.path(), &["top"], &[("NO_COLOR", "")]);
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Service")),
        "the board never painted its column header on attach; last screen:\n{}",
        tui.screen()
    );
    tui.wait_for_selection(BUDGET, |rows| !rows.is_empty())
        .unwrap_or_else(|rows| {
            panic!(
                "no row carried the 24-bit selection bar on attach (bar rows {rows:?}); last \
                 screen:\n{}",
                tui.screen()
            )
        });

    // The holder takes the lane for six seconds; the waiter is then forced to run behind it and
    // parks at the door. Both states hold for a catchable window, in one frame.
    tui.send(b"t");
    assert!(
        tui.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("holder") && l.contains("▶ Busy"))),
        "the holder row never went `▶ Busy` on the lane; last screen:\n{}",
        tui.screen()
    );
    tui.send(b"j");
    tui.send(b"t");
    assert!(
        tui.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("waiter") && l.contains("▷ Queued"))
            && s.lines()
                .any(|l| l.contains("holder") && l.contains("▶ Busy"))),
        "the two tiers never shared a frame (`▷ Queued` behind `▶ Busy`); last screen:\n{}",
        tui.screen()
    );

    // The badge glyph's cell on the row that carries it, located by **column position** on the
    // grid — never a byte index, since `▶`/`▷` are multi-byte and a wide 🔷 sits left of them.
    let badge_cell = |service: &str, sym: &str| -> (String, vt100::Color, bool) {
        let parser_row = (0..40u16).find_map(|r| {
            let cells = tui.row_cells(r);
            let text: String = cells
                .iter()
                .map(|(c, _)| if c.is_empty() { " " } else { c.as_str() })
                .collect();
            (text.contains(service) && text.contains(sym))
                .then(|| cells.iter().position(|(c, _)| c == sym).map(|c| (r, c)))
                .flatten()
        });
        let (row, col) = parser_row.unwrap_or_else(|| {
            panic!(
                "the {service} row renders its {sym:?} badge glyph; last screen:\n{}",
                tui.screen()
            )
        });
        let cells = tui.row_cells(row);
        // The label rides its glyph's hue: the accent is the whole `State` cell, not one
        // decorated character, so the label's own colour is what is compared.
        let label = cells[col + 2].clone();
        (label.0, label.1, tui.cell_is_dim(row, col))
    };
    let (busy_label, busy_fg, busy_dim) = badge_cell("holder", "▶");
    let (queued_label, queued_fg, queued_dim) = badge_cell("waiter", "▷");

    assert_eq!(busy_label, "B", "the busy label follows its glyph");
    assert_eq!(queued_label, "Q", "the queued label follows its glyph");
    assert_eq!(
        busy_fg,
        ACCENT,
        "`▶ Busy` paints afkd's accent under `color truecolor`; last screen:\n{}",
        tui.screen()
    );
    assert_eq!(
        queued_fg,
        ACCENT_DIM,
        "`▷ Queued` paints the accent's darker pre-run step; last screen:\n{}",
        tui.screen()
    );
    assert_ne!(
        busy_fg,
        queued_fg,
        "the pre-run tier is told apart from busy by a **colour**, not by an attribute a \
         terminal may drop; last screen:\n{}",
        tui.screen()
    );
    // …and the weight ladder survives the new hue: busy is not dimmed, the waiter still is.
    assert!(!busy_dim, "the busy badge is not dimmed");
    assert!(
        queued_dim,
        "the queued badge keeps its DIM at 24-bit — the hue is added to the weight cue, not \
         traded for it; last screen:\n{}",
        tui.screen()
    );

    tui.send(b"q");
    let client = tui.wait_exit(BUDGET);
    assert_eq!(
        client.status.code(),
        Some(0),
        "the client detaches with exit 0"
    );
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly (exit 0); stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The fallback half of the switch, end-to-end: a **bad** `color` value is a stamped
/// `<file>:<line>:<col>: error: …` line on plain stderr — emitted *before* the alternate screen swallows
/// it — and the session runs on at today's 16-colour depth rather than refusing to start over
/// a colour. `top`'s config read is best-effort by design, and this is what that means in
/// practice.
#[test]
fn top_reports_a_bad_color_value_and_runs_on_in_ansi() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            "import \"core\"; import \"core:manual\"\nsvc :: service(manual) {\n  on_run(run: core.Run) {\n    $ sleep 4\n  }\n}\n",
        )],
    );
    write_sibling(dir.path(), "top.afkd", "color truecolour\n");

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = spawn_captured_with_env(dir.path(), &["top"], &[("NO_COLOR", "")]);
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Service")),
        "the board never painted despite the bad colour value; last screen:\n{}",
        tui.screen()
    );

    // The session is alive and painting at the fallback depth: the busy accent is the ANSI
    // cyan, exactly as it was before the key existed.
    tui.send(b"t");
    assert!(
        tui.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("svc") && l.contains("▶ Busy"))),
        "the svc row never went busy on the fallback depth; last screen:\n{}",
        tui.screen()
    );
    let busy = (0..40u16)
        .find_map(|r| {
            let cells = tui.row_cells(r);
            let text: String = cells
                .iter()
                .map(|(c, _)| if c.is_empty() { " " } else { c.as_str() })
                .collect();
            (text.contains("svc") && text.contains("▶ Busy"))
                .then(|| cells.iter().position(|(c, _)| c == "▶").map(|c| cells[c].1))
                .flatten()
        })
        .expect("the busy svc row renders its badge glyph");
    assert_eq!(
        busy,
        vt100::Color::Idx(6),
        "a rejected value falls back to the 16-colour accent, not to no colour at all"
    );

    tui.send(b"q");
    let client = tui.wait_exit(BUDGET);
    assert_eq!(client.status.code(), Some(0), "the session still exits 0");

    // Exactly one stamped §18.1 headline, naming the file, the `color` line and column and the
    // offending word — on stderr, which never entered the alternate screen.
    let stderr = String::from_utf8_lossy(&client.stderr);
    let faults: Vec<&str> = stderr
        .lines()
        .filter(|l| l.contains("error: color has no value"))
        .collect();
    assert_eq!(
        faults.len(),
        1,
        "exactly one colour fault is reported; stderr=\n{stderr}"
    );
    let fault = faults[0];
    assert!(
        fault.contains("top.afkd:1:7:"),
        "the fault is stamped with the client file and the `color` value's position: {fault}"
    );
    assert!(
        fault.contains("\"truecolour\""),
        "the fault quotes the bad word: {fault}"
    );

    signal_child(&daemon, libc::SIGINT);
    assert_eq!(
        wait_or_kill(daemon, BUDGET).status.code(),
        Some(0),
        "the daemon is untouched by the client's bad colour value"
    );
}

/// The default-icon **size** flip end-to-end: a
/// default-icon service *grows* its diamond to the large 🔷 while it is executing service code,
/// and shrinks back once parked — so the leftmost icon strip alone shows what is running. A
/// `service(manual)` `svc` (default icon, never runs on its own) has a **slow, failing** `on_run`
/// (`sleep 4; false`) so a forced run holds a catchable in-flight window — wide enough that the
/// badge elapsed visibly ticks while the silent leaf is open: forced to run with `t`,
/// its row grows 🔹 → 🔷 (executing, still clean) while the run sleeps, then settles to 🔸
/// (parked, failed) once the run faults and the fail counter ticks. A second forced run then
/// shows 🔶 (executing **and** failed) — proving the full 2×2 (size × color) crosses the real
/// wire at the single `card_icon` chokepoint, not just in a unit view. Complements
/// `top_default_icon_flips_to_warning_on_a_failed_run`, which pins the parked color axis with a
/// fast run; here the slow run exposes the activity axis.
#[test]
fn top_default_icon_grows_the_diamond_while_a_run_executes() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            "import \"core\"; import \"core:manual\"\nsvc :: service(manual) {\n  on_run(run: core.Run) {\n    $ sleep 4; false\n  }\n}\n",
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    // Parked and clean on attach: a `manual` service never runs on its own, so the default-icon svc row
    // renders the small 🔹 and settles `Idle`.
    assert!(
        tui.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("svc") && l.contains("🔹") && l.contains("Idle"))),
        "the svc row never rendered its parked 🔹 icon; last screen:\n{}",
        tui.screen()
    );

    // Force a run of it (`t` on the selected member): the slow `on_run` holds it `Busy`, so the row
    // grows to the large 🔷 — executing, still clean (the fail counter has not ticked yet). The
    // run's elapsed rides the `▶ Busy {elapsed}` badge in the `State` column live over the wire
    // (ADR-0030). The `sleep 4` is a silent `$` leaf — it opens its `Cmd` node, stamps the
    // anchor once, then emits nothing — so the freeze holds: the `Last Activity` cell reads
    // `now` (an executing command is not dead air, and blank would read as "nothing"), NOT a
    // climbing age, while the badge keeps ticking `Busy Ns`. The badge must have *ticked off
    // zero* — `Busy 1s`, seconds into the run — in the same frame, which is what makes `now` a
    // real claim rather than an artifact of the first sub-second frame: a cell that climbed with
    // the silence would read a duration by then. The read is taken out of the cell's own grid
    // column, so the neighbouring `Next Run` can never stand in for it.
    tui.send(b"t");
    assert!(
        tui.wait_until(BUDGET, |s| s.lines().any(|l| l.contains("svc")
            && l.contains("🔷")
            && l.contains("Busy 1s"))
            && tui.column_cell("Last Activity", "svc").as_deref() == Some("now")),
        "the svc row never grew to 🔷 with a ticking `Busy 1s` badge and a `Last Activity` \
         reading `now` (not a climbing age) while its silent command executed; last screen:\n{}",
        tui.screen()
    );

    // The run faults: the row shrinks back to the small diamond, now orange (🔸) — parked, with
    // a failed run on the counter.
    assert!(
        tui.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("svc") && l.contains("🔸") && l.contains("Idle"))),
        "the svc row never shrank to the parked 🔸 after its run faulted; last screen:\n{}",
        tui.screen()
    );

    // A second forced run, now with a failed run behind it: the row shows the large *orange*
    // diamond 🔶 — the last 2×2 cell (executing × failed) over the wire.
    tui.send(b"t");
    assert!(
        tui.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("svc") && l.contains("🔶"))),
        "the svc row never grew to the large orange 🔶 on a rerun with failed runs; last \
         screen:\n{}",
        tui.screen()
    );

    tui.send(b"q");
    let client = tui.wait_exit(BUDGET);
    assert_eq!(
        client.status.code(),
        Some(0),
        "the client detaches with exit 0"
    );

    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly (exit 0); stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Whether a captured screen line is the `Queues` section's own column-header row.
///
/// The section is its own five-column table now, so the retired bare `Queues` word has no
/// successor to match on: it is found by its first column's name plus two labels no service row
/// spells. `trim_start`-anchored rather than a column-0 equality, because the list pane's x is
/// not the terminal's in every layout `e2e_top` drives.
fn is_queue_header(line: &str) -> bool {
    line.trim_start().starts_with("Queue ")
        && line.contains("Parallelism")
        && line.contains("Waiting")
}

/// The section's column-header line on `screen`, if the board has drawn it.
fn queue_header_line(screen: &str) -> Option<String> {
    screen
        .lines()
        .find(|l| is_queue_header(l))
        .map(str::to_string)
}

/// The whole painted line of the lane named `name`. Since the section became its own table the
/// line **is** the row — identity cell, the bar and its pips, then the three numbers — so
/// there is nothing to slice off its front.
fn lane_line(screen: &str, name: &str) -> Option<String> {
    let needle = format!("🧵 {name}");
    screen
        .lines()
        .find(|l| l.contains(&needle))
        .map(|l| l.trim_end().to_string())
}

/// The `cells`-wide display slice of `line` under the section header's `label` column — the
/// same geometry the operator's eye follows down the section. Measured, never byte-indexed:
/// `🧵`, `▮`, `▯`, `╎` and `∙` are all multi-byte, so a byte offset would lie.
fn queue_cell(header: &str, line: &str, label: &str, cells: usize) -> String {
    use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
    let at = header
        .find(label)
        .unwrap_or_else(|| panic!("{label:?} in the section header {header:?}"));
    let x = UnicodeWidthStr::width(&header[..at]);
    let mut out = String::new();
    let mut col = 0usize;
    for ch in line.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if col >= x && col + w <= x + cells {
            out.push(ch);
        }
        col += w;
    }
    out.trim().to_string()
}

/// How many display cells the section's `label` column spans, read off the header itself: the
/// next label's display column minus this one's, or what is left of the header for the last.
/// Derived rather than typed, so a slice below cannot rot the next time the section's floor
/// moves. The span includes the column's own trailing gutter — this is a `cli` integration
/// test and has no access to `shell::COLUMN_SPACING` — which is blank pad on every row by
/// construction, so no read changes and the last literal goes.
fn queue_col_cells(header: &str, label: &str) -> usize {
    use unicode_width::UnicodeWidthStr;
    const LABELS: [&str; 5] = ["Queue", "Capacity", "Parallelism", "Held", "Waiting"];
    let x = |l: &str| {
        let at = header
            .find(l)
            .unwrap_or_else(|| panic!("{l:?} in the section header {header:?}"));
        UnicodeWidthStr::width(&header[..at])
    };
    let i = LABELS
        .iter()
        .position(|l| *l == label)
        .unwrap_or_else(|| panic!("{label:?} is not one of the section's columns"));
    let end = LABELS
        .get(i + 1)
        .map_or_else(|| UnicodeWidthStr::width(header.trim_end()), |l| x(l));
    end - x(label)
}

/// Every lane's three numbers on `screen`, read at the columns the section's own header puts
/// them at: `(lane, parallelism, held, waiting)`. Empty before the section has drawn.
fn lane_numbers(screen: &str) -> Vec<(String, String, String, String)> {
    let Some(header) = queue_header_line(screen) else {
        return Vec::new();
    };
    screen
        .lines()
        .filter(|l| l.contains('🧵'))
        .map(|line| {
            let name = line
                .trim_start()
                .trim_start_matches('🧵')
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_string();
            (
                name,
                queue_cell(&header, line, "Parallelism", 2),
                queue_cell(&header, line, "Held", 2),
                queue_cell(&header, line, "Waiting", 2),
            )
        })
        .collect()
}

/// **The `Queues` section, end to end against a real daemon.**
///
/// Driven over a declared `heavy :: queue { capacity 2 }` with two services on it, one of them
/// deliberately **stopped**: `s` on a lane row must reach no wire, and a still-`Stopped` row is
/// the observable that proves it (the same key one row up would have started it).
///
/// The run: the section appears under the services with its bar and its counts; `G` lands the
/// cursor on the lane row; `h` narrows it and the footer flashes the daemon's effective value;
/// a second `h` **pauses** the lane — there is no floor left, so `h` at 1 writes `0`, the width
/// cell reads `0` and the capacity bar empties; `l` widens it and the member service's own info
/// view reads the same number back.
#[test]
fn top_lists_the_queue_lanes_and_moves_the_one_under_the_cursor() {
    let dir = dir_with_config(
        r#"import "core"; import "core:interval"

heavy :: queue { capacity 2 }
bulk :: queue { capacity 32 }

render :: service(interval) {
  every 1h

  queue heavy

  on_run(run: core.Run) {
    $ true
  }
}

encode :: service(interval) {
  every 1h

  queue     heavy
  autostart false

  on_run(run: core.Run) {
    $ true
  }
}

archive :: service(interval) {
  every 1h

  queue bulk

  on_run(run: core.Run) {
    $ true
  }
}
"#,
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    // The section: its own column-header row under the last service row, then one row per lane
    // — the whole composed line, escaping the grid from column 0. Nothing is running, so both
    // bars read free and both counts read zero.
    assert!(
        tui.wait_until(BUDGET, |s| {
            let lines: Vec<&str> = s.lines().collect();
            lines.iter().enumerate().any(|(i, l)| {
                is_queue_header(l)
                    && lines[i + 1..]
                        .iter()
                        .any(|row| row.contains("🧵 heavy") && row.contains("▯▯"))
            }) && lane_numbers(s).contains(&(
                "heavy".to_string(),
                "2".to_string(),
                "0".to_string(),
                "0".to_string(),
            ))
        }),
        "the board never drew its queue section; last screen:\n{}",
        tui.screen()
    );
    // …and the retired bare word is nowhere on the screen: the header row replaced it.
    assert!(
        !tui.screen().contains("Queues"),
        "the retired section word is still painted; last screen:\n{}",
        tui.screen()
    );
    // The section is below the services, not above them: every row is still on the board.
    assert!(
        ["render", "encode", "archive"]
            .iter()
            .all(|row| tui.screen().contains(row)),
        "the section replaced nothing; last screen:\n{}",
        tui.screen()
    );
    // The separator: one blank body line immediately above the section's header row, with a
    // service row above that — so the section does not read as one more tree row.
    assert!(
        tui.wait_until(BUDGET, |s| {
            let lines: Vec<&str> = s.lines().collect();
            lines
                .iter()
                .position(|l| is_queue_header(l))
                .is_some_and(|i| {
                    i >= 2
                        && lines[i - 1].trim().is_empty()
                        && ["render", "encode", "archive"]
                            .iter()
                            .any(|svc| lines[i - 2].contains(svc))
                })
        }),
        "the section never grew a blank row between the services and its header; last \
         screen:\n{}",
        tui.screen()
    );
    // Counted inside the header's own `Capacity` column, whose width is read off the header rather
    // than typed, so nothing here rots the next time the floor moves. The lane is idle, so every
    // cell is free and no mark is needed at this width.
    assert!(
        tui.wait_until(BUDGET, |s| {
            let lanes: Vec<&str> = s.lines().filter(|l| l.contains("🧵")).collect();
            let bar = queue_header_line(s).and_then(|h| {
                lane_line(s, "bulk")
                    .map(|l| queue_cell(&h, &l, "Capacity", queue_col_cells(&h, "Capacity")))
            });
            lanes.len() == 2
                && lanes[0].contains("🧵 bulk")
                && lanes[1].contains("🧵 heavy")
                && bar.as_deref().is_some_and(|b| {
                    b.chars().filter(|c| *c == '▯').count() == 32
                        && !b.contains('▮')
                        && !b.contains('+')
                        && !b.contains('╎')
                })
        }),
        "the wide lane never drew its whole 32-cell bar inside the `Capacity` column; last line \
         {:?}; screen:\n{}",
        lane_line(&tui.screen(), "bulk"),
        tui.screen()
    );
    // This is the geometry the operator reads, measured rather than byte-indexed.
    let aligned = lane_numbers(&tui.screen());
    assert_eq!(
        aligned,
        [
            ("bulk".into(), "32".into(), "0".into(), "0".into()),
            ("heavy".into(), "2".into(), "0".into(), "0".into()),
        ],
        "the lanes' cells do not sit under the section's headers; last screen:\n{}",
        tui.screen()
    );

    // `G` is the last row, which is the lane — the selection bar lands on it and the footer
    // becomes the lane arm (its two verbs, and nothing that is inert there).
    tui.send(b"G");
    assert!(
        tui.wait_for_selection(BUDGET, |rows| rows.iter().any(|r| r.contains("heavy")))
            .is_ok(),
        "`G` never put the selection bar on the lane row; last screen:\n{}",
        tui.screen()
    );
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("h narrow")
            && s.contains("l widen")
            && !s.contains("s start")
            && !s.contains("t run now")),
        "the lane row's footer never replaced the service arm; last screen:\n{}",
        tui.screen()
    );

    // `h` narrows the lane over the wire; the flash is the **daemon's** effective value, and
    // the row moves with it — bar included.
    tui.send(b"h");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Queue heavy · parallelism set to 1")),
        "`h` never flashed the daemon's narrowed lane; last screen:\n{}",
        tui.screen()
    );
    assert!(
        tui.wait_until(BUDGET, |s| lane_line(s, "heavy")
            .is_some_and(|l| l.contains('▯') && !l.contains("▯▯"))
            && lane_numbers(s).contains(&(
                "heavy".to_string(),
                "1".to_string(),
                "0".to_string(),
                "0".to_string(),
            ))),
        "the lane row never followed the narrow; last screen:\n{}",
        tui.screen()
    );

    // …and narrowing one lane moved **no** cell on the other's row: the whole point of the
    // section's fixed columns, proved against a live daemon rather than a fixture.
    assert_eq!(
        lane_numbers(&tui.screen())[0],
        aligned[0],
        "`h` on one lane moved the other lane's cells; last screen:\n{}",
        tui.screen()
    );

    // A second `h` **pauses** the lane. The client owned no bound before and still owns
    // none; what changed is that the daemon has no floor left to answer with, so what comes
    // back is the pause the operator asked for. Asserted after letting the first flash expire,
    // so the second one is a fresh answer and not the first one still on screen — and it now
    // carries a *different* number, which makes that unambiguous.
    assert!(
        tui.wait_until(BUDGET, |s| !s.contains("Queue heavy · parallelism")),
        "the first lane flash never expired; last screen:\n{}",
        tui.screen()
    );
    tui.send(b"h");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Queue heavy paused")),
        "`h` at 1 never paused the lane; last screen:\n{}",
        tui.screen()
    );
    assert!(
        lane_numbers(&tui.screen()).contains(&(
            "heavy".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
        )),
        "the paused lane's width cell never reached 0; last screen:\n{}",
        tui.screen()
    );
    // …and this lane's `Capacity` field is bar-less, because it is paused **and holding nothing**
    // — its `Held` cell reads `0`, asserted one screen above. `queue_bar_cells` targets
    // `max(capacity, held)`, so with neither there is no bar and neither an empty nor a filled
    // cell is drawn, where the width-1 arm above asserted exactly one `▯`. (A pause with a run
    // still in flight would draw that run's `▮`; this lane has none.) This is the one
    // genuinely new dashboard observable the pause ships.
    assert!(
        tui.wait_until(BUDGET, |s| lane_line(s, "heavy")
            .is_some_and(|l| !l.contains('▯') && !l.contains('▮'))),
        "the paused lane still paints a capacity bar; last screen:\n{}",
        tui.screen()
    );

    // `s` on a lane row reaches no wire: `encode` is **stopped**, and the same key one row up
    // would arm it. The observable is the row itself — read before and after, with a full
    // flash window in between so an ack or a state change would have had time to land.
    let encode_state = |tui: &CapturedTui| -> String {
        tui.screen()
            .lines()
            .find(|l| l.contains("encode"))
            .unwrap_or_default()
            .to_string()
    };
    assert!(
        encode_state(&tui).contains("Stopped"),
        "the fixture's second service is stopped before the press; last screen:\n{}",
        tui.screen()
    );
    tui.send(b"s");
    std::thread::sleep(Duration::from_millis(1500));
    let screen = tui.screen();
    assert!(
        encode_state(&tui).contains("Stopped"),
        "`s` on a lane row started the stopped service; last screen:\n{screen}"
    );
    assert!(
        !screen.contains("Started") && !screen.contains("Starting"),
        "`s` on a lane row reached the wire; last screen:\n{screen}"
    );
    assert!(
        !screen.contains("y confirm") && !screen.contains("Start 2 services"),
        "`s` on a lane row raised a confirm modal; last screen:\n{screen}"
    );
    // …and the cursor never left the lane, so the next key lands where the operator thinks.
    assert!(
        tui.wait_for_selection(BUDGET, |rows| rows.iter().any(|r| r.contains("heavy")))
            .is_ok(),
        "the selection left the lane row; last screen:\n{}",
        tui.screen()
    );

    // `+`/`-` are the same verb by its other spelling: the overview's own lane keys keep
    // working on a lane row, and act on the lane under the cursor there rather than on a card.
    let heavy_width = |s: &str, want: &str| {
        lane_numbers(s)
            .iter()
            .any(|(lane, parallelism, ..)| lane == "heavy" && parallelism == want)
    };
    // The lane starts **paused** here, since that is where the `h` arm above left it, so
    // `+` releases it to 1 and `-` pauses it again — two real moves, which proves the keys
    // are the same verb just as well as a no-op pair would have.
    tui.send(b"+");
    assert!(
        tui.wait_until(BUDGET, |s| heavy_width(s, "1")),
        "`+` on a lane row never released the paused lane under the cursor; last screen:\n{}",
        tui.screen()
    );
    tui.send(b"-");
    assert!(
        tui.wait_until(BUDGET, |s| heavy_width(s, "0")),
        "`-` on a lane row never paused it again; last screen:\n{}",
        tui.screen()
    );

    // The bound that **survives**: the cap is still the daemon's and the floor is gone, which
    // is the asymmetry the pause creates. `k` steps up to the 32-wide `bulk` lane and `l`
    // there flashes 32 again without moving it — the daemon's clamp, not a client bound.
    assert!(
        tui.wait_until(BUDGET, |s| !s.contains("Queue heavy paused")),
        "the lane flash never expired; last screen:\n{}",
        tui.screen()
    );
    tui.send(b"k");
    assert!(
        tui.wait_for_selection(BUDGET, |rows| rows.iter().any(|r| r.contains("bulk")))
            .is_ok(),
        "`k` never stepped up to the other lane row; last screen:\n{}",
        tui.screen()
    );
    tui.send(b"l");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Queue bulk · parallelism set to 32")),
        "`l` at the ceiling never flashed the width the lane already held; last screen:\n{}",
        tui.screen()
    );
    assert!(
        lane_numbers(&tui.screen())
            .iter()
            .any(|(lane, parallelism, ..)| lane == "bulk" && parallelism == "32"),
        "the lane climbed past its ceiling; last screen:\n{}",
        tui.screen()
    );

    // Back down to `heavy`, widen it — twice, since the `-` arm above left it **paused**, so
    // the first `l` releases it and the second takes it past the default — and read the number
    // off the **member service's own info view**: one lane, two surfaces, no disagreement. A
    // width of `2` rather than `1` is deliberate, so a surface that had fallen back to the
    // default lane of one could not agree by accident.
    tui.send(b"j");
    tui.send(b"l");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Queue heavy · parallelism set to 1")),
        "`l` never released the paused lane; last screen:\n{}",
        tui.screen()
    );
    tui.send(b"l");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Queue heavy · parallelism set to 2")),
        "`l` never widened the lane past the default; last screen:\n{}",
        tui.screen()
    );
    tui.send(b"g");
    tui.send(b"i");
    assert!(
        tui.wait_until(BUDGET, |s| s.lines().any(
            |l| l.contains("Queue") && l.contains("heavy (normal) · parallelism 2")
        )),
        "the member's info view never agreed with the lane row; last screen:\n{}",
        tui.screen()
    );

    tui.send(b"i");
    tui.send(b"q");
    let client = tui.wait_exit(BUDGET);
    assert_eq!(
        client.status.code(),
        Some(0),
        "the client detaches with exit 0"
    );

    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly (exit 0); stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A queue-blocked run's `▷ Queued` state on a real screen: two services on one `heavy :: queue`
/// lane, one pinned inside a slow run, the other forced to run behind it.
///
/// The blocked row must read `▷ Queued <elapsed>` with the **small** 🔹 (nothing of its run is
/// executing) and a **blank** `Next Run` — asserted as a *change* from the `59m` countdown it
/// carried a moment earlier, so the blank is the wait's doing and not a cell that was empty all
/// along — while the lane-holder reads `🔷 … ▶ Busy`. The dwell is then watched past `Queued 3s`,
/// so the wait is a measured stretch rather than a sub-second artefact.
///
/// The payoff is the acquire: the instant the lane frees, the row must read `▶ Busy` with an
/// elapsed in the low seconds. A run clock that continued through the wait — the bug this state
/// exists to kill — would read the whole six-second block instead, so the accepted band
/// (`0s`/`1s`/`2s`) is wide enough to absorb the badge's ~1 s render lag and still fail a
/// regression by a factor of three.
#[test]
fn top_shows_a_queue_blocked_run_as_queued_then_re_anchors_busy_on_acquire() {
    let dir = dir_with_config(
        r#"import "core"; import "core:interval"

heavy :: queue

holder :: service(interval) {
  every 1h

  queue heavy

  on_run(run: core.Run) {
    $ sleep 6
  }
}

waiter :: service(interval) {
  every 1h

  queue heavy

  on_run(run: core.Run) {
    $ sleep 4
  }
}
"#,
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    // Both are armed and parked with an hour to go, so `waiter` carries a live countdown — the
    // cell whose disappearance under the wait is asserted below. Read out of its own grid
    // column, so the neighbouring `Last Activity` age can never stand in for it.
    assert!(
        tui.wait_until(BUDGET, |_| tui
            .column_cell("Next Run", "waiter")
            .is_some_and(|c| c.starts_with("59m"))),
        "the waiter row never rendered its armed countdown; last screen:\n{}",
        tui.screen()
    );

    // Force a run of `holder` (the boot cursor is on the first row): it takes the lane and holds it
    // for six seconds.
    tui.send(b"t");
    assert!(
        tui.wait_until(BUDGET, |s| s.lines().any(|l| l.contains("holder")
            && l.contains("🔷")
            && l.contains("▶ Busy"))),
        "the holder row never went 🔷 ▶ Busy; last screen:\n{}",
        tui.screen()
    );

    // …then force a run of `waiter` behind it. Its run is due but cannot start: `▷ Queued`, the
    // small 🔹 (nothing is executing), and the countdown it had a moment ago is gone.
    tui.send(b"j");
    tui.send(b"t");
    assert!(
        tui.wait_until(BUDGET, |s| s.lines().any(|l| l.contains("waiter")
            && l.contains("🔹")
            && l.contains("▷ Queued"))
            && tui.column_cell("Next Run", "waiter").as_deref() == Some("")),
        "the waiter row never rendered `▷ Queued` with a small 🔹 and a blanked countdown; \
         last screen:\n{}",
        tui.screen()
    );
    // Not a sub-second flicker: the dwell really climbs while the lane is held, and it is the
    // *wait's* clock — the holder is still inside its own run.
    assert!(
        tui.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("waiter") && l.contains("▷ Queued 3s"))
            && s.lines()
                .any(|l| l.contains("holder") && l.contains("▶ Busy"))),
        "the waiter row never dwelled a measurable `▷ Queued 3s` behind the holder; last \
         screen:\n{}",
        tui.screen()
    );
    // The `Queues` section, in the same frame and on the same live board: the lane's capacity of
    // one is **held** and the wait behind it is **one pip**, both inside the same `Capacity` cell —
    // the picture the row's prose has always spelled in words. This is the only place a real
    // daemon puts a waiter on a lane, so it is the only place the pip can be observed rather
    // than composed. Read out of the header's own `Capacity` column, so the observation is of the
    // *cell*, not of a line's tail.
    assert!(
        tui.wait_until(BUDGET, |s| queue_header_line(s).is_some_and(|h| lane_line(
            s, "heavy"
        )
        .is_some_and(|l| queue_cell(
            &h,
            &l,
            "Capacity",
            queue_col_cells(&h, "Capacity")
        ) == "▮ ╎ ∙"))
            && lane_numbers(s).contains(&(
                "heavy".to_string(),
                "1".to_string(),
                "1".to_string(),
                "1".to_string(),
            ))),
        "the lane row never drew its held cell and its waiting pip; last line {:?}; \
         screen:\n{}",
        lane_line(&tui.screen(), "heavy"),
        tui.screen()
    );
    // The cursor is on `waiter`, so the contextual footer is its own: once the `Running waiter`
    // ack flash expires off the hint row, `[t]` must read **dim** (its turn is already
    // pending, and a second press was the inert keystroke this whole card is about) while
    // `[x]` — the key that abandons the wait — stays live. The cell is still printed, so the
    // claim rides its weight, not its presence. Asserted while the row is still `▷ Queued`,
    // so the muting is the wait's doing.
    assert!(
        tui.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("waiter") && l.contains("▷ Queued"))
            && s.contains("x stop")
            && s.contains("t run now")
            && footer_key_is_live(&tui, "t run now") == Some(false)
            && footer_key_is_live(&tui, "x stop") == Some(true)),
        "the queued forge row's footer never muted `[t]` while keeping `[x]` live; last \
         screen:\n{}",
        tui.screen()
    );

    // The holder finishes and `waiter` takes the lane: the run clock re-anchors at the acquire.
    // A clock continued through the wait would read `Busy 6s`+ in this same frame.
    assert!(
        tui.wait_until(BUDGET, |s| s.lines().any(|l| l.contains("waiter")
            && ["▶ Busy 0s", "▶ Busy 1s", "▶ Busy 2s"]
                .iter()
                .any(|b| l.contains(b)))),
        "the waiter row never re-anchored to a freshly-started `▶ Busy`; last screen:\n{}",
        tui.screen()
    );
    // …and the pip goes with the wait — the lane stays held by the service that took it, the
    // prose still says so, and every column after the fields is exactly where it was while the
    // pip was drawn. The **door** goes with the pip: a fence with nobody behind it would be the
    // fitted field's own way of leaving a waiter on screen after it left the queue.
    assert!(
        tui.wait_until(BUDGET, |s| lane_line(s, "heavy")
            .is_some_and(|l| l.contains('▮')
                && !l.contains('∙')
                && !l.contains('╎'))
            && lane_numbers(s).contains(&(
                "heavy".to_string(),
                "1".to_string(),
                "1".to_string(),
                "0".to_string(),
            ))),
        "the lane row kept its pip after the wait ended; last line {:?}; screen:\n{}",
        lane_line(&tui.screen(), "heavy"),
        tui.screen()
    );
    // …and once its own run finishes the same cell comes back to life, in the same place: the
    // footer's strings never moved, only `[t]`'s weight did. This is the leg that keeps the
    // dim assertion above honest — the probe can read `true`, on this very cell.
    assert!(
        tui.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("waiter") && l.contains("Idle"))
            && footer_key_is_live(&tui, "t run now") == Some(true)),
        "the waiter row's `[t]` never came back live once it settled Idle; last screen:\n{}",
        tui.screen()
    );

    tui.send(b"q");
    let client = tui.wait_exit(BUDGET);
    assert_eq!(client.status.code(), Some(0), "the client detaches cleanly");

    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly (exit 0); stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A lane-mate **stopped mid-run** still holds its slot until the run settles (ADR-0025,
/// 2026-10-08 amendment). Here `worker`'s run blocks on a `RELEASE` sentinel, so `x` opens a
/// real drain window: the row reads `Stopping` while the run still holds `heavy`'s one slot,
/// and the lane must read `Held` 1 in that same frame — not the 0 a badge-only census gives.
/// Once `RELEASE` lets the run finish, the row settles `Stopped` and the lane reads 0.
#[test]
fn top_counts_a_lane_mate_stopped_mid_run_as_held_until_its_run_settles() {
    let dir = dir_with_config(
        r#"import "core"; import "core:interval"

heavy :: queue

worker :: service(interval) {
  every 1h

  queue heavy

  on_run(run: core.Run) {
    $ until [ -f RELEASE ]; do sleep 0.05; done
  }
}
"#,
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    let lane = |held: &str| {
        (
            "heavy".to_string(),
            "1".to_string(),
            held.to_string(),
            "0".to_string(),
        )
    };
    let row = |s: &str, badge: &str| s.lines().any(|l| l.contains("worker") && l.contains(badge));

    // Force a run (the flat board boots with the cursor on the one service): it takes the lane.
    tui.send(b"t");
    assert!(
        tui.wait_until(BUDGET, |s| row(s, "▶ Busy")
            && lane_numbers(s).contains(&lane("1"))),
        "worker never went ▶ Busy holding the lane; last screen:\n{}",
        tui.screen()
    );

    // Stop it mid-run: the run keeps the slot through the drain, so the `Stopping` row and a
    // held lane share one frame.
    tui.send(b"x");
    assert!(
        tui.wait_until(BUDGET, |s| row(s, "Stopping")
            && lane_numbers(s).contains(&lane("1"))),
        "the lane never read Held 1 while worker drained its run under Stopping; lanes {:?}; \
         screen:\n{}",
        lane_numbers(&tui.screen()),
        tui.screen()
    );

    // The run settles: the slot is free the moment the card reads `Stopped`.
    std::fs::write(dir.path().join("RELEASE"), b"").expect("create RELEASE sentinel");
    assert!(
        tui.wait_until(BUDGET, |s| row(s, "Stopped")
            && lane_numbers(s).contains(&lane("0"))),
        "the lane never read Held 0 once worker's run settled; lanes {:?}; screen:\n{}",
        lane_numbers(&tui.screen()),
        tui.screen()
    );

    detach_and_drain(tui, daemon);
}

/// A **claim-bearing** poller's whole pre-run window on a real screen — the leg the sibling
/// above cannot reach, because every other lane test drives keyless triggers.
///
/// A claim-bearing beat takes its lane *before* it polls (so a waiter never holds a claimed
/// item it cannot start), which is a level above the `QueuedRunner` the keyless path parks in;
/// that acquire used to announce nothing but a scrollback line, so a plugin poller
/// waiting behind a lane-mate read `● Idle` with a blank `Next Run` on every surface — the
/// dashboard, `afkd status`, and a `daemon.log` that had never once written a `queued` line.
/// The window *after* the lane read the same way: identity resolve, stale-claim reap, poll and
/// claim, tens of seconds of network under a badge saying the service was resting.
///
/// Driven by the poller plugin over an **empty inbox**, each poll deliberately slowed by
/// [`CHECK_DELAY`]. The empty poll is the leg with no closing `run_started` at all, so a card
/// stranded in `Queued` — or now in `Checking` — forever is what a missing close looks like;
/// the slow route is what makes the check's dwell observable rather than a sub-frame blink.
/// The row must read `▷ Queued` with the small 🔹 and a blanked `Next Run` behind a keyless
/// holder, `afkd status` must name the lane (`queued … [queue heavy]`), then — once the lane
/// frees — `◎ Checking` with a dwell that visibly advances, and finally a plain `● Idle` with
/// a **live** `Next Run`, the reappearing countdown being the only announcement the close
/// gets.
///
/// The tail then re-enters the window with a second `[t]` and takes the whole teardown
/// **inside** it — the stop-during-the-window leg: `afkd status` is read daemon-side between
/// the client's `q` and the `SIGINT`, so the stop demonstrably lands while the beat is still
/// parked in the plugin's poll rather than merely near it, and the drain must still exit `0`
/// having logged no run that did not run.
#[test]
fn top_shows_a_poller_beats_lane_wait_as_queued_then_checking_then_a_live_countdown() {
    // An empty inbox: the poll after the acquire claims nothing, so no run ever starts. Each
    // poll answers only after `CHECK_DELAY` — what a real tracker poll costs on a busy board —
    // which is long enough for the check to be watched, and comfortably inside both the
    // holder's ten-second hold and the per-wait `BUDGET`.
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = dir_with_config("\n");
    plant_poller_plugin(dir.path(), CHECK_DELAY);
    let inbox = dir.path().join("inbox");
    std::fs::create_dir_all(&inbox).expect("mk the empty inbox");
    std::fs::write(
        daemon_afkd(dir.path()),
        format!(
            r#"import "core"; import "core:interval"

import "@local/inbox"

heavy :: queue

holder :: service(interval) {{
  every 1h

  queue heavy

  on_run(run: core.Run) {{
    $ sleep 10
  }}
}}

waiter :: service(inbox) {{
  dir           "{inbox}"
  poll_interval 30s

  work_dir "{root}"
  queue    heavy

  on_run(run: core.Run, item: inbox.Item) {{
    $ true
  }}
}}
"#,
            root = dir.path().display(),
            inbox = inbox.display(),
        ),
    )
    .expect("write the queued-poller config");

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    // The poller's countdown to its next *check*, read out of its own grid column — the cell
    // whose disappearance under the wait, and whose return after it, are both asserted below.
    assert!(
        tui.wait_until(BUDGET, |_| tui
            .column_cell("Next Run", "waiter")
            .is_some_and(|c| c.ends_with('s'))),
        "the waiter row never rendered its poll countdown; last screen:\n{}",
        tui.screen()
    );

    // Force a run of `holder` (the boot cursor is on the first row): it takes the lane and holds
    // it for ten seconds — long enough to watch the dwell climb *and* shell out to `afkd
    // status` inside the same window.
    tui.send(b"t");
    assert!(
        tui.wait_until(BUDGET, |s| s.lines().any(|l| l.contains("holder")
            && l.contains("🔷")
            && l.contains("▶ Busy"))),
        "the holder row never went 🔷 ▶ Busy; last screen:\n{}",
        tui.screen()
    );

    // …then force a run of `waiter` behind it. Its beat parks at the lane's door before it has
    // asked its plugin anything at all: `▷ Queued`, the small 🔹 (nothing is executing), and
    // the countdown it carried a moment ago gone.
    tui.send(b"j");
    tui.send(b"t");
    assert!(
        tui.wait_until(BUDGET, |s| s.lines().any(|l| l.contains("waiter")
            && l.contains("🔹")
            && l.contains("▷ Queued"))
            && tui.column_cell("Next Run", "waiter").as_deref() == Some("")),
        "the waiter row never rendered `▷ Queued` with a small 🔹 and a blanked countdown; \
         last screen:\n{}",
        tui.screen()
    );
    // Not a sub-second flicker: the dwell really climbs while the holder is still inside its
    // own run.
    assert!(
        tui.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("waiter") && l.contains("▷ Queued 3s"))
            && s.lines()
                .any(|l| l.contains("holder") && l.contains("▶ Busy"))),
        "the waiter row never dwelled a measurable `▷ Queued 3s` behind the holder; last \
         screen:\n{}",
        tui.screen()
    );

    // The second surface, over the same live wait: `afkd status` is where the *lane* is
    // named (the list row does not render it), which is the whole of "waiting on what".
    let status = run_subcommand(dir.path(), "status");
    let text = String::from_utf8_lossy(&status.stdout).to_string();
    let line = text
        .lines()
        .find(|l| l.contains("waiter"))
        .unwrap_or_else(|| panic!("no waiter line in `afkd status`:\n{text}"));
    assert!(line.contains("queued"), "{line:?}");
    assert!(line.contains("[queue heavy]"), "{line:?}");

    // The holder finishes and the lane frees — and the row hands straight over to the window
    // the beat spends *asking* its board, still with the small 🔹 and still with no countdown:
    // nothing has been claimed, so nothing is running.
    assert!(
        tui.wait_until(BUDGET, |s| s.lines().any(|l| l.contains("waiter")
            && l.contains("🔹")
            && l.contains("◎ Checking"))
            && tui.column_cell("Next Run", "waiter").as_deref() == Some("")),
        "the waiter row never rendered `◎ Checking` with a small 🔹 and a blanked countdown \
         once the lane freed; last screen:\n{}",
        tui.screen()
    );
    // …and it is not a sub-second flicker either: the dwell climbs while the beat is parked
    // inside the slow poll.
    assert!(
        tui.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("waiter") && l.contains("◎ Checking 2s"))),
        "the waiter row never dwelled a measurable `◎ Checking 2s`; last screen:\n{}",
        tui.screen()
    );

    // The poll claims nothing from the empty inbox — so nothing but the check's own close can
    // take this row out of `◎ Checking`, and the fresh countdown is the operator's only tell
    // that the turn came and went.
    assert!(
        tui.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("waiter") && l.contains("● Idle"))
            && tui
                .column_cell("Next Run", "waiter")
                .is_some_and(|c| c.ends_with('s'))),
        "the waiter row never returned to a plain idle row with a live countdown; last \
         screen:\n{}",
        tui.screen()
    );

    // The stop-during-the-window leg. The cursor is still on `waiter`, so a bare `t` reruns
    // it; the lane is free now (`holder` is an `every 1h` interval whose one forced run never
    // repeats), so this beat takes it silently and goes straight into the slow poll.
    tui.send(b"t");
    assert!(
        tui.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("waiter") && l.contains("◎ Checking"))),
        "the second forced run never re-entered the check window; last screen:\n{}",
        tui.screen()
    );

    tui.send(b"q");
    let client = tui.wait_exit(BUDGET);
    assert_eq!(client.status.code(), Some(0), "the client detaches cleanly");

    // Read daemon-side, immediately before the signal: the window is demonstrably still open
    // when the stop lands, so the drain below is a stop *during* a check and not one that
    // arrived after it quietly closed. (The post-quit `tui.screen()` is no witness — the
    // client restores the terminal on its way out.)
    let status = run_subcommand(dir.path(), "status");
    let text = String::from_utf8_lossy(&status.stdout).to_string();
    let line = text
        .lines()
        .find(|l| l.contains("waiter"))
        .unwrap_or_else(|| panic!("no waiter line in `afkd status`:\n{text}"));
    assert!(
        line.contains("checking"),
        "the check window closed before the stop could land in it: {line:?}"
    );

    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly (exit 0); stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // A cut check claimed nothing, so it may leave no run behind at all: `waiter` declares no
    // `on_start`/`on_stop`, so emptiness — not a count — is the shape of "logged no run that did
    // not run".
    assert!(
        run_logs(dir.path(), "waiter").is_empty(),
        "a stop during the check logged a run that never ran: {:?}",
        run_logs(dir.path(), "waiter")
    );

    // The third surface, read post-drain: one `queued` line for the one wait, naming the lane.
    // `grep -c queued` over a daemon's live logs returned 0 on a host where six services share
    // two lanes — this is that count. Exactly one: the second check window's lane was free, so
    // it added none — and neither window may surface as a failure.
    let log = std::fs::read_to_string(daemon_log(dir.path())).expect("the daemon log exists");
    assert_eq!(
        log.lines()
            .filter(|l| l.contains("service waiter: queued (heavy)"))
            .count(),
        1,
        "the transcript did not record the poller beat's one wait:\n{log}"
    );
    assert!(
        !log.contains("service waiter: crashed") && !log.contains("service waiter: error"),
        "a cut poll surfaced as a failure:\n{log}"
    );
}

/// The **claiming** leg of the same window, on an **unqueued** poller: `◎ Checking → ▶ Busy`,
/// with no lane anywhere in it — and the check it observes is the one the poller takes **on
/// arming**, with no `poll_interval` in front of it.
///
/// Three things are proven here that the lane test above cannot. That the check reporting is
/// **additive**: this service names no `queue`, so its beat takes no lane and announces none
/// (`acquire_notifying` is silent on a free lane) — yet the window is bracketed exactly as it
/// is behind a contended one, and `▷ Queued` must never appear on the row at any point. That a
/// freshly armed poller **checks at once**: nobody presses `[t]` here and the configured
/// `poll_interval` is 30 s, yet the row is inside its check window seconds after the daemon
/// booted, on a state the daemon actually observed. And that the badge is honest about what
/// follows — the claim lands, and only then does the row take `▶ Busy` and its run clock,
/// which starts at the run and not at the check.
///
/// The poller plugin holds one item in its inbox behind a deliberately slow poll, so the beat
/// really claims a unit and really runs.
#[test]
fn top_shows_an_unqueued_pollers_check_before_the_run_it_starts() {
    // One item in the inbox, which never drains: every poll hands it over, so the claim is
    // won and the run proceeds.
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = dir_with_config("\n");
    plant_poller_plugin(dir.path(), CHECK_DELAY);
    let inbox = dir.path().join("inbox");
    std::fs::create_dir_all(&inbox).expect("mk the inbox");
    std::fs::write(
        inbox.join("ENG-417.md"),
        "Ship the release notes — 東京 edition.\n",
    )
    .expect("an item");
    write_tree(
        dir.path(),
        "",
        &[(
            "board",
            &format!(
                r#"import "@local/inbox"; import "core"

triage :: service(inbox) {{
  dir           "{inbox}"
  poll_interval 30s

  work_dir "{root}"

  on_run(run: core.Run, item: inbox.Item) {{
    $ sleep 4
  }}
}}
"#,
                root = dir.path().display(),
                inbox = inbox.display(),
            ),
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    // A lane is never mentioned on this row. Watched over **every** frame the waits below
    // sample rather than only at their ends — a *sustained* `▷ Queued` is what a check
    // mis-wired to announce a wait it never took would look like — and pinned durably at
    // teardown against the transcript, which records every wait whatever its length.
    let saw_queued = std::sync::atomic::AtomicBool::new(false);
    let watch = |s: &str| {
        if s.lines()
            .any(|l| l.contains("triage") && l.contains("▷ Queued"))
        {
            saw_queued.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    };

    // The inbox never drains, so every beat claims and the row cycles
    // `◎ Checking` (CHECK_DELAY) → `▶ Busy` (the run) → `◎ Checking` on a ~10 s period: a
    // single-frame needle like the dwell below comes round once per cycle, so it needs more
    // headroom than the one-shot [`BUDGET`] a settled row would give it.
    const CYCLE_BUDGET: Duration = Duration::from_secs(30);

    // Nobody presses `[t]` and the `poll_interval` is 30 s: the row is nonetheless inside its
    // check window, small 🔹 (nothing is executing yet) and the countdown blanked — the check
    // the poller took the moment it armed. Waited on the `2s` dwell so it is a measurable
    // window and not a sub-frame blink.
    assert!(
        tui.wait_until(CYCLE_BUDGET, |s| {
            watch(s);
            s.lines()
                .any(|l| l.contains("triage") && l.contains("🔹") && l.contains("◎ Checking 2s"))
                && tui.column_cell("Next Run", "triage").as_deref() == Some("")
        }),
        "the freshly armed poller never dwelled in `◎ Checking` without being run; last \
         screen:\n{}",
        tui.screen()
    );

    // …and the claim lands: the row takes `▶ Busy` and the large 🔷.
    let first_busy = std::sync::Mutex::new(String::new());
    assert!(
        tui.wait_until(BUDGET, |s| {
            watch(s);
            match s
                .lines()
                .find(|l| l.contains("triage") && l.contains("🔷") && l.contains("▶ Busy"))
            {
                Some(line) => {
                    *first_busy.lock().unwrap() = line.to_string();
                    true
                }
                None => false,
            }
        }),
        "the claimed unit never took the row to `▶ Busy`; last screen:\n{}",
        tui.screen()
    );
    assert!(
        !saw_queued.load(std::sync::atomic::Ordering::SeqCst),
        "an unqueued poller announced a lane wait; last screen:\n{}",
        tui.screen()
    );
    // `Busy`'s elapsed is body time. The check that preceded this run took `CHECK_DELAY`, so
    // a run clock anchored at the check would open at ~6s instead of at zero — pinned as the
    // absence of any such composite on the very frame the run first appeared.
    let busy_line = first_busy.lock().unwrap().clone();
    for leaked in ["▶ Busy 4", "▶ Busy 5", "▶ Busy 6", "▶ Busy 7", "▶ Busy 1m"] {
        assert!(
            !busy_line.contains(leaked),
            "the check's seconds leaked into the run clock ({leaked:?}): {busy_line:?}"
        );
    }

    tui.send(b"q");
    let client = tui.wait_exit(BUDGET);
    assert_eq!(client.status.code(), Some(0), "the client detaches cleanly");

    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly (exit 0); stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // The durable half of the same claim: the transcript writes a line for every lane wait,
    // however brief, and this service took no lane at all — so there is none to find.
    let log = std::fs::read_to_string(daemon_log(dir.path())).expect("the daemon log exists");
    assert!(
        !log.contains("service board.triage: queued"),
        "an unqueued poller recorded a lane wait:\n{log}"
    );
}

/// The list `Last Activity` column's last-**run**-output age end-to-end (ADR-0030 as amended): the age since a service last emitted output *from a run*, live over the
/// wire — **blank** before it has ever run, **refreshing** on a run's output, and **ticking**
/// between emissions. A `service(manual)` `svc` (never runs on its own, so its `Next` cell is blank and
/// — while `Idle` — no `▶ Busy {elapsed}` badge shows either, leaving the age the *only*
/// duration token on the row) has an `on_run` that **echoes output**.
///
/// A forced run (`t`) then echoes a fresh line, so both sides stamp and the age reads `now` (a
/// sub-second age reads `now`, never the meaningless `0s`); it then **ticks up** off the client
/// heartbeat as the svc sits quiet (`now → 1s → 2s …`) until a second run drops it back to
/// `now`. Observing blank → `now` → the climb → the reset proves the age is a live run signal
/// folded at the real wire chokepoint, not a frozen value.
#[test]
fn top_activity_shows_a_live_age_that_ticks_and_refreshes() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "core"; import "core:manual"
svc :: service(manual) {
  on_run(run: core.Run) {
    $ echo ALIVE''MARK
  }
}
"#,
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    // The Last Activity header renders, and the never-run `manual` svc settles `Idle`.
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Last Activity")
            && s.lines().any(|l| l.contains("svc") && l.contains("Idle"))),
        "the svc row never settled Idle under a Last Activity column; last screen:\n{}",
        tui.screen()
    );
    // Never run ⇒ blank, and it *stays* blank: arming and the boot lifecycle's narration do not
    // count. Held across several client heartbeats — an unblanked cell would tick up through
    // `now`/`Ns` within one of them. Asserted as "the `Last Activity` **cell** is non-empty",
    // read out of its own grid column, so the claim is exactly what it says (a bare age carries
    // no keyword left to scrape for). `wait_until` returning false means the age never appeared.
    let shows_an_age = |_: &str| {
        tui.column_cell("Last Activity", "svc")
            .is_some_and(|cell| !cell.is_empty())
    };
    assert!(
        !tui.wait_until(Duration::from_secs(3), shows_an_age),
        "a never-run svc must read blank, not an age off its arming/boot narration; last \
         screen:\n{}",
        tui.screen()
    );

    // Force a run of it (`t` on the selected member): the `on_run` echoes a line from inside the run,
    // so both the daemon's sinks and the client's folds stamp the anchor — the cell fills with
    // the freshest possible reading, `now`.
    tui.send(b"t");
    assert!(
        tui.wait_until(BUDGET, shows_an_age),
        "the svc row's Liveness never filled after the run's output; last screen:\n{}",
        tui.screen()
    );

    // The age then ticks up off the heartbeat while the svc sits quiet — a `manual` service never
    // runs on its own, so it climbs monotonically from the run's last output. Catch it at `3s`, a
    // clear non-zero band that only the tick can produce.
    assert!(
        tui.wait_until(BUDGET, |_| tui
            .column_cell("Last Activity", "svc")
            .as_deref()
            == Some("3s")),
        "the svc row's Liveness age never ticked up to a live non-zero age; last screen:\n{}",
        tui.screen()
    );

    // A second forced run echoes again — the age drops back to `now` (a sub-second reset only a
    // real emission can produce, since the quiet climb is monotonic upward).
    tui.send(b"t");
    assert!(
        tui.wait_until(BUDGET, |_| tui
            .column_cell("Last Activity", "svc")
            .as_deref()
            == Some("now")),
        "the svc row's Liveness age never refreshed back to `now` after the run's output; last \
         screen:\n{}",
        tui.screen()
    );

    tui.send(b"q");
    let client = tui.wait_exit(BUDGET);
    assert_eq!(
        client.status.code(),
        Some(0),
        "the client detaches with exit 0"
    );

    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly (exit 0); stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The `Last Activity` boot seed end-to-end: the column answers "when
/// did this service last actually run", and that answer **survives a daemon restart**, because
/// the durable per-run files on disk already hold it (ADR-0068 decision 5 — the daemon keeps no
/// ring). A `service(manual)` `svc` with no sandbox and no `on_start` — the `afkd::update` shape from
/// the report — runs once under daemon #1, which is the only thing that ever emits in its name.
/// The daemon is then drained and a **second** one started over the same `HOME`: nothing has
/// emitted since *its* boot, so before this change the snapshot crossed `last_activity_ms: None`
/// and the cell rendered permanently blank. It must now read the age of that run's own last
/// write, and that age must be visibly older than the fresh daemon's boot (the gap slept below),
/// so a restart can never collapse the column onto the restart instant.
#[test]
fn top_last_activity_survives_a_daemon_restart() {
    /// The seconds a bare `Last Activity` cell names — `27s`, `1m 30s`, `1h 4m` — summed over
    /// its unit tokens, or `None` for a blank cell or the `now` reading (neither is a duration).
    /// The cell is read out of its own grid column, so what arrives here is only ever the age.
    fn age_secs(cell: &str) -> Option<u64> {
        let mut total = 0u64;
        for token in cell.split_whitespace() {
            let (digits, unit) = token.split_at(token.len() - 1);
            let n: u64 = digits.parse().ok()?;
            total += n * match unit {
                "s" => 1,
                "m" => 60,
                "h" => 3600,
                "d" => 86_400,
                _ => return None,
            };
        }
        (total > 0).then_some(total)
    }

    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "core"; import "core:manual"
svc :: service(manual) {
  on_run(run: core.Run) {
    $ echo ALIVE''MARK
  }
}
"#,
        )],
    );

    // --- Daemon #1: run once, so the run dir on disk is the only record of any activity. ---
    let first = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the first daemon never bound its control socket"
    );
    let tui = attach_and_wait_for_board(dir.path());
    assert!(
        tui.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("svc") && l.contains("Idle"))),
        "the svc row never settled Idle under the first daemon; last screen:\n{}",
        tui.screen()
    );
    tui.send(b"t");
    assert!(
        tui.wait_until(BUDGET, |_| tui
            .column_cell("Last Activity", "svc")
            .as_deref()
            == Some("now")),
        "the run's output never stamped the age under the first daemon; last screen:\n{}",
        tui.screen()
    );
    tui.send(b"q");
    let client = tui.wait_exit(BUDGET);
    assert_eq!(client.status.code(), Some(0), "the client detaches cleanly");

    // Let the run age past the restart's own boot age, so the two are told apart on sight: the
    // seed must read *this* gap, not the ~0 the restart instant would give.
    const GAP: Duration = Duration::from_secs(4);
    std::thread::sleep(GAP);

    signal_child(&first, libc::SIGINT);
    let out = wait_or_kill(first, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the first daemon drains cleanly (exit 0); stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // --- Daemon #2: same HOME, same run dirs, nothing emitted in svc's name since its boot. ---
    let second = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the restarted daemon never bound its control socket"
    );
    let tui = attach_and_wait_for_board(dir.path());
    // The seeded cell carries a *duration*, not `now` and not blank — read off its own column,
    // since a bare age has no keyword left to scrape a trimmed line for.
    assert!(
        tui.wait_until(BUDGET, |_| tui
            .column_cell("Last Activity", "svc")
            .is_some_and(|cell| age_secs(&cell).is_some())),
        "after the restart the svc row is blank — the run on disk was not read back; last \
         screen:\n{}",
        tui.screen()
    );
    let cell = tui
        .column_cell("Last Activity", "svc")
        .expect("the aged svc row");
    let secs = age_secs(&cell).unwrap_or_else(|| panic!("a bare age on the svc row: {cell:?}"));
    assert!(
        secs >= GAP.as_secs() - 1,
        "the seeded age is the run's own ({}s+ after the gap), not the daemon's boot age; \
         cell: {cell:?}",
        GAP.as_secs() - 1,
    );

    tui.send(b"q");
    let client = tui.wait_exit(BUDGET);
    assert_eq!(client.status.code(), Some(0), "the client detaches cleanly");
    signal_child(&second, libc::SIGINT);
    let out = wait_or_kill(second, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the restarted daemon drains cleanly (exit 0); stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The on-attach backfill end-to-end (ADR-0068/ADR-0063): a `afkd top` client
/// seeds each service's run tree and log from its **latest persisted run on disk** when it
/// attaches — so a run that completed while a client was *not* watching is still shown, and a
/// closed-and-reopened `afkd top` is not blank. A `service(manual)` `svc` runs once via
/// `t` (its `on_run` echoes `COLDOUT` then fails, so the run writes both `trace.jsonl` and
/// `run.log`). The **running client detaches**, the run is now history on disk. A **fresh**
/// client then attaches cold — it never saw the run live — yet `o` opens the combined run
/// view (ADR-0071) with **both** panes seeded from disk at once: the tree pane shows the
/// `echo COLD''OUT` leaf (the trace backfilled) and the log pane shows `COLDOUT` (the run.log
/// backfilled). The two markers are distinct by the shell quote-concat trick (`COLD''OUT` in
/// the command *label*, `COLDOUT` in the *output*), so the tree assertion and the log assertion
/// cannot be satisfied by the same source.
#[test]
fn top_cold_reopen_seeds_the_latest_run_from_disk() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "core"; import "core:manual"
svc :: service(manual) {
  on_run(run: core.Run) {
    $ echo COLD''OUT; false
  }
}
"#,
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    // A first client forces a run of the `manual` service once, then detaches — the run completes
    // and its trace.jsonl + run.log land on disk, with no client left watching.
    let running = attach_and_wait_for_board(dir.path());
    assert!(
        running.wait_until(BUDGET, |s| s.contains("svc") && s.contains("Idle")),
        "the svc row never armed Idle; last screen:\n{}",
        running.screen()
    );
    running.send(b"t");
    // Wait until the run has fully landed on disk: its run.log carries the output marker.
    // The packaged service writes under its `pkg.name` identity (lang-v2 §3.6).
    let runs = runs_root(dir.path()).join("grp.svc");
    let run_log_has_mark = || {
        std::fs::read_dir(&runs)
            .into_iter()
            .flatten()
            .flatten()
            .any(|entry| {
                std::fs::read_to_string(entry.path().join("run.log"))
                    .map(|body| body.contains("COLDOUT"))
                    .unwrap_or(false)
            })
    };
    let deadline = std::time::Instant::now() + BUDGET;
    while std::time::Instant::now() < deadline && !run_log_has_mark() {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        run_log_has_mark(),
        "the run never persisted its run.log under {}",
        runs.display()
    );
    // Detach the running client (exit 0); the daemon keeps running, the run is now history.
    running.send(b"q");
    assert_eq!(
        running.wait_exit(BUDGET).status.code(),
        Some(0),
        "the running client detaches with exit 0"
    );

    // Bug A repro: plant an **abandoned** newest run dir — a fresh dir with a 0-byte run.log and
    // NO trace.jsonl, minted (as a rapid/aborted forced run leaves behind) and stamped the
    // newest mtime. On unpatched code the log anchored on the newest dir by mtime, so it read
    // this empty dir → the COLDOUT tail below came up empty. The fix anchors the log on the
    // newest *trace-bearing* run (the same real-run list the tree folds), which skips this dir.
    // The daemon is idle (svc is `manual`, no client watching), so it writes no further svc run dir
    // and the plant stays newest. Only plant after the running client has detached so nothing else
    // touches the runs dir.
    let abandoned = runs.join("260718-235959-m");
    std::fs::create_dir_all(&abandoned).expect("mkdir abandoned run dir");
    std::fs::write(abandoned.join("run.log"), b"").expect("0-byte run.log, no trace.jsonl");
    std::fs::File::open(&abandoned)
        .expect("open abandoned dir")
        .set_modified(std::time::SystemTime::now() + Duration::from_secs(3600))
        .expect("stamp the abandoned dir newest");

    // A fresh client attaches **cold** — it never saw the run live. Its run view seeds from
    // the persisted run.log + trace.jsonl: `o` renders the `COLD''OUT` output, `Tab` the leaf.
    let cold = attach_and_wait_for_board(dir.path());
    assert!(
        cold.wait_until(BUDGET, |s| s.contains("svc")),
        "the cold client never rendered the svc row; last screen:\n{}",
        cold.screen()
    );
    cold.send(b"o");
    // The run view (ADR-0071) seeds BOTH panes from disk, one shown at a time (ADR-0076): the
    // **log** it lands on from the persisted `run.log` (the `COLDOUT` *output*), and the
    // **tree** a `Tab` away from the persisted `trace.jsonl` (the `echo COLD''OUT` leaf
    // *label*). The markers are distinct by the quote-concat trick, so the two assertions
    // cannot be satisfied by the same source, and the log's presence proves the anchor skipped
    // the abandoned empty dir for the real trace-bearing run.
    assert!(
        cold.wait_until(BUDGET, |s| s.contains("Log ·") && s.contains("COLDOUT")),
        "the cold-attach log pane never seeded from the persisted run.log; last screen:\n{}",
        cold.screen()
    );
    cold.send(b"\t");
    assert!(
        cold.wait_until(BUDGET, |s| s.contains("Tree") && s.contains("echo COLD")),
        "the cold-attach tree pane never seeded the persisted leaf; last screen:\n{}",
        cold.screen()
    );

    detach_and_drain(cold, daemon);
}

/// The **multi-run** on-attach backfill end-to-end (ADR-0068 2026-07-16 amendment): a service's
/// `on_start` lifecycle and each run persist in **separate** run dirs, so the tree backfill must
/// union the generation's run dirs — not just the latest — or a reconnecting client loses the
/// `on_start` subtree. A **cold** client that never watched either run attaches and drills into
/// the tree with `o`: it must show **both** the `test -d .config` guard (the `on_start` run the
/// old latest-dir-only backfill dropped on every restart) **and** the `echo RUNLEAF…` cmd leaf
/// (the run). The guard's presence is the whole point — the latest-single-dir fold always lands
/// on the run, so the guard can only come from the multi-run union. (v1's `if not is_dir` opened
/// a `guard` node of its own; a v2 `if` opens none (lang-v2 §19.8), so the guard is the `sh`
/// call its condition makes.)
#[test]
fn top_cold_reopen_unions_init_and_run_run_dirs() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "core"; import "core:manual"
svc :: service(manual) {
  on_start() {
    if !sh("test -d .config").ok {
      $ echo NEVER
    }
  }
  on_run(run: core.Run) {
    $ echo RUNLEAF''MARK; false
  }
}
"#,
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    // Any run dir under `svc` whose `trace.jsonl` carries `needle` (a node's `"label":"…"`).
    // The packaged service writes under its `pkg.name` identity (lang-v2 §3.6).
    let runs = runs_root(dir.path()).join("grp.svc");
    let trace_has = |needle: &str| {
        std::fs::read_dir(&runs)
            .into_iter()
            .flatten()
            .flatten()
            .any(|entry| {
                std::fs::read_to_string(entry.path().join("trace.jsonl"))
                    .map(|body| body.contains(needle))
                    .unwrap_or(false)
            })
    };
    let wait_disk = |needle: &str| {
        let deadline = std::time::Instant::now() + BUDGET;
        while std::time::Instant::now() < deadline && !trace_has(needle) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            trace_has(needle),
            "no run under {} persisted a trace with {needle}",
            runs.display()
        );
    };

    // The autostart `on_start` runs its guard, persisting the guard's cmd node in its own run
    // dir — before any client attaches.
    wait_disk("\"label\":\"test -d .config\"");

    // A first client forces a run of the `manual` service once — a *trigger* run (the
    // `echo RUNLEAF` cmd node) in a **separate** run dir — then detaches. Both runs are now
    // history, no client watching.
    let running = attach_and_wait_for_board(dir.path());
    assert!(
        running.wait_until(BUDGET, |s| s.contains("svc") && s.contains("Idle")),
        "the svc row never armed Idle; last screen:\n{}",
        running.screen()
    );
    running.send(b"t");
    wait_disk("\"label\":\"echo RUNLEAF");
    running.send(b"q");
    assert_eq!(
        running.wait_exit(BUDGET).status.code(),
        Some(0),
        "the running client detaches with exit 0"
    );

    // A fresh client attaches **cold** — it never saw either run live. Drilling into the tree
    // with `o`, the multi-run backfill has unioned the `on_start` and run dirs, so the tree
    // shows **both** the `on_start` guard (which the latest-dir-only backfill dropped) and the
    // run cmd leaf.
    let cold = attach_and_wait_for_board(dir.path());
    assert!(
        cold.wait_until(BUDGET, |s| s.contains("svc")),
        "the cold client never rendered the svc row; last screen:\n{}",
        cold.screen()
    );
    cold.send(b"o");
    cold.send(b"\t"); // Tab to the tree pane (`o` lands on the log, ADR-0076)
    assert!(
        cold.wait_until(BUDGET, |s| s.contains("Tree")
            && s.contains("test -d .config")
            && s.contains("echo RUNLEAF")),
        "the cold-attach tree must union the on_start guard AND the run cmd; last screen:\n{}",
        cold.screen()
    );

    detach_and_drain(cold, daemon);
}

/// Stand up a daemon whose `busy` service (`service(manual)`) runs `echo PRE''MARK` then wedges
/// on `cat wedge.fifo`, and hold it there mid-run: a throwaway client forces a run of it, waits
/// until the PRE-attach nodes are on disk AND the card reads `Busy`, then detaches (exit 0).
/// Returns the pinned tempdir, the FIFO path (its write end releases the wedge at teardown),
/// and the still-busy daemon — ready for a fresh **cold** client to attach mid-run and
/// exercise the busy in-progress-run backfill.
fn wedged_busy_daemon() -> (tempfile::TempDir, std::path::PathBuf, Daemon) {
    wedged_busy_daemon_with("", "", WEDGE_STEPS)
}

/// The wedged run's two steps, as a bare run body: a step parents onto `ctx.trace_node`, which
/// is `None` at the top of a run, so both open as **root-level** nodes with no ancestor row.
const WEDGE_STEPS: &str = "$ echo PRE''MARK\n$ cat wedge.fifo";

/// The same two steps wrapped in a proc, whose definition [`WEDGE_WORKFLOW`] must sit beside
/// `busy` in package `grp`: the `wedge()` call's `workflow` node becomes their **ancestor**, so
/// the tree has real nesting to render — what the remote tests below need to observe live leaves
/// hanging off a backfilled parent rather than re-rooting as orphans.
const WEDGE_NESTED: &str = "wedge()";
const WEDGE_WORKFLOW: &str = "wedge :: proc() {\n  $ echo PRE''MARK\n  $ cat wedge.fifo\n}\n";

/// [`wedged_busy_daemon`] with `main_extra` in the entry file (a `daemon { … }` block, for the
/// two-process TCP tests below), `grp_extra` beside `busy` in package `grp` (the
/// [`WEDGE_WORKFLOW`] proc its body calls), and `run_body` as the service's `on_run`, one
/// statement per line. `("", "", WEDGE_STEPS)` is the plain fixture the local callers use.
fn wedged_busy_daemon_with(
    main_extra: &str,
    grp_extra: &str,
    run_body: &str,
) -> (tempfile::TempDir, std::path::PathBuf, Daemon) {
    use std::os::unix::ffi::OsStrExt;

    let run_body: String = run_body.lines().map(|l| format!("    {l}\n")).collect();
    let dir = dir_with_tree(
        main_extra,
        &[(
            "grp",
            &format!(
                "import \"core\"; import \"core:manual\"\n{grp_extra}\nbusy :: service(manual) {{\n  on_run(run: core.Run) {{\n{run_body}  }}\n}}\n"
            ),
        )],
    );
    // The FIFO the run wedges on: `cat` blocks on the FIFO's open until a writer appears, so
    // the run is genuinely in flight (the card `Busy`) with no client watching.
    let fifo = dir.path().join("wedge.fifo");
    let cpath = std::ffi::CString::new(fifo.as_os_str().as_bytes()).expect("fifo path");
    assert_eq!(
        unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) },
        0,
        "mkfifo failed"
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    // A throwaway client forces a run of the `manual` service, then detaches once it is genuinely
    // wedged — the `echo PRE''MARK` node has closed and the `cat wedge.fifo` node is on disk
    // (so the cold client below has a real in-progress tree to backfill).
    let running = attach_and_wait_for_board(dir.path());
    assert!(
        running.wait_until(BUDGET, |s| s.contains("busy")
            && s.contains("Idle")
            && s.contains("t run now")),
        "busy never armed Idle with the trigger hint; last screen:\n{}",
        running.screen()
    );
    running.send(b"t");
    assert!(
        running.wait_until(BUDGET, |s| s.contains("Busy")),
        "busy never went Busy after `t`; last screen:\n{}",
        running.screen()
    );

    // Both PRE-attach nodes are persisted: `cat wedge` opening implies the earlier
    // `echo PRE''MARK` already opened AND closed (the run body is sequential).
    // The packaged service writes under its `pkg.name` identity (lang-v2 §3.6).
    let runs = runs_root(dir.path()).join("grp.busy");
    let trace_has = |needle: &str| {
        std::fs::read_dir(&runs)
            .into_iter()
            .flatten()
            .flatten()
            .any(|entry| {
                std::fs::read_to_string(entry.path().join("trace.jsonl"))
                    .map(|body| body.contains(needle))
                    .unwrap_or(false)
            })
    };
    let deadline = std::time::Instant::now() + BUDGET;
    while std::time::Instant::now() < deadline && !trace_has("cat wedge") {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        trace_has("cat wedge") && trace_has("PRE"),
        "the wedged run never persisted its PRE-attach nodes under {}",
        runs.display()
    );

    // Detach the throwaway client (exit 0); the daemon keeps the run wedged, no client
    // watching — the exact "attach N minutes into a run" field condition.
    running.send(b"q");
    assert_eq!(
        running.wait_exit(BUDGET).status.code(),
        Some(0),
        "the running client detaches with exit 0"
    );

    (dir, fifo, daemon)
}

/// Release the wedge: open the FIFO's write end (a blocking open succeeds because the wedged
/// `cat` is the reader) and immediately drop it, so `cat` reads EOF, the run drains, and the
/// daemon can exit cleanly on the teardown SIGINT.
fn release_wedge(fifo: &std::path::Path) {
    drop(
        std::fs::OpenOptions::new()
            .write(true)
            .open(fifo)
            .expect("open the FIFO write end to release the wedge"),
    );
}

/// The busy-at-attach backfill: a client re-attaching `afkd top` while a service
/// is mid-run must recover the run's **PRE-attach** tree from disk — not the empty (then
/// post-attach-only) tree the old `if busy { continue }` skip left. A daemon holds `busy`
/// wedged mid-run; a fresh **cold** client attaches, drills into the run tree, and sees the
/// `echo PRE''MARK` node that completed *before* it attached (nothing streams live while `cat`
/// is parked, so the node can only have come from the on-attach backfill).
#[test]
fn top_busy_reattach_backfills_the_in_progress_tree() {
    let (dir, fifo, daemon) = wedged_busy_daemon();

    // A fresh client attaches **cold**, mid-run. Drilling into the run tree (`o`, whose
    // tree-only `o log` footer is the discriminator), the on-attach backfill has folded the
    // in-progress `trace.jsonl`, so both the closed PRE-attach `echo PRE''MARK` leaf and the
    // still-open `cat wedge.fifo` leaf render — the tree is NOT empty.
    let cold = attach_and_wait_for_board(dir.path());
    assert!(
        cold.wait_until(BUDGET, |s| s.contains("busy")),
        "the cold client never rendered the busy row; last screen:\n{}",
        cold.screen()
    );
    cold.send(b"o");
    cold.send(b"\t"); // Tab to the tree pane (`o` lands on the log, ADR-0076)
    assert!(
        cold.wait_until(BUDGET, |s| s.contains("Tree")
            && s.contains("echo PRE")
            && s.contains("cat wedge")),
        "the cold busy-attach tree never backfilled its in-progress PRE-attach nodes; \
         last screen:\n{}",
        cold.screen()
    );

    // Teardown: release the wedge so the run drains and the daemon exits cleanly.
    release_wedge(&fifo);
    detach_and_drain(cold, daemon);
}

/// The busy-at-attach **log** backfill: the same mid-run attach
/// must also recover the run's pre-attach `run.log` scrollback — the field symptom was a fully
/// populated Tree pane beside a completely empty `Log · all`. The wedged run printed `PREMARK`
/// *before* the cold client attached and then parked on `cat wedge.fifo`, so nothing whatever
/// streams live: a `PREMARK` line in the log pane can only have come from the on-attach tail of
/// `run.log` on disk. Asserted on the **bare** `PREMARK` token: the command text renders as
/// `echo PRE''MARK` (shell quotes and all) everywhere it appears — the tree node label and the
/// log's own `run_cmd:` narration — so only `echo`'s real *output* line spells it contiguously,
/// and the assertion cannot be satisfied by a mere mention of the command.
#[test]
fn top_busy_reattach_backfills_the_in_progress_log() {
    let (dir, fifo, daemon) = wedged_busy_daemon();

    let cold = attach_and_wait_for_board(dir.path());
    assert!(
        cold.wait_until(BUDGET, |s| s.contains("busy")),
        "the cold client never rendered the busy row; last screen:\n{}",
        cold.screen()
    );
    cold.send(b"o");
    // The run view lands on the log pane (ADR-0076), which holds the pre-attach output line,
    // stamped and `[busy]`-tagged as the persisted transcript wrote it.
    assert!(
        cold.wait_until(BUDGET, |s| s.contains("Log ·") && s.contains("PREMARK")),
        "the cold busy-attach log pane never backfilled the pre-attach run.log; \
         last screen:\n{}",
        cold.screen()
    );
    // Exactly once — the backfill folded the tail once, and the seam guard neither doubled it
    // nor swallowed it.
    let screen = cold.screen();
    assert_eq!(
        screen.matches("PREMARK").count(),
        1,
        "the backfilled output line renders once; screen:\n{screen}",
    );

    release_wedge(&fifo);
    detach_and_drain(cold, daemon);
}

/// A free loopback port: bind `127.0.0.1:0`, read the port the kernel assigned, and release it
/// so the daemon's own `daemon { listen … }` can take it. A bind-then-release, so the window in
/// which another process could steal the port is microseconds wide and loopback-only — the
/// standard trick for handing a *config file* a port that is known-free.
fn free_loopback_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
    let port = listener.local_addr().expect("local_addr").port();
    drop(listener);
    port
}

/// The entry-file `daemon { … }` block that binds the password-gated TCP endpoint on `port`.
fn tcp_daemon_block(port: u16) -> String {
    format!("daemon {{\n  listen   \"127.0.0.1:{port}\"\n  password \"s3cret\"\n}}\n")
}

/// A client home holding **only** a `top.afkd` with `password "s3cret"` — no services, no runs.
/// Two properties the TCP tests below rest on: the password comes from config rather than the
/// no-echo TTY prompt (a `Challenge` would otherwise park the client), and the client's own
/// `<state dir>/runs` is **empty**, so any run-tree node it renders can only have come from the
/// daemon over the wire.
fn tcp_client_home() -> tempfile::TempDir {
    let home = tempfile::TempDir::new().expect("tempdir");
    write_sibling(home.path(), "top.afkd", "password \"s3cret\"\n");
    home
}

/// The remote run-tree backfill: a **TCP** `afkd top` attaching
/// mid-run used to render `empty` under every service — the on-attach backfill is a client-side
/// disk read, and a remote client has no path to the daemon's disk. The daemon now performs that
/// read itself and serves it as a `Frame::Backfill` burst ahead of the live stream.
///
/// Two processes, two homes: a daemon holding `busy` wedged mid-run behind a password-gated TCP
/// endpoint, and a client attached over `127.0.0.1:<port>` from a home with **no runs of its
/// own**. Nothing streams live while `cat` is parked, so the pre-attach `echo PRE''MARK` node on
/// screen can only have crossed the wire from the daemon's disk. The wedged body is the
/// **nested** shape ([`WEDGE_NESTED`]), so the second symptom is on screen too: the leaves render
/// **indented beneath** their `wedge()` proc ancestor rather than as bare roots.
#[test]
fn top_tcp_attach_backfills_the_in_progress_tree() {
    let port = free_loopback_port();
    let (dir, fifo, daemon) =
        wedged_busy_daemon_with(&tcp_daemon_block(port), WEDGE_WORKFLOW, WEDGE_NESTED);
    assert!(
        wait_for_log_count(dir.path(), "tcp endpoint bound", 1),
        "the daemon never bound its TCP endpoint"
    );

    let client_home = tcp_client_home();
    let remote = spawn_captured(client_home.path(), &[&format!("@127.0.0.1:{port}"), "top"]);
    // The board boots flat (ADR-0066 amendment): the service is a top-level qualified row with the
    // boot cursor on it, so `o` drills in with no header to open or step off.
    assert!(
        remote.wait_until(BUDGET, |s| s.contains("busy")),
        "the remote client never rendered the busy row; last screen:\n{}",
        remote.screen()
    );
    remote.send(b"o");
    remote.send(b"\t"); // Tab to the tree pane (`o` lands on the log, ADR-0076)
    assert!(
        remote.wait_until(BUDGET, |s| s.contains("Tree")
            && s.contains("echo PRE")
            && s.contains("cat wedge")),
        "the remote mid-run tree never showed the daemon-served pre-attach nodes; \
         last screen:\n{}",
        remote.screen()
    );
    // Not the empty-tree symptom the card reports — and not the bare-leaves one either: both
    // steps render under their `wedge` proc ancestor, with the tree's branch glyphs.
    let screen = remote.screen();
    assert!(
        !screen.contains("empty"),
        "the remote run tree still renders empty; screen:\n{screen}",
    );
    let indented = |needle: &str| {
        screen
            .lines()
            .any(|line| line.contains(needle) && (line.contains("├─") || line.contains("└─")))
    };
    assert!(
        screen.contains("wedge") && indented("echo PRE") && indented("cat wedge"),
        "the served leaves must hang off their backfilled `wedge()` ancestor, not re-root \
         as bare leaves; screen:\n{screen}",
    );

    release_wedge(&fifo);
    detach_and_drain(remote, daemon);
}

/// A remote attach whose snapshot **restores an open peek**
/// must paint that peek's backfilled contents on the **first painted frame** — not up to a
/// heartbeat (≈1s) later, the reported defect. The data was never late (the burst folds into
/// the model within ms of attach); the *paint* was, because the `Frame::Backfill` burst was
/// classified as ordinary `Coalesced` telemetry, which paints only in the run view — so on the
/// overview, where an attach lands, a restored peek sat on its `empty` placeholder until the
/// 1 Hz heartbeat rolled.
///
/// Two homes over TCP, and **no keypress on the observed client** (a key would force
/// `pending_redraw` and mask the defect). A *primer* client opens `busy`'s inline peek and
/// detaches, pushing `ViewState{expanded:{grp}, peeked:{grp.busy}}` to the daemon (ADR-0066),
/// which holds it. The observed client then attaches and its snapshot restores that open peek
/// with no interaction. The daemon is quiescent — the run is parked on `cat wedge.fifo`, so
/// nothing streams live — hence the only carriers of the peek's `cat wedge` node are the
/// backfill's own prompt paint (the fix) or the heartbeat at `attach + 1s` (the bug). Seeing it
/// within [`SUB_HEARTBEAT`] of the attach frame is the first-painted-frame proof: a screen
/// assertion, not "the model folded".
#[test]
fn top_tcp_attach_paints_the_restored_peek_before_the_heartbeat() {
    let port = free_loopback_port();
    let (dir, fifo, daemon) =
        wedged_busy_daemon_with(&tcp_daemon_block(port), WEDGE_WORKFLOW, WEDGE_NESTED);
    assert!(
        wait_for_log_count(dir.path(), "tcp endpoint bound", 1),
        "the daemon never bound its TCP endpoint"
    );

    // The primer: open the boot-selected service's inline peek (`Space`) and wait until the peek
    // shows the wedged `cat wedge` node — proving the peek is genuinely populated before it
    // detaches. The board boots flat (ADR-0066 amendment), so `busy` is already the selected
    // top-level row: no `l`, no `j`. `q` pushes the peek to the daemon.
    let client_home = tcp_client_home();
    let primer = spawn_captured(client_home.path(), &[&format!("@127.0.0.1:{port}"), "top"]);
    assert!(
        primer.wait_until(BUDGET, |s| s.contains("busy")),
        "the primer never rendered the busy row; last screen:\n{}",
        primer.screen()
    );
    primer.send(b" ");
    assert!(
        primer.wait_until(BUDGET, |s| s.contains("cat wedge")),
        "the primer's own inline peek never showed the backfilled `cat wedge` node; \
         last screen:\n{}",
        primer.screen()
    );
    primer.send(b"q");
    assert_eq!(
        primer.wait_exit(BUDGET).status.code(),
        Some(0),
        "the primer detaches with exit 0"
    );

    // The observed client, **no keys**: its snapshot restores the open peek. First wait for the
    // attach frame — the restored `busy` row renders on the initial `pending_redraw` paint,
    // independent of the backfill — which anchors the sub-heartbeat window to the attach, not to
    // spawn. (Under the bug this frame carries the `empty` placeholder, the backfill still folding
    // silently as coalesced telemetry.)
    let remote = spawn_captured(client_home.path(), &[&format!("@127.0.0.1:{port}"), "top"]);
    assert!(
        remote.wait_until(BUDGET, |s| s.contains("busy")),
        "the observed client never attached with its restored fold; last screen:\n{}",
        remote.screen()
    );
    // The fix: within a sub-heartbeat window the restored peek shows its backfilled `cat wedge`
    // node. Under the bug this times out — the only remaining carrier is the heartbeat at
    // `attach + 1s`, past the window — and the peek stays `empty`.
    assert!(
        remote.wait_until(SUB_HEARTBEAT, |s| s.contains("cat wedge")),
        "the restored peek stayed empty within {SUB_HEARTBEAT:?} of attach — the backfill burst \
         was coalesced, not painted on the attach frame (a heartbeat-late paint); \
         last screen:\n{}",
        remote.screen()
    );
    assert!(
        !remote.screen().contains("empty"),
        "the restored peek still renders its `empty` placeholder; screen:\n{}",
        remote.screen()
    );

    release_wedge(&fifo);
    detach_and_drain(remote, daemon);
}

/// A **TCP reconnect** reseeds the run tree exactly as the initial TCP attach does. The
/// backfill is served per *connection*, and `await_reconnect` opens a fresh one — so this is the
/// end-to-end proof that the reconnect path was not forgotten. The client's home stays empty
/// throughout, and the reseed builds a fresh (fully collapsed, empty-tree) model, so the
/// pre-restart nodes reappearing can only have been served over the new connection.
#[test]
fn top_tcp_reconnect_reseeds_the_run_tree() {
    let port = free_loopback_port();
    let (dir, fifo, daemon1) =
        wedged_busy_daemon_with(&tcp_daemon_block(port), WEDGE_WORKFLOW, WEDGE_NESTED);
    assert!(
        wait_for_log_count(dir.path(), "tcp endpoint bound", 1),
        "the first daemon never bound its TCP endpoint"
    );

    let client_home = tcp_client_home();
    let remote = spawn_captured(client_home.path(), &[&format!("@127.0.0.1:{port}"), "top"]);
    assert!(
        remote.wait_until(BUDGET, |s| s.contains("Service")),
        "the remote client never attached over TCP; last screen:\n{}",
        remote.screen()
    );
    remote
        .wait_for_selection(BUDGET, |rows| !rows.is_empty())
        .unwrap_or_else(|rows| {
            panic!(
                "the remote board never selected a row (bar rows {rows:?}); last screen:\n{}",
                remote.screen()
            )
        });

    // Release the wedge first, so the run drains and the first daemon can exit cleanly (a
    // wedged `cat` would park the graceful drain) — the run stays on the *daemon's* disk.
    release_wedge(&fifo);
    signal_child(&daemon1, libc::SIGINT);
    let out1 = wait_or_kill(daemon1, BUDGET);
    assert_eq!(
        out1.status.code(),
        Some(0),
        "the first daemon drains cleanly on SIGINT; stderr=\n{}",
        String::from_utf8_lossy(&out1.stderr)
    );
    assert!(
        remote.wait_until(BUDGET, |s| s.to_lowercase().contains("reconnecting")),
        "the remote client never showed the disconnected overlay; last screen:\n{}",
        remote.screen()
    );

    // A second daemon rebinds the same home and the same port; the client re-attaches.
    // (A fresh daemon rotates `daemon.log`, so the bind record is counted in the *new* log.)
    let daemon2 = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for_log_count(dir.path(), "tcp endpoint bound", 1),
        "the second daemon never re-bound the TCP endpoint"
    );
    assert!(
        remote.wait_until(BUDGET, |s| !s.to_lowercase().contains("reconnecting")
            && s.contains("busy")),
        "the remote client never re-attached; last screen:\n{}",
        remote.screen()
    );

    // The reseeded board's trees are empty — so the run's nodes appearing again is the
    // reconnect's *served* backfill, not a leftover render. The reseed re-boots flat (ADR-0066
    // amendment) with the cursor on the `busy` row, so `o` drills straight in.
    remote.send(b"o");
    remote.send(b"\t"); // Tab to the tree pane (`o` lands on the log, ADR-0076)
    assert!(
        remote.wait_until(BUDGET, |s| s.contains("Tree")
            && s.contains("echo PRE")
            && s.contains("cat wedge")),
        "the TCP reconnect never reseeded the run tree from the daemon; last screen:\n{}",
        remote.screen()
    );

    detach_and_drain(remote, daemon2);
}

/// No duplication across the backfill→live seam: after the cold busy
/// attach backfills the in-progress tree, releasing the wedge closes the leaf **live**. The
/// disk-backfilled node must NOT double (its `Opened` is on disk *and*, in the overlap window,
/// on the live channel), and the in-progress leaf must transition to **closed in place**, not
/// spawn a duplicate sibling. Guards the **log** seam the same way: the busy log IS backfilled
/// now, and the daemon re-streams that same run's trailing lines live, so the ring's `LogSeam`
/// must fold the overlap once — `PREMARK` appears exactly once in the log pane, not twice.
#[test]
fn top_busy_backfill_live_seam_has_no_duplicate_nodes() {
    let (dir, fifo, daemon) = wedged_busy_daemon();

    let cold = attach_and_wait_for_board(dir.path());
    assert!(
        cold.wait_until(BUDGET, |s| s.contains("busy")),
        "the cold client never rendered the busy row; last screen:\n{}",
        cold.screen()
    );
    cold.send(b"o");
    cold.send(b"\t"); // Tab to the tree pane (`o` lands on the log, ADR-0076)
                      // The backfilled tree shows the still-open `cat wedge.fifo` leaf as Running (its `⋯` ST
                      // glyph), alongside the closed `echo PRE''MARK` leaf.
    assert!(
        cold.wait_until(BUDGET, |s| s.contains("Tree")
            && s.contains("echo PRE")
            && s.contains("cat wedge")
            && s.contains('⋯')),
        "the busy-attach tree never showed the running wedged leaf; last screen:\n{}",
        cold.screen()
    );

    // Release the wedge: `cat` reads EOF and closes **live**. The live `Closed` settles the
    // in-place leaf (Running `⋯` → done ✓), so no `⋯` remains — a duplicate sibling from the
    // seam would have left the original leaf Running.
    release_wedge(&fifo);
    assert!(
        cold.wait_until(BUDGET, |s| s.contains("echo PRE")
            && s.contains("cat wedge")
            && !s.contains('⋯')),
        "the live close never settled the wedged leaf in place; last screen:\n{}",
        cold.screen()
    );

    // Neither *tree node* is doubled across the backfill→live seam: each renders exactly once
    // in the tree pane. Count the tree-node form (the `⚙︎` kind glyph prefix), which a
    // `run_cmd: …` completion line lacks — so a leaf's own auto-expanded body can't be
    // mistaken for a duplicate node.
    let screen = cold.screen();
    assert_eq!(
        screen.matches("⚙︎ echo PRE").count(),
        1,
        "the disk-backfilled node must appear once, not doubled across the seam; screen:\n{screen}",
    );
    assert_eq!(
        screen.matches("⚙︎ cat wedge").count(),
        1,
        "the wedged leaf closed in place, not as a new sibling; screen:\n{screen}",
    );
    // Nor is the backfilled **log** line doubled across the same seam: `PREMARK` came off disk
    // at attach, and the daemon kept streaming that same run live through the drain. `Tab` back
    // to the log pane to read it (ADR-0076: one pane on screen). The command text spells
    // `PRE''MARK` everywhere it is *mentioned*, so this counts only `echo`'s output.
    cold.send(b"\t");
    assert!(
        cold.wait_until(BUDGET, |s| s.contains("Log ·") && s.contains("PREMARK")),
        "Tab never returned to the log pane; last screen:\n{}",
        cold.screen()
    );
    let screen = cold.screen();
    assert_eq!(
        screen.matches("PREMARK").count(),
        1,
        "the backfilled log line must appear once, not doubled across the seam; screen:\n{screen}",
    );

    detach_and_drain(cold, daemon);
}

/// The run view's open / pane-swap / back-out cycle (ADR-0071/ADR-0076), observed over the
/// wire. A daemon runs a short-interval service that prints `FAILOUT` and fails. A client
/// attaches and `o` opens the output view on the full-screen **log** — proven by the `Log ·`
/// pane title, the streamed `FAILOUT`, the log-nav footer legend (`scroll`) and the *absence*
/// of any `Tree` title. `Tab` swaps the body to the full-screen tree — the one footer switches
/// to the tree-nav legend (`collapse/expand`) and the `Log ·` title is gone. `Esc` backs the
/// whole view out to the list — the run-view footer (`o/Esc back`) is gone and the plain `svc`
/// list row is back. The pane titles + footer legends are the load-bearing discriminators:
/// they differ by construction, so the assertion cannot confuse the surfaces.
#[test]
fn top_o_opens_the_run_view_tab_swaps_the_pane_and_esc_backs_out() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "core"; import "core:interval"
svc :: service(interval) {
  every 200ms

  on_run(run: core.Run) {
    $ echo FAI''LOUT; false
  }
}
"#,
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("svc")),
        "the client never rendered the svc row; last screen:\n{}",
        tui.screen()
    );
    // The board boots flat with the cursor on the one service (ADR-0066 amendment), so `o`
    // opens the output view on the full-screen log (ADR-0076): the `Log ·` title, the streamed
    // `FAILOUT` and the log-nav footer, with no `Tree` title anywhere on screen.
    tui.send(b"o");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Log ·")
            && s.contains("FAILOUT")
            && s.contains("scroll")
            && !s.contains("Tree")),
        "`o` never opened the run view on the full-screen log; last screen:\n{}",
        tui.screen()
    );

    // `Tab` swaps the body to the tree — the one footer switches to the tree-nav legend
    // (`collapse/expand`) and the `Log ·` pane title is gone.
    tui.send(b"\t");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Tree")
            && s.contains("collapse/expand")
            && !s.contains("Log ·")
            && !s.contains("scroll")),
        "`Tab` never swapped to the tree pane; last screen:\n{}",
        tui.screen()
    );

    // `Esc` backs the whole run view out to the list — the run-view footer is gone. `o/Esc
    // back` is in both pane footers and in none of the list's arms (which spell `o output`).
    tui.send(b"\x1b");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("svc") && !s.contains("o/Esc back")),
        "`Esc` never backed out to the list; last screen:\n{}",
        tui.screen()
    );

    tui.send(b"q");
    let client = tui.wait_exit(BUDGET);
    assert_eq!(
        client.status.code(),
        Some(0),
        "the client detaches with exit 0"
    );

    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly (exit 0); stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A **group** operator key fans out to every member over the real socket (ADR-0064): a
/// daemon with two autostart `service(interval)` `every 1h` services (both in the `grp` package,
/// both settle `Idle`); the client attaches, selects the group header
/// (`g` → `SelectFirst`, which lands on row 0), and presses `x`. Acting on **two** services
/// is confirm-gated (ADR-0066 amendment): the modal states `Stop 2 services?` and lists both
/// members, an `n` cancels it with nothing reaching the wire (both stay `Idle`), and a
/// second `x` + `y` sends **two** `Stop` commands — one per member — over the one
/// connection. Both rows settle `Stopped`, proving N commands reach the daemon from one
/// confirmed keypress. `q` detaches (exit 0); the daemon drains cleanly on SIGINT (exit 0),
/// unaffected by the observer.
#[test]
fn top_group_key_fans_out_to_every_member() {
    let dir = dir_with_tree(
        "",
        &[("grp", &[hourly("alpha"), hourly("beta")].join("\n"))],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    // A group header only exists in the grouped tree, so flip out of the flat board this client
    // boots on (ADR-0066 amendment); the boot seed opens `grp` for free, so both members are
    // visible with no `L`.
    tui.send(b"v");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("📦 grp")
            && s.contains("alpha")
            && s.contains("beta")
            && s.matches("Idle").count() >= 2),
        "the client never rendered both members Idle under their header; last screen:\n{}",
        tui.screen()
    );

    // `g` selects the group header; `x` there would stop both members, so it raises the
    // confirm modal naming the verb, the count and the targets — nothing on the wire yet.
    tui.send(b"g");
    tui.send(b"x");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Stop 2 services?")
            && s.contains("y stop")),
        "`x` on the group never raised the stop confirm; last screen:\n{}",
        tui.screen()
    );
    let modal = tui.screen();
    assert!(
        modal.contains("alpha") && modal.contains("beta"),
        "the confirm never listed both members; last screen:\n{modal}"
    );

    // `n` cancels: the modal closes and both members are still running.
    tui.send(b"n");
    assert!(
        tui.wait_until(BUDGET, |s| !s.contains("Stop 2 services?")
            && s.matches("Idle").count() >= 2),
        "`n` never dismissed the confirm with both members still Idle; last screen:\n{}",
        tui.screen()
    );

    // `x` again, then `y`: the confirmed fan-out sends a `Stop` per member. Both rows settle
    // `Stopped` — two commands reached the daemon from one confirmed keypress.
    tui.send(b"x");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Stop 2 services?")),
        "the stop confirm never re-raised; last screen:\n{}",
        tui.screen()
    );
    tui.send(b"y");
    assert!(
        tui.wait_until(BUDGET, |s| s.matches("Stopped").count() >= 2),
        "both members never settled Stopped after `x` on the group; last screen:\n{}",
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

/// The view toggle over the wire (ADR-0066 amendment): the overview **boots flat** — every
/// service a top-level, fully-qualified row, no header — and `v` flips to the grouped tree and
/// back. The fixture is the ambiguity the flat view exists for: `lunchbox.refine` and
/// `internal.refine` share the leaf `refine`, so a leaf-only spelling could not tell them apart
/// — plus a bare service in package main. The flat rows draw the `.` like the rest of the name,
/// never dimmed. The first `v` renders the tree with **every group expanded** (the boot seed, no
/// `L` needed), each member spelling only its leaf under its package's header, and a footer that
/// reads `v flat`; `v` again returns to the flat board with `v grouped`. `q` detaches cleanly and
/// the daemon drains on SIGINT.
#[test]
fn top_v_toggles_the_grouped_tree() {
    let dir = dir_with_tree(
        &hourly("standalone"),
        &[
            ("lunchbox", &[hourly("refine"), hourly("promo")].join("\n")),
            ("internal", &hourly("refine")),
        ],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = spawn_captured(dir.path(), &["top"]);
    // Frame one is the **flat** board: every service on its own row, fully qualified — the two
    // `refine`s distinguishable — with the footer naming the tree as the destination.
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("lunchbox.refine")
            && s.contains("lunchbox.promo")
            && s.contains("internal.refine")
            && s.contains("standalone")
            && s.contains("v grouped")),
        "the client never booted on the flat, fully-qualified list; last screen:\n{}",
        tui.screen()
    );
    let boot = tui.screen();
    for chevron in ['⊟', '⊞'] {
        assert!(
            !boot.contains(chevron),
            "the flat boot board paints no group header; last screen:\n{boot}"
        );
    }
    // The `.` between a package and its name is drawn like the rest of the name: the same fg
    // and the same weight as the cells either side of it, never receded. Read off the grid,
    // since the screen text drops every attribute.
    for name in ["lunchbox.refine", "internal.refine"] {
        let row = boot
            .lines()
            .position(|line| line.contains(name))
            .unwrap_or_else(|| panic!("no row names {name}; last screen:\n{boot}"));
        let row = u16::try_from(row).expect("a screen row");
        let cells = tui.row_cells(row);
        let at = (0..cells.len())
            .find(|&c| {
                cells[c..]
                    .iter()
                    .take(name.len())
                    .map(|(text, _)| text.as_str())
                    .collect::<String>()
                    == name
            })
            .unwrap_or_else(|| panic!("{name} is not on the grid of row {row}"));
        let dot = at + name.find('.').expect("a qualified name");
        assert_eq!(cells[dot].0, ".", "{name}: the separator cell");
        assert!(
            !tui.cell_is_dim(row, dot),
            "{name}: the `.` is dimmed; last screen:\n{boot}"
        );
        for side in [dot - 1, dot + 1] {
            assert_eq!(
                (cells[dot].1, tui.cell_is_dim(row, dot)),
                (cells[side].1, tui.cell_is_dim(row, side)),
                "{name}: the `.` is styled apart from {:?} beside it",
                cells[side].0
            );
        }
    }

    // `v` enters the grouped tree **expanded** — both headers open with their members under them,
    // with no `L` — and the footer flips to name flat as the destination.
    tui.send(b"v");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("⊟ 📦 lunchbox")
            && s.contains("⊟ 📦 internal")
            && s.contains("refine")
            && s.contains("promo")
            && s.contains("standalone")
            && s.contains("v flat")),
        "`v` never rendered the expanded grouped tree; last screen:\n{}",
        tui.screen()
    );
    assert!(
        !tui.screen().contains('⊞'),
        "the first entry into grouped view opens every group; last screen:\n{}",
        tui.screen()
    );
    // Each member spells only its leaf under its package's header — so the two `refine`s read
    // alike, told apart by the header above them — and no list row spells a whole identity.
    // The list rows are the lines under the column-header row down to the blank line that
    // ends the list, so the footer is not counted; a row's name cell is its text up to the
    // gap before `State`.
    let grouped = tui.screen();
    let names: Vec<&str> = grouped
        .lines()
        .skip_while(|line| !line.starts_with("Service"))
        .skip(1)
        .take_while(|line| !line.trim().is_empty())
        .map(|line| line.trim().split("  ").next().unwrap_or_default())
        .collect();
    assert_eq!(
        names,
        [
            "⊟ 📦 internal",
            "└─ 🔹 refine",
            "⊟ 📦 lunchbox",
            "├─ 🔹 refine",
            "└─ 🔹 promo",
            "🔹 standalone",
        ],
        "the grouped list's name cells; last screen:\n{grouped}"
    );
    for identity in ["lunchbox.refine", "lunchbox.promo", "internal.refine"] {
        assert!(
            !names.iter().any(|name| name.contains(identity)),
            "a grouped row spells {identity} whole; last screen:\n{grouped}"
        );
    }

    // `v` again returns to the flat board — byte-for-byte the one it booted on.
    tui.send(b"v");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("lunchbox.refine")
            && s.contains("internal.refine")
            && s.contains("v grouped")
            && !s.contains('⊟')
            && !s.contains('⊞')),
        "`v` never restored the flat board; last screen:\n{}",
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
        "the daemon drains cleanly, unaffected by the client's detach"
    );
}

/// Bulk fold over the wire: `L` expands **every** group and `H` collapses every group from
/// the list view (the run tree already had this; the list view is the new half). A daemon
/// runs three autostart services across two explicit groups (`alpha` {one, two}, `beta`
/// {three}); the client attaches on the two collapsed headers with every member hidden. `L`
/// opens both groups (all three members render); the group-header footer advertises the new
/// `H/L fold all` hint. `H` folds them all back — the members vanish, the headers stay.
/// `q` detaches cleanly and the daemon drains on SIGINT, unaffected by the observer.
#[test]
fn top_l_and_h_bulk_fold_every_group() {
    let dir = dir_with_tree(
        "",
        &[
            ("alpha", &[hourly("one"), hourly("two")].join("\n")),
            ("beta", &hourly("three")),
        ],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = spawn_captured(dir.path(), &["top"]);
    // The board boots flat (ADR-0066 amendment), where `H`/`L` are inert — there are no headers to
    // fold. `v` enters the grouped tree, which the boot seed opens **expanded**, so `H` puts it in
    // the two-collapsed-headers state this test drives `L` from.
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("alpha.one")),
        "the client never booted on the flat board; last screen:\n{}",
        tui.screen()
    );
    tui.send(b"v");
    tui.send(b"H");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("alpha")
            && s.contains("beta")
            && !s.contains("one")
            && !s.contains("three")),
        "the client never rendered both collapsed group headers; last screen:\n{}",
        tui.screen()
    );
    // The boot-selected header footer advertises the new bulk-fold hint.
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("H/L fold all")),
        "the group footer never advertised `H/L fold all`; last screen:\n{}",
        tui.screen()
    );
    // The footer now names the `g/G` first/last jump (constantly useful on this short table)
    // and no longer wastes a slot on `Ctrl+U/D ½page` half-paging (dead weight where the
    // content fits) — that key survives only on the long, scrollable log pane.
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("g/G first/last")),
        "the group footer never advertised `g/G first/last`; last screen:\n{}",
        tui.screen()
    );
    assert!(
        !tui.screen().contains("½page") && !tui.screen().contains("Ctrl+U/D"),
        "the list footer still advertises the dropped half-page key; last screen:\n{}",
        tui.screen()
    );

    // `L` expands every group at once — all three members from both groups render.
    tui.send(b"L");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("one")
            && s.contains("two")
            && s.contains("three")),
        "`L` never expanded every group; last screen:\n{}",
        tui.screen()
    );

    // `H` collapses every group back — the members vanish, the headers stay.
    tui.send(b"H");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("alpha")
            && s.contains("beta")
            && !s.contains("one")
            && !s.contains("three")),
        "`H` never collapsed every group; last screen:\n{}",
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
        "the daemon drains cleanly, unaffected by the client's detach"
    );
}

/// Two `top` clients concurrently controlling one service, end-to-end (the card's named
/// e2e gap). A daemon runs one autostart `service(interval)` `every 1h` service `svc`; two PTY
/// clients A and B attach against the same `HOME` and both render `svc Idle`. A sends `x`
/// (Stop) and **both** clients settle the row `Stopped` — A's command muxed over its own
/// connection, the resulting events fanned out to both. B then sends `s` (Start) and both
/// settle `Idle` again — B's command muxed, fan-out to both. This closes the gap the host
/// unit tests cover only in-process (`two_clients_commands_both_arrive`): the concurrent
/// two-process command mux + event fan-out, proven end to end. Both detach cleanly and the
/// daemon — untouched by either quit — still drains on SIGINT (exit 0).
#[test]
fn top_two_clients_concurrently_control_a_service() {
    let dir = dir_with_tree("", &[("grp", &hourly("svc"))]);

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    // Two independent client processes under the same HOME attach to the one daemon; each boots on
    // the flat board (ADR-0066 amendment), where `grp.svc` is the selected top-level row.
    let a = attach_and_wait_for_board(dir.path());
    let b = attach_and_wait_for_board(dir.path());
    for (tui, who) in [(&a, "A"), (&b, "B")] {
        assert!(
            tui.wait_until(BUDGET, |s| s.contains("svc") && s.contains("Idle")),
            "client {who} never rendered the svc row as Idle; last screen:\n{}",
            tui.screen()
        );
    }

    // A stops the service: A's `x` muxes over A's connection, and the resulting events fan
    // out to BOTH clients — each settles the row `Stopped`.
    a.send(b"x");
    for (tui, who) in [(&a, "A"), (&b, "B")] {
        assert!(
            tui.wait_until(BUDGET, |s| s.contains("Stopped")),
            "client {who} never saw svc settle Stopped after A's `x`; last screen:\n{}",
            tui.screen()
        );
    }

    // B starts it back: B's `s` muxes over B's connection and the arm event fans out to both
    // — each returns to `Idle`. Proves the mux is not A-sticky and fan-out reaches every
    // client regardless of which one issued the command.
    b.send(b"s");
    for (tui, who) in [(&a, "A"), (&b, "B")] {
        assert!(
            tui.wait_until(BUDGET, |s| s.contains("Idle")),
            "client {who} never saw svc return to Idle after B's `s`; last screen:\n{}",
            tui.screen()
        );
    }

    // Both clients detach cleanly (a pure observer's quit never drains the daemon).
    for (tui, who) in [(a, "A"), (b, "B")] {
        tui.send(b"q");
        assert_eq!(
            tui.wait_exit(BUDGET).status.code(),
            Some(0),
            "client {who} detaches with exit 0"
        );
    }

    // The daemon, untouched by either detach, still drains cleanly on SIGINT.
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly (exit 0), unaffected by either client's detach; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// No daemon reachable → exit 1 with a start-a-daemon pointer. A fresh `HOME` with no
/// running daemon (so `~/.local/state/afkd/sock` does not exist): `afkd top` refuses **before**
/// entering the TUI, so a plain piped `Command` (no PTY) captures the stderr pointer and
/// the exit code.
#[test]
fn top_with_no_daemon_exits_one_with_a_pointer() {
    let dir = dir_with_tree("", &[("grp", &hourly("svc"))]);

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
    // The refusal names the path it tried, in full: the resolved `<state dir>/sock` under
    // this run's own pinned `$HOME` — one of the four operator-facing strings the socket's
    // name reaches, and the reason ADR-0075 could drop the `afkd.` stem. Asserting the whole
    // resolved path (not just a leaf) is what makes this a witness that the client resolves
    // the same directory the daemon binds.
    let expected = socket_path(dir.path());
    assert!(
        stderr.contains(&expected.display().to_string()),
        "the refusal names the resolved control-socket path ({}); stderr=\n{stderr}",
        expected.display()
    );
    assert!(
        !stderr.contains("afkd.sock") && !stderr.contains("/.afkd/"),
        "neither retired spelling survives in the refusal; stderr=\n{stderr}"
    );
}

/// A TCP endpoint that refuses the connection → exit 1 with the `daemon { listen }` pointer
/// (ADR-0060 §7). `afkd @127.0.0.1:1 top` targets port 1 (always refused, no free-port probe
/// needed): the client resolves the `@host[:port]` target as a TCP target, uses the `password`
/// stored in its `top.afkd` (so no interactive prompt), fails the connect, and exits 1 on plain
/// stderr — proving the TCP client path + the no-daemon exit code deterministically. A green
/// TCP attach is proven by the `host`/`top` two-sided integration tests (a concrete free port
/// would need the probe-drop-rebind pattern that flakes under parallel `bcx`).
#[test]
fn top_tcp_endpoint_unreachable_exits_one() {
    let dir = dir_with_tree("", &[("grp", &hourly("svc"))]);
    write_sibling(dir.path(), "top.afkd", "password \"s3cret\"\n");

    // A plain spawn (no PTY, stdin nulled so no prompt could ever block): the TCP connect to
    // 127.0.0.1:1 is refused and the client exits 1 before any raw-mode entry.
    let mut cmd = std::process::Command::new(bin_path());
    let out = clear_layout_env(&mut cmd)
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .args(["@127.0.0.1:1", "top"])
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run afkd @host[:port] top");
    assert_eq!(
        out.status.code(),
        Some(1),
        "an unreachable TCP endpoint exits 1; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("no afkd daemon reachable at 127.0.0.1:1")
            && stderr.contains("`daemon { listen }`"),
        "stderr must point at the daemon's `daemon {{ listen }}`; stderr=\n{stderr}"
    );
}

/// The client machine of a remote daemon (lang-v2 §17.2): a home holding **only** a `top.afkd`,
/// no `daemon.afkd` beside it. Plain `afkd top` — no `@` target — must read the file and dial
/// its `endpoint`, not the local socket a home without a config would fall back to. Port 1 is
/// always refused, so the dial fails deterministically and the exit-1 pointer names the
/// endpoint the file gave.
#[test]
fn top_reads_top_afkd_without_a_daemon_afkd() {
    let home = tempfile::TempDir::new().expect("tempdir");
    write_sibling(
        home.path(),
        "top.afkd",
        "// the laptop — the daemon runs on orion (ünïcode in a comment)\n\
         endpoint \"127.0.0.1:1\"\n\
         password \"s3cret ✓\"\n\
         color    truecolor\n",
    );
    assert!(
        !config_dir(home.path()).join("daemon.afkd").exists(),
        "the home holds no daemon.afkd"
    );

    let mut cmd = std::process::Command::new(bin_path());
    let out = clear_layout_env(&mut cmd)
        .current_dir(home.path())
        .env("HOME", home.path())
        .arg("top")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run afkd top");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "a refused dial exits 1; stderr=\n{stderr}"
    );
    assert!(
        stderr.contains("no afkd daemon reachable at 127.0.0.1:1")
            && stderr.contains("`daemon { listen }`"),
        "`afkd top` dials the endpoint top.afkd names; stderr=\n{stderr}"
    );
    assert!(
        !stderr.contains("sock"),
        "the local socket is never dialled; stderr=\n{stderr}"
    );
    assert!(
        !stderr.contains("error:"),
        "the whole file reads clean, so no setting was set aside; stderr=\n{stderr}"
    );
}

/// The dial-first client never prompts up front (ADR-0060 §6 amendment). Same deterministic
/// refused port as [`top_tcp_endpoint_unreachable_exits_one`], but with **no**
/// `password` stored in a `top.afkd` and on a **PTY** — the two conditions under which the old eager
/// prompt ran. Before this change the client would `eprint!("Password: ")` and block on a
/// stdin that never answers (the harness would SIGKILL and panic); now it dials first, the
/// connect to `127.0.0.1:1` is refused, and it exits 1 having asked for nothing — proof that
/// a secret is no longer extracted before the daemon has said whether it wants one. No free
/// port, no daemon, no flake.
#[test]
fn top_tcp_without_a_stored_password_never_prompts() {
    let dir = dir_with_tree("", &[("grp", &hourly("svc"))]);

    // stdin and stdout on the PTY slave (so a prompt *could* render and a read *could*
    // block); stderr is the pipe the prompt would land on.
    let tui = spawn_captured(dir.path(), &["@127.0.0.1:1", "top"]);
    let out = tui.wait_exit(Duration::from_secs(10));
    let stderr = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "a refused dial exits 1 without prompting; output=\n{stderr}"
    );
    assert!(
        !stderr.contains("Password"),
        "the client must not ask for a password before the daemon asks for one; output=\n{stderr}"
    );
    assert!(
        stderr.contains("no afkd daemon reachable at 127.0.0.1:1")
            && stderr.contains("`daemon { listen }`"),
        "stderr still points at the daemon's `daemon {{ listen }}`; output=\n{stderr}"
    );
}

/// No daemon and no socket — the refusal is decided in the parser, before any attach is
/// attempted (an *accepted* argument would exit 1 on the connect instead, which is what makes
/// the exit code load-bearing here).
#[test]
fn top_with_a_positional_host_refuses_and_names_the_selector() {
    let dir = dir_with_tree("", &[("grp", &hourly("svc"))]);

    for host in ["orion", "10.0.0.4:8787"] {
        let mut cmd = std::process::Command::new(bin_path());
        let out = clear_layout_env(&mut cmd)
            .current_dir(dir.path())
            .env("HOME", dir.path())
            .args(["top", host])
            .stdin(std::process::Stdio::null())
            .output()
            .expect("run afkd top <host>");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(2),
            "`afkd top {host}` is a usage refusal, not an attach; stderr=\n{stderr}"
        );
        assert!(
            stderr.contains(&format!("refusing unrecognized input: {host}")),
            "the refusal must name the offending word; stderr=\n{stderr}"
        );
        assert!(
            stderr.contains(&format!(
                "→ name the daemon with a target: afkd @{host} top"
            )),
            "the refusal must point at the selector with the operator's own word; \
             stderr=\n{stderr}"
        );
        assert!(
            !stderr.contains("no afkd daemon reachable"),
            "the positional must be refused before any attach; stderr=\n{stderr}"
        );
    }
}

/// The selector's own end of that refusal: `afkd @<host> top` is **accepted** by the parser and
/// reaches the dial, so a word that refuses as a positional gets past the grammar as a target —
/// and it reaches it **portless**, which is the default-port leg the parser hands to
/// `with_default_port`. The address is a bare IPv6 out of RFC 3849's documentation prefix
/// (`2001:db8::/32`), which is chosen for three properties at once: it is never routed, so the
/// connect fails promptly; it needs no resolver and no free-port probe; and it cannot meet a
/// real daemon, unlike a loopback address — any `0.0.0.0:8788` listener on the host answers on
/// **every** local address, `127.0.0.2` included. The client exits `1` with the no-daemon
/// pointer naming `[2001:db8::1]:8788` — bracketed, and carrying the port the argument never
/// spelled.
#[test]
fn top_with_a_target_reaches_the_dial() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    write_sibling(dir.path(), "top.afkd", "password \"s3cret\"\n");

    let mut cmd = std::process::Command::new(bin_path());
    let out = clear_layout_env(&mut cmd)
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .args(["@2001:db8::1", "top"])
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run afkd @host top");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "an accepted target dials and fails at connect; stderr=\n{stderr}"
    );
    assert!(
        stderr.contains("no afkd daemon reachable at [2001:db8::1]:8788"),
        "the target must reach the dial with its default port; stderr=\n{stderr}"
    );
    assert!(
        !stderr.contains("refusing unrecognized input"),
        "the selector must not be refused; stderr=\n{stderr}"
    );
}

/// `Ctrl-R` cold reload over the wire (the explicit AC): a daemon runs a service `a`; the
/// client attaches, the on-disk config is rewritten to add a service `b`, and `Ctrl-R`
/// (raw byte `0x12` / DC2) is sent. The client's `Ctrl-R` → wire `reload` command →
/// daemon config reconcile **inserts `b` parked** — a hot reload never arms, whatever the
/// added service's `autostart` — so the deterministic daemon-side observable is the reload's
/// own log line, not a marker. The reload result crosses the split: the client renders `b`'s
/// row **with its real trigger label** (`interval 2h`, distinct from `a`'s `1h` so it cannot
/// be `a`'s), proving the added service arrives with full metadata, not the blank husk the
/// old side-effect path pushed, and its badge reads `Stopped` from the reload itself rather
/// than after a heartbeat — while `b`'s `on_start` (which only runs when armed) never runs.
#[test]
fn top_ctrl_r_reloads_the_daemon_config() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "core"; import "core:interval"
a :: service(interval) {
  every 1h

  on_start() {
    $ touch a.marker
  }
  on_run(run: core.Run) {
    $ true
  }
}
"#,
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("a") && s.contains("Idle")),
        "the client never rendered service `a` as Idle; last screen:\n{}",
        tui.screen()
    );

    // Add service `b` (an autostart init-marker service) to the on-disk config, then reload.
    // `b`'s cadence is `2h` — distinct from `a`'s `1h` — so its trigger label is unique on
    // screen and its presence proves the added service's *real* label crossed the wire.
    rewrite_tree(
        dir.path(),
        "",
        &[(
            "grp",
            r#"import "core"; import "core:interval"
a :: service(interval) {
  every 1h

  on_start() {
    $ touch a.marker
  }
  on_run(run: core.Run) {
    $ true
  }
}

b :: service(interval) {
  every 2h

  on_start() {
    $ touch b.marker
  }
  on_run(run: core.Run) {
    $ true
  }
}
"#,
        )],
    );

    tui.send(b"\x12");
    // The daemon-side barrier: `headless_reload` logs the parked add on the reload thread,
    // at exactly the point an unfixed daemon would instead have dispatched `b`'s `Start`.
    // Waiting on the *screen* would not do — `b`'s `on_start` runs on the arm thread,
    // concurrently with the footer flash, so "flash seen ⇒ the marker would exist by now"
    // is not guaranteed, and a `Stopped` row passes under a regression too until the
    // `armed` event lands.
    assert!(
        wait_for_log_count(dir.path(), "added service `grp.b` (parked", 1),
        "Ctrl-R never reloaded the daemon (no parked-add line in the log); last screen:\n{}",
        tui.screen()
    );
    // The reload outcome flashes the verdict summary in the footer (the AC end-to-end over
    // the real socket): adding one service `b` reads `Config reloaded · 1 added`,
    // and its leading span is what the vt100 grid keeps when it truncates to width.
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("1 added")),
        "Ctrl-R never flashed the reload verdict summary in the footer; last screen:\n{}",
        tui.screen()
    );
    // The added service's row appears with its real trigger label — `2h`, which only `b`
    // carries, so this proves full metadata crossed (a blank husk would show no cadence).
    assert!(
        tui.wait_until(BUDGET, |s| s.contains('b') && s.contains("2h")),
        "the client never rendered added service `b` with its `2h` trigger label; \
         last screen:\n{}",
        tui.screen()
    );
    // Parked from the moment of the reload, not after a heartbeat: `b` reads `Stopped`
    // while `a` stays `Idle`, and `b`'s `on_start` — which only runs when armed — never ran.
    // Each badge is read off its own row, keyed on the cadence only that service carries,
    // so a third service in the fixture could not satisfy this by accident.
    assert!(
        tui.wait_until(BUDGET, |s| {
            let row = |cadence: &str, badge: &str| {
                s.lines().any(|l| l.contains(cadence) && l.contains(badge))
            };
            row("2h", "Stopped") && row("1h", "Idle")
        }),
        "the added `b` never rendered `Stopped` beside a still-`Idle` `a`; last screen:\n{}",
        tui.screen()
    );
    assert!(
        !dir.path().join("b.marker").exists(),
        "a reload-added service must not arm: `b`'s init ran; last screen:\n{}",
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

/// `victim` keeps running (an orphan — afkd will not re-arm it), so its row **survives** and the
/// reconcile outcome crossing the split lights the 🪦 orphan marker on that row. This is the state
/// the 🪦 marker was made for, previously invisible to the client.
#[test]
fn top_ctrl_r_orphans_a_removed_running_service() {
    let dir = dir_with_tree(
        "",
        &[("grp", &[hourly("victim"), hourly("keep")].join("\n"))],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("victim") && s.contains("keep")),
        "the client never rendered both services; last screen:\n{}",
        tui.screen()
    );
    // Rewrite the config to drop `victim` (keeping `keep`), then reload. `victim` is still
    // running, so it is orphaned — not dropped — and its row survives on the client.
    rewrite_tree(dir.path(), "", &[("grp", &hourly("keep"))]);

    tui.send(b"\x12");
    // The orphaned service's row survives and lights the 🪦 marker beside its status diamond —
    // asserted on `victim`'s own line, so a glyph anywhere else on the frame cannot satisfy it.
    // The 🪦 on-screen is the render this change added.
    assert!(
        tui.wait_until(BUDGET, |s| row_marked(s, "victim", '🪦')),
        "Ctrl-R never surfaced the removed-but-running service as an orphan; last screen:\n{}",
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

/// **Stopping an orphan drops its row**, live and with no reload behind it. The sibling of
/// [`top_ctrl_r_orphans_a_removed_running_service`]: it stops where the orphan's 🪦 row is
/// standing, and this one presses `x` on it. A tombstoned service that is no longer running is
/// neither configured nor alive, so there is nothing left to show — the daemon broadcasts the
/// out-of-band drop on the stop edge and the row goes, taking one off its group's member set,
/// while the configured siblings merely keep their own rows. Previously the row sat there until
/// the next reload, which may never come. Two siblings, not one, so the group keeps a fan-out
/// (>1 member) after the drop and its confirm modal can name the re-derived member set.
#[test]
fn top_stopping_an_orphan_drops_its_row() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            &[hourly("victim"), hourly("keep"), hourly("spare")].join("\n"),
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    // All three services Idle on the flat board it boots on, with the cursor already on
    // `victim` — the row about to be orphaned (ADR-0066 amendment).
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("grp.victim")
            && s.contains("grp.keep")
            && s.contains("grp.spare")),
        "the client never rendered all three services; last screen:\n{}",
        tui.screen()
    );

    // Orphan it: rewrite the config without `victim` and reload. It keeps running, so its row
    // survives with the 🪦 marker — the state this change starts from.
    rewrite_tree(
        dir.path(),
        "",
        &[("grp", &[hourly("keep"), hourly("spare")].join("\n"))],
    );
    tui.send(b"\x12");
    assert!(
        tui.wait_until(BUDGET, |s| row_marked(s, "victim", '🪦')),
        "the reload never orphaned the removed running service; last screen:\n{}",
        tui.screen()
    );

    // `x` on the orphan sends a wire `Stop`. The daemon settles it and, on that same stop edge,
    // drops it: the row disappears — no reload, no reattach — leaving `keep` and `spare`.
    tui.send(b"x");
    assert!(
        tui.wait_until(BUDGET, |s| !s.contains("victim")
            && !s.contains('🪦')
            && s.contains("grp.keep")
            && s.contains("grp.spare")),
        "stopping the orphan never dropped its row; last screen:\n{}",
        tui.screen()
    );
    // …and the group agrees: its member set lost one. `v` reads the same card set through the
    // other view, so the drop is in the model, not in one render. Every card here is packaged,
    // so row 0 of that tree is the `grp` header: `g` (first) lands the cursor on it, and `x`
    // there raises the fan-out confirm — the surface that states a group op's blast radius, off
    // the same live `selected_targets()` set the keys fan over. It names `keep` and `spare` and
    // counts two, with the dropped `victim` in neither: that is the re-derivation. `n` dismisses
    // it, so nothing reaches the wire.
    tui.send(b"v");
    tui.send(b"g");
    tui.send(b"x");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Stop 2 services?")
            && s.contains("keep")
            && s.contains("spare")
            && !s.contains("victim")),
        "the grouped header never re-derived its member set after the drop; last screen:\n{}",
        tui.screen()
    );
    tui.send(b"n");
    assert!(
        tui.wait_until(BUDGET, |s| !s.contains("Stop 2 services?")),
        "the fan-out confirm never dismissed; last screen:\n{}",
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
        "the daemon drains cleanly after the stop-edge drop"
    );
}

/// A **late attach** lights the 🪦 orphan marker purely from the daemon's snapshot — the
/// orphan-verdict half of the fix. A removed-but-still-**running** service stays in the
/// daemon's seed registry, so the reconcile verdict must be folded into the snapshot entry's
/// durable `orphan` bit or a client attaching *after* the reload draws the running orphan as
/// an ordinary healthy row. The load-bearing assertion is the second attach to the *same*
/// daemon by a client that **never received the live `Meta::Reloaded { orphaned }` broadcast**:
/// its 🪦 row marker can come only from the snapshot. A warm client A is the sentinel that
/// deterministically confirms the reload landed (via the live path) before A detaches, leaving
/// zero clients attached; then a fresh client B proves the durable bit.
#[test]
fn top_late_attach_snapshots_an_orphan() {
    let dir = dir_with_tree(
        "",
        &[("grp", &[hourly("victim"), hourly("keep")].join("\n"))],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    // Warm client A: the sentinel. It attaches at the reload instant, so its 🪦 comes
    // from the live broadcast and confirms the reconcile actually orphaned `victim`.
    let warm = attach_and_wait_for_board(dir.path());
    assert!(
        warm.wait_until(BUDGET, |s| s.contains("victim") && s.contains("keep")),
        "the warm client never rendered both services; last screen:\n{}",
        warm.screen()
    );
    // Rewrite the config to drop `victim` (keeping `keep`), then reload. `victim` is still
    // running, so it is orphaned — not dropped.
    rewrite_tree(dir.path(), "", &[("grp", &hourly("keep"))]);

    warm.send(b"\x12");
    assert!(
        warm.wait_until(BUDGET, |s| row_marked(s, "victim", '🪦')),
        "the warm client never saw the live orphan verdict; last screen:\n{}",
        warm.screen()
    );

    // Detach the sentinel — now zero clients are attached, so no client holds the live orphan
    // broadcast any more.
    warm.send(b"q");
    assert_eq!(
        warm.wait_exit(BUDGET).status.code(),
        Some(0),
        "the warm client detaches with exit 0"
    );

    // The load-bearing half: a fresh client B attaches to the SAME daemon. It never received
    // the orphan broadcast, so its 🪦 can only come from the snapshot's durable
    // bit. Without the fix `victim` snapshots unmarked and this fails (the exact regression).
    let late = attach_and_wait_for_board(dir.path());
    // Read on `victim`'s own row, wherever it sorted: the reload re-sorted the registry into
    // config order (ADR-0066) and an orphan — a name the config no longer holds, so with no
    // config position — sorts after the configured `keep`.
    assert!(
        late.wait_until(BUDGET, |s| row_marked(s, "victim", '🪦')),
        "a late attach never lit the orphan marker from the snapshot; last screen:\n{}",
        late.screen()
    );

    detach_and_drain(late, daemon);
}

/// `Ctrl-R` **marks a changed running service stale** rather than restarting it (ADR-0028
/// cold reload, restored): a running service whose `on_run` body drifts keeps running on its old
/// recipe, the reload stages the new recipe, and the row lights the 🕸️ stale marker ("restart
/// to adopt"). The operator's `r` then re-arms onto the staged recipe and clears the marker.
/// The body edit touches no wire metadata, so the 🕸️ marker is the ONLY signal the reload changed
/// anything about the running row — proving the marker, not an incidental metadata push.
#[test]
fn top_ctrl_r_marks_a_changed_running_service_stale() {
    let dir = dir_with_tree(
        "",
        &[("grp", &[hourly("victim"), hourly("keep")].join("\n"))],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("victim") && s.contains("keep")),
        "the client never rendered both services; last screen:\n{}",
        tui.screen()
    );

    // Rewrite `victim`'s run body only (a stale-only drift — no wire-metadata change), then
    // reload. `victim` is still running, so it is staged + marked stale, never restarted.
    rewrite_tree(
        dir.path(),
        "",
        &[(
            "grp",
            r#"import "core"; import "core:interval"
victim :: service(interval) {
  every 1h

  on_run(run: core.Run) {
    $ echo adopted
  }
}

keep :: service(interval) {
  every 1h

  on_run(run: core.Run) {
    $ true
  }
}
"#,
        )],
    );

    tui.send(b"\x12");
    // The changed service keeps running (its row survives) and lights the 🕸️ marker beside its
    // status diamond — asserted on `victim`'s own line. The 🕸️ on-screen is the render this change
    // added.
    assert!(
        tui.wait_until(BUDGET, |s| row_marked(s, "victim", '🕸')),
        "Ctrl-R never surfaced the changed running service as stale; last screen:\n{}",
        tui.screen()
    );

    // The daemon's own transcript names the same operation as the overlay's 🕸️ note. A log has
    // no `r` to press and often no TUI attached at all, so the line must say what the operator
    // does, not which key does it. The needle omits the (packaged) service name so it pins
    // the clause, not the naming.
    assert!(
        wait_for_log_count(dir.path(), "config changed; staged (restart to adopt)", 1),
        "the daemon never logged the staged-recipe line"
    );
    let log = std::fs::read_to_string(daemon_log(dir.path())).expect("read the daemon transcript");
    assert!(
        !log.contains("press r"),
        "a daemon log line still tells the operator to press a key:\n{log}"
    );

    // Adopt: `r` restarts `victim` onto the staged recipe, which re-arms and clears the marker.
    tui.send(b"r");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("victim") && !s.contains('🕸')),
        "the restart never adopted the staged recipe / cleared the stale marker; last screen:\n{}",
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

/// A **late attach** lights the 🕸️ stale marker purely from the daemon's snapshot — the
/// stale-verdict twin of `top_late_attach_snapshots_an_orphan`. A changed-but-still-**running**
/// service stays in the daemon's seed registry on its old recipe, so the reconcile verdict must
/// be folded into the snapshot entry's durable `stale` bit or a client attaching *after* the
/// reload draws it as an ordinary healthy row. The load-bearing assertion is the second attach
/// by a client that **never received the live `Meta::Reloaded { stale }` broadcast**: its
/// 🕸️ row marker can come only from the snapshot. Warm client A is the sentinel.
#[test]
fn top_late_attach_snapshots_a_stale_service() {
    let dir = dir_with_tree(
        "",
        &[("grp", &[hourly("victim"), hourly("keep")].join("\n"))],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    // Warm client A: the sentinel. Its 🕸️ comes from the live broadcast and confirms the
    // reconcile actually marked `victim` stale before A detaches.
    let warm = attach_and_wait_for_board(dir.path());
    assert!(
        warm.wait_until(BUDGET, |s| s.contains("victim") && s.contains("keep")),
        "the warm client never rendered both services; last screen:\n{}",
        warm.screen()
    );

    // Rewrite `victim`'s run body only (a stale-only drift), then reload.
    rewrite_tree(
        dir.path(),
        "",
        &[(
            "grp",
            r#"import "core"; import "core:interval"
victim :: service(interval) {
  every 1h

  on_run(run: core.Run) {
    $ echo adopted
  }
}

keep :: service(interval) {
  every 1h

  on_run(run: core.Run) {
    $ true
  }
}
"#,
        )],
    );

    warm.send(b"\x12");
    assert!(
        warm.wait_until(BUDGET, |s| row_marked(s, "victim", '🕸')),
        "the warm client never saw the live stale verdict; last screen:\n{}",
        warm.screen()
    );

    // Detach the sentinel — now zero clients hold the live stale broadcast.
    warm.send(b"q");
    assert_eq!(
        warm.wait_exit(BUDGET).status.code(),
        Some(0),
        "the warm client detaches with exit 0"
    );

    // The load-bearing half: a fresh client B attaches to the SAME daemon. It never received the
    // stale broadcast, so its 🕸️ can only come from the snapshot's durable bit.
    let late = attach_and_wait_for_board(dir.path());
    assert!(
        late.wait_until(BUDGET, |s| row_marked(s, "victim", '🕸')),
        "a late attach never lit the stale marker from the snapshot; last screen:\n{}",
        late.screen()
    );

    detach_and_drain(late, daemon);
}

/// `Ctrl-R` **drops** a removed-and-not-running service: its row vanishes from a live client
/// (the `dropped` verdict half) **and** stays gone for a client that attaches *after* the
/// reload (the snapshot-prune half — the daemon retains the dropped name out of its seed
/// registry, so a re-seed cannot resurrect the ghost). A daemon runs an autostart `keep`
/// plus a parked (`autostart false`, never armed ⇒ not running ⇒ *dropped*, not *orphaned*)
/// `ghost`. The load-bearing assertion is the **late second attach** to the *same* daemon:
/// the daemon's registry is what a re-seed reads, and a naive live-event-only fix leaves the
/// ghost there. (A daemon *restart* is ghost-free by construction — the new daemon seeds its
/// registry from the post-edit config — so the trailing restart-reconnect is an end-to-end
/// consistency check, not the prune guard.)
#[test]
fn top_ctrl_r_drops_a_removed_stopped_service() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "core"; import "core:interval"
keep :: service(interval) {
  every 1h

  on_run(run: core.Run) {
    $ true
  }
}

ghost :: service(interval) {
  every 1h

  autostart false

  on_run(run: core.Run) {
    $ true
  }
}
"#,
        )],
    );

    let daemon1 = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("keep") && s.contains("ghost")),
        "the client never rendered both services; last screen:\n{}",
        tui.screen()
    );

    // Rewrite the config to drop `ghost` (keeping `keep`), then reload. `ghost` is parked
    // (not running), so it is dropped — not orphaned — and its row is pulled from the client.
    rewrite_tree(dir.path(), "", &[("grp", &hourly("keep"))]);

    tui.send(b"\x12");
    // The live half: the dropped service's row vanishes while `keep` survives.
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("keep") && !s.contains("ghost")),
        "Ctrl-R never dropped the removed-and-stopped service's row; last screen:\n{}",
        tui.screen()
    );

    // The snapshot-prune half (load-bearing): a *second* client attaching to the SAME daemon
    // after the reload seeds from the daemon's registry — which the prune emptied of `ghost`.
    // Without the retain this re-seeds the ghost row straight back (the exact regression a
    // live-event-only fix leaks).
    let late = attach_and_wait_for_board(dir.path());
    assert!(
        late.wait_until(BUDGET, |s| s.contains("keep") && !s.contains("ghost")),
        "a late attach re-seeded the pruned-away ghost row; last screen:\n{}",
        late.screen()
    );
    late.send(b"q");
    assert_eq!(
        late.wait_exit(BUDGET).status.code(),
        Some(0),
        "the late client detaches with exit 0"
    );

    // End-to-end consistency: drain the daemon away, let the first client show its
    // reconnecting overlay, restart the daemon, and confirm the reconnect still shows `keep`
    // and never `ghost`.
    signal_child(&daemon1, libc::SIGINT);
    let out1 = wait_or_kill(daemon1, BUDGET);
    assert_eq!(
        out1.status.code(),
        Some(0),
        "the first daemon drains cleanly on SIGINT; stderr=\n{}",
        String::from_utf8_lossy(&out1.stderr)
    );
    assert!(
        tui.wait_until(BUDGET, |s| s.to_lowercase().contains("reconnecting")),
        "the client never showed the reconnecting overlay; last screen:\n{}",
        tui.screen()
    );

    let daemon2 = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the second daemon never re-bound the control socket"
    );
    // A reconnect reseeds a fresh model, which re-boots the flat board (ADR-0066 amendment), so
    // the service row is on screen the moment the banner clears.
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("keep")
            && !s.contains("ghost")
            && !s.to_lowercase().contains("reconnecting")),
        "the client never re-attached ghost-free after the restart; last screen:\n{}",
        tui.screen()
    );

    detach_and_drain(tui, daemon2);
}

/// `Ctrl-R` **re-namespacing** a running service is a genuine identity change over the wire
/// (ADR-0072: the namespace is semantic identity). A daemon runs one autostart
/// `service(interval)` `every 1h` service `alpha.svc`; the client attaches and renders it beneath
/// the `alpha` header. The on-disk config is rewritten to `omega.svc` — a **different** qualified
/// name — and `Ctrl-R` is sent: the reconcile does not silently move the row, it **orphans** the
/// vanished `alpha.svc` (the 🪦 marker lights, the old row survives because the process keeps
/// running) and **adds** `omega.svc` under a fresh `omega` header.
///
/// Over the wire this is also the proof that a member row renders only its **leaf**: the
/// namespace lives on the header, so the screen never spells `alpha.svc`/`omega.svc` out —
/// the two `svc` rows are told apart by the header they hang under (and the 🪦 on the orphan).
#[test]
fn top_ctrl_r_re_namespaces_a_running_service() {
    let dir = dir_with_tree("", &[("alpha", &hourly("svc"))]);

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    // The leaf-only member spelling lives in the grouped tree, so flip out of the flat board
    // (ADR-0066 amendment); the boot seed opens the `alpha` header for free.
    tui.send(b"v");
    // `g` parks the cursor on the header row. No surface spells a selection's qualified name
    // any more, so the whole-screen negatives below are unconditional — the keypress stays
    // because it is also what parks the cursor for the reload that follows.
    tui.send(b"g");
    // `alpha.svc` settles Idle beneath its `alpha` package header — as a connector-indented
    // `svc` leaf row spelling only its leaf, the header alone carrying the namespace. Both halves
    // are one wait: the flat board this client booted on satisfies neither, so a scrape mid-flip
    // cannot pass either.
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("📦 alpha")
            && s.contains("Idle")
            && !s.contains("alpha.svc")
            && s.lines().any(
                |l| l.contains("svc") && (l.contains("├─") || l.contains("└─"))
            )),
        "the client never rendered `svc` Idle as a leaf under the `alpha` group; last screen:\n{}",
        tui.screen()
    );

    // Rewrite the config to re-namespace `svc` from `alpha` to `omega`, then reload. The
    // namespace is part of the service's qualified identity, so this is not a metadata tweak
    // to one service — it removes `alpha.svc` and introduces `omega.svc`.
    rewrite_tree(dir.path(), "", &[("omega", &hourly("svc"))]);

    tui.send(b"\x12");
    // The re-namespace crosses the reload: the new `omega` header appears and the vanished
    // `alpha.svc` lights the 🪦 orphan marker (it keeps running, so its row survives).
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("omega") && s.contains("🪦")),
        "Ctrl-R never re-namespaced svc (no omega header + 🪦 orphan); last screen:\n{}",
        tui.screen()
    );
    // Expand every group to reveal the re-added `svc` connector-indented under its new
    // header — the added half of the identity change. Both namespaces now hold a `svc` leaf
    // row (the 🪦 orphan under `alpha`, the fresh one under `omega`), and neither spells its
    // namespace out on the row: the header above it does.
    tui.send(b"L");
    assert!(
        tui.wait_until(BUDGET, |s| s
            .lines()
            .filter(|l| l.contains("svc") && (l.contains("├─") || l.contains("└─")))
            .count()
            == 2),
        "the re-added `svc` never rendered beside the orphan under `omega`; last screen:\n{}",
        tui.screen()
    );
    assert!(
        !tui.screen().contains("omega.svc") && !tui.screen().contains("alpha.svc"),
        "a member row repeats its group's namespace; last screen:\n{}",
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

/// ADR-0066 (as amended by ADR-0072) over the wire: a service in package main renders at
/// the **top level** of the tree — no header above it, no `├─`/`└─` connector, its icon in the
/// same column as a group header's folder icon — a peer of the group headers. Its packaged
/// sibling still renders under its own `📦 chores` header. The top-level row is a real,
/// actionable service: selecting it and sending `x` stops only it, leaving the grouped sibling
/// `Idle` (it is its own target, not a group).
#[test]
fn top_bare_service_renders_at_the_top_level() {
    let dir = dir_with_tree(&hourly("nightly"), &[("chores", &hourly("groomed"))]);

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    // The header/top-level-peer geometry lives in the grouped tree, so flip out of the flat board
    // (ADR-0066 amendment); the boot seed opens the `chores` header for free.
    tui.send(b"v");
    // `groomed` settles under its `chores` header; `nightly` settles at the top level (a row in
    // package main is always visible — it has no header to collapse). The `📦` needle is what
    // distinguishes the grouped board from the flat one this client booted on.
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("📦 chores")
            && s.contains("groomed")
            && s.contains("nightly")
            && s.matches("Idle").count() >= 2),
        "the client never rendered both services Idle; last screen:\n{}",
        tui.screen()
    );

    // The top-level `nightly` row leads with its icon in the *group-icon* column — aligned with
    // the `chores` header's folder icon, since both sit at the top of the hierarchy — while the
    // grouped `groomed` is connector-indented one step further under `chores`. No synthetic
    // `(ungrouped)` bucket survives.
    let screen = tui.screen();
    assert!(
        !screen.contains("(ungrouped)"),
        "a synthetic `(ungrouped)` bucket rendered; last screen:\n{screen}"
    );
    let nightly_line = screen
        .lines()
        .find(|l| l.contains("nightly"))
        .expect("a nightly row");
    assert!(
        // The icon, then a single space, then the name — an unmarked row (no orphan/stale)
        // reserves nothing for the reconcile marker.
        nightly_line.trim_start().starts_with("🔹 nightly"),
        "the top-level `nightly` row lost its icon+name shape; line: {nightly_line:?}"
    );
    // The ungrouped service's diamond and the group header's folder icon
    // land in the same display column. Derived off the scraped rows, so it can never drift from
    // the const that owns the indent.
    let chores_line = screen
        .lines()
        .find(|l| l.contains("chores"))
        .expect("a chores header row");
    use unicode_width::UnicodeWidthStr;
    let icon_col = |line: &str, icon: &str| -> usize {
        let byte = line
            .find(icon)
            .unwrap_or_else(|| panic!("no {icon} on {line:?}"));
        UnicodeWidthStr::width(&line[..byte])
    };
    assert_eq!(
        icon_col(nightly_line, "🔹"),
        icon_col(chores_line, "📦"),
        "the ungrouped service's icon is not aligned with the group header's icon;\n\
         nightly: {nightly_line:?}\nchores:  {chores_line:?}"
    );
    assert!(
        !nightly_line.contains("├─") && !nightly_line.contains("└─"),
        "the top-level `nightly` row carries a tree connector; line: {nightly_line:?}"
    );
    let groomed_line = screen
        .lines()
        .find(|l| l.contains("groomed"))
        .expect("a groomed row");
    assert!(
        groomed_line.contains("├─") || groomed_line.contains("└─"),
        "the grouped `groomed` row lost its tree connector; line: {groomed_line:?}"
    );

    // Select the top-level `nightly` row and `x` it. Only `nightly` settles `Stopped` — it is its
    // own service target, not a group. `g` re-seats the cursor on row 0 (the `chores` header,
    // whatever the flat boot cursor left behind) and two `j` step down past `groomed`.
    tui.send(b"g");
    tui.send(b"j");
    tui.send(b"j");
    tui.send(b"x");
    assert!(
        tui.wait_until(BUDGET, |s| {
            let nightly_stopped = s
                .lines()
                .any(|l| l.contains("nightly") && l.contains("Stopped"));
            let groomed_idle = s
                .lines()
                .any(|l| l.contains("groomed") && l.contains("Idle"));
            nightly_stopped && groomed_idle
        }),
        "`x` on the top-level row did not stop only `nightly`; last screen:\n{}",
        tui.screen()
    );

    detach_and_drain(tui, daemon);
}

/// ADR-0066/ADR-0072 regression: a reload that **adds** a packaged service must land it under
/// its package header, **not** at the top level. The `ServiceEvent::Added` event carries the
/// added service's real group (its package), so an empty group (top level) only ever comes
/// from a service in **package main** — never a reconcile gap. A daemon runs `grp.alpha`;
/// the config is rewritten to add `grp.bravo`; `Ctrl-R` adds it, and the client renders `bravo`
/// connector-indented under the same `grp` header — never at the top level.
#[test]
fn top_reload_added_service_lands_under_its_header_not_top_level() {
    let dir = dir_with_tree("", &[("grp", &hourly("alpha"))]);

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    // The header geometry lives in the grouped tree, so flip out of the flat board (ADR-0066
    // amendment); the boot seed opens the `grp` header for free.
    tui.send(b"v");
    // `alpha` settles under its `grp` package header (a connectored member).
    assert!(
        tui.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("alpha") && (l.contains("├─") || l.contains("└─")))),
        "the client never rendered `alpha` under a group header; last screen:\n{}",
        tui.screen()
    );

    // Add `bravo` (same `grp` package ⇒ the same bucket) and reload.
    rewrite_tree(
        dir.path(),
        "",
        &[("grp", &[hourly("alpha"), hourly("bravo")].join("\n"))],
    );

    tui.send(b"\x12");
    // The reload-added `bravo` lands under the `grp` header, connector-indented — the
    // `Added` event carried its real group (package), so it is never hoisted to the top level. The
    // header stays expanded across the reload fold (within-session persistence, ADR-0066),
    // so `bravo` shows connectored without a fresh expand.
    assert!(
        tui.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("bravo") && (l.contains("├─") || l.contains("└─")))),
        "the reload-added `bravo` never rendered under its group header; last screen:\n{}",
        tui.screen()
    );
    assert!(
        !tui.screen().contains("(ungrouped)"),
        "the reload-added service hoisted into a synthetic `(ungrouped)` bucket; last screen:\n{}",
        tui.screen()
    );

    detach_and_drain(tui, daemon);
}

/// ADR-0066 regression: a reload that adds services must land them at their **config
/// position**, not appended past everything the boot seed knew. This drives the whole
/// producer chain from the config file — the daemon reads the post-reload config order off
/// its freshly-built `Config`, ships it on `Meta::Reloaded`, and the client normalizes its
/// cards against it — so a hand-fed order list could not stand in. A daemon runs a bare `zeta`
/// and the `workshop` package; the config is rewritten to add a whole new `lunchbox` package
/// **and** a bare `notices` declared before `zeta`, and after `Ctrl-R` the rows read in config
/// order rather than with the additions tacked on the end. A v2 config's order is its packages
/// by name — `main` among them — then declaration order within each (the loader's walk in
/// `crates/lang/src/ir/build.rs`), so both additions land *above* rows the boot seed already
/// had: `lunchbox.develop`, `notices`, `zeta`, `workshop.build`.
#[test]
fn top_reload_added_service_lands_at_its_config_position() {
    let dir = dir_with_tree(&hourly("zeta"), &[("workshop", &hourly("build"))]);

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("workshop") && s.contains("zeta")),
        "the client never rendered the boot config; last screen:\n{}",
        tui.screen()
    );

    // Insert a whole new package *and* a bare service before `zeta`.
    rewrite_tree(
        dir.path(),
        &[hourly("notices"), hourly("zeta")].join("\n"),
        &[
            ("workshop", &hourly("build")),
            ("lunchbox", &hourly("develop")),
        ],
    );

    tui.send(b"\x12");
    // The board boots flat (ADR-0066 amendment), so every service is a row of its own and none
    // hides under a collapsed header. Appended additions would sit below `workshop.build`.
    let row = |s: &str, name: &str| s.lines().position(|l| l.contains(name));
    assert!(
        tui.wait_until(BUDGET, |s| {
            match (
                row(s, "lunchbox.develop"),
                row(s, "notices"),
                row(s, "zeta"),
                row(s, "workshop.build"),
            ) {
                (Some(l), Some(n), Some(z), Some(v)) => l < n && n < z && z < v,
                _ => false,
            }
        }),
        "the reload-added group and service did not land at their config position; last \
         screen:\n{}",
        tui.screen()
    );

    detach_and_drain(tui, daemon);
}

/// A daemon runs service `a`; the client attaches; the on-disk config is rewritten to a
/// garbage tree and `Ctrl-R` is sent. The daemon rejects the build, keeps the last-good
/// config running, and broadcasts the fault — which lands in the client footer as `Reload
/// failed`. The daemon still drains cleanly (exit 0), proving the last-good config stayed
/// active through the rejected reload.
#[test]
fn top_ctrl_r_flashes_a_malformed_config_fault() {
    let dir = dir_with_tree("", &[("grp", &hourly("a"))]);

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("a") && s.contains("Idle")),
        "the client never rendered service `a` as Idle; last screen:\n{}",
        tui.screen()
    );

    // Rewrite the config to a malformed tree, then reload: the build fails, last-good stays.
    write_sibling(
        dir.path(),
        "grp/grp.afkd",
        "import \"core:interval\"\n\na :: service(interval) { this is not valid",
    );

    tui.send(b"\x12");
    // The rejected reload flashes the fault in the footer (`Reload failed` sorts first, so it
    // survives width truncation), rather than silently keeping the last-good config.
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Reload failed")),
        "Ctrl-R never flashed the reload fault in the footer; last screen:\n{}",
        tui.screen()
    );

    tui.send(b"q");
    assert_eq!(
        tui.wait_exit(BUDGET).status.code(),
        Some(0),
        "the client detaches with exit 0"
    );
    signal_child(&daemon, libc::SIGINT);
    // The daemon drains cleanly: the malformed reload kept the last-good config running.
    assert_eq!(
        wait_or_kill(daemon, BUDGET).status.code(),
        Some(0),
        "the daemon drains cleanly on the last-good config after a rejected reload"
    );
}

/// The headline AC end-to-end: `afkd top` **survives a daemon restart**. A daemon runs one
/// autostart `service(interval)` `every 1h` service; the client attaches and renders it `Idle`. The
/// daemon is then SIGINT-drained away (its socket released) — and the client does **not**
/// exit: it holds the TUI and shows the disconnected overlay (`reconnecting`). A second daemon
/// rebinds the same `HOME` socket, and the client re-attaches (full handshake, proto
/// re-checked) and resumes — the overlay clears while the `svc` row is back to `Idle`, an
/// observable only a fresh reconnect+reseed can produce (proving it never died while detached).
///
/// Ordering matters: the first daemon must be fully reaped (its run-lock released) **before**
/// the second spawns, else the second refuses to start.
#[test]
fn top_survives_a_daemon_restart_and_resumes() {
    let dir = dir_with_tree("", &[("grp", &hourly("svc"))]);

    let daemon1 = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the first daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("svc") && s.contains("Idle")),
        "the client never rendered the svc row as Idle; last screen:\n{}",
        tui.screen()
    );

    // Drain the first daemon away (SIGINT → graceful drain, exit 0, socket released), then
    // fully reap it so its run-lock is free before the second daemon spawns.
    signal_child(&daemon1, libc::SIGINT);
    let out1 = wait_or_kill(daemon1, BUDGET);
    assert_eq!(
        out1.status.code(),
        Some(0),
        "the first daemon drains cleanly on SIGINT; stderr=\n{}",
        String::from_utf8_lossy(&out1.stderr)
    );

    // The client does NOT exit on the lost connection: it holds the TUI and shows the
    // disconnected overlay (proving "does not exit" + "shows a disconnected state").
    assert!(
        tui.wait_until(BUDGET, |s| s.to_lowercase().contains("reconnecting")),
        "the client never showed the disconnected/reconnecting overlay; last screen:\n{}",
        tui.screen()
    );

    // A second daemon rebinds the same-HOME socket.
    let daemon2 = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the second daemon never re-bound the control socket"
    );

    // The client re-attaches and resumes: the overlay clears — reachable only via a fresh
    // reconnect+reseed (the cleared overlay is what proves the resume). The reseed re-boots the
    // flat board (ADR-0066 amendment), so the service row is there with no key.
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("svc")
            && s.contains("Idle")
            && !s.to_lowercase().contains("reconnecting")),
        "the client never re-attached and resumed after the restart; last screen:\n{}",
        tui.screen()
    );

    detach_and_drain(tui, daemon2);
}

/// The selection bar **survives the whole restart window**. A daemon's drain edge broadcasts
/// `Meta::Quitting`, which the client folds — and then the socket drops and the client redraws
/// that frozen, still-`Quitting` board for however long the restart takes (a self-update: many
/// seconds). Quitting suppresses the bar in no connectivity state, so the operator keeps their
/// cursor on the last-known board instead of watching the highlight blank for the restart's
/// duration.
///
/// Selection is style-only, so this reads the vt100 attributes via `selection_bar_rows()`
/// rather than the screen text. The board is deliberately rich: a v2 name is ASCII (lang-v2
/// §2.4), so the wide cells ride in each service's `icon` — a wide emoji before the name — and
/// the third name is long, so the captured bar row is a real multi-cell row, not a short ASCII
/// placeholder.
#[test]
fn top_keeps_the_selection_bar_across_a_daemon_restart() {
    let dir = dir_with_tree(
        r#"import "core"; import "core:interval"
deploy_svc :: service(interval) {
  every 1h

  icon "🈶"

  on_run(run: core.Run) {
    $ true
  }
}

cafe_nee_sync :: service(interval) {
  every 1h

  icon "☕"

  on_run(run: core.Run) {
    $ true
  }
}

a_very_long_service_name_that_fills_the_row :: service(interval) {
  every 1h

  on_run(run: core.Run) {
    $ true
  }
}
"#,
        &[],
    );

    let daemon1 = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the first daemon never bound its control socket"
    );

    // All three services are in package main ⇒ top-level rows with no group header to expand;
    // the board renders on attach.
    let tui = spawn_captured(dir.path(), &["top"]);
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("deploy_svc") && s.contains("Idle")),
        "the client never rendered the board; last screen:\n{}",
        tui.screen()
    );

    // Move the cursor off the boot selection (the first top-level row) onto the middle service
    // row, so the bar under test sits on real content.
    tui.send(b"j");
    let before = tui
        .wait_for_selection(BUDGET, |rows| {
            rows.first().is_some_and(|r| r.contains("cafe_nee_sync"))
        })
        .unwrap_or_else(|rows| {
            panic!(
                "the selection bar never landed on the cafe_nee_sync row; bars={rows:?}, screen:\n{}",
                tui.screen()
            )
        });

    // Drain the first daemon away, then fully reap it so its run-lock is free.
    signal_child(&daemon1, libc::SIGINT);
    let out1 = wait_or_kill(daemon1, BUDGET);
    assert_eq!(
        out1.status.code(),
        Some(0),
        "the first daemon drains cleanly on SIGINT; stderr=\n{}",
        String::from_utf8_lossy(&out1.stderr)
    );

    // Wait for the exact combination the fix targets: the client folded the drain edge
    // (`Quitting`) *and* lost the socket (the `reconnecting` overlay). Pinning both is what
    // makes this a fail-on-revert rather than a test a never-quitting client could pass.
    assert!(
        tui.wait_until(BUDGET, |s| s.to_lowercase().contains("reconnecting")
            && s.contains("Quitting")),
        "the client never showed the drain edge behind the reconnecting overlay; last screen:\n{}",
        tui.screen()
    );

    // The frozen board still highlights the same row — this is the assertion that fails on
    // the unfixed tree, where `is_quitting()` alone blanked the bar. The row's *text* is not
    // the same string: the drain moved the service `Idle` → `Stopped` and cleared its next
    // run, so the assertion is on which row carries the bar, not on frozen bytes.
    let after = tui.selection_bar_rows();
    assert!(
        after.len() == 1 && after[0].contains("cafe_nee_sync"),
        "the selection bar vanished from (or moved on) the frozen board: before={before:?} \
         after={after:?}; screen:\n{}",
        tui.screen()
    );

    // A second daemon rebinds the same-HOME socket; the reseed brings back a fresh board
    // (`selected = 0`) that carries a bar again.
    let daemon2 = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the second daemon never re-bound the control socket"
    );
    assert!(
        tui.wait_until(BUDGET, |s| !s.to_lowercase().contains("reconnecting")
            && s.contains("deploy_svc")),
        "the client never re-attached; last screen:\n{}",
        tui.screen()
    );
    tui.wait_for_selection(BUDGET, |rows| !rows.is_empty())
        .unwrap_or_else(|rows| {
            panic!(
                "the reseeded board carries no selection bar; bars={rows:?}, screen:\n{}",
                tui.screen()
            )
        });

    detach_and_drain(tui, daemon2);
}

/// The selection bar on a **connected** drain — the situation on a real `afkd top`: a daemon wedged in Phase-2 drain by an in-flight run (which a stuck service can
/// hold for an hour) with a client attached to it, live. The board is fully populated and still
/// navigable — info, the run view, scrolling and filtering are all cursor-driven while the
/// *control* verbs are refused — so the bar must keep tracking the cursor.
///
/// Both services are in package main so their rows sit at the top level, on-grid without
/// expanding, and both rows are adversarial (a wide emoji `icon` on each, since a v2 name is
/// ASCII, and one long name) so the captured bar row is a real multi-cell row. Selection is
/// style-only, so this reads the vt100 attributes via `selection_bar_rows()`, not the text.
#[test]
fn top_keeps_the_selection_bar_on_a_connected_drain() {
    let dir = dir_with_tree(
        r#"import "core"; import "core:interval"
deploy_svc :: service(interval) {
  every 100ms

  icon "🈶"

  on_run(run: core.Run) {
    $ touch drain.sentinel; sleep 300
  }
}

cafe_nee_sync_service :: service(interval) {
  every 1h

  icon "☕"

  on_run(run: core.Run) {
    $ true
  }
}
"#,
        &[],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );
    // The run is in flight (its first step touched the sentinel; the second blocks), so the
    // drain below lingers in Phase 2 for the whole window.
    assert!(
        wait_for(&dir.path().join("drain.sentinel"), BUDGET),
        "the blocking run never started"
    );

    // SIGTERM puts the daemon into its drain; the client attaches to it mid-drain.
    signal_child(&daemon, libc::SIGTERM);
    let tui = spawn_captured(dir.path(), &["top"]);
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Quitting")
            && s.contains("deploy_svc")
            && !s.to_lowercase().contains("reconnecting")),
        "the client never rendered a CONNECTED quitting board; last screen:\n{}",
        tui.screen()
    );

    // The boot selection is the first top-level row, and it carries the bar — the assertion
    // that fails on the unfixed tree, where a connected drain blanked it.
    let before = tui
        .wait_for_selection(BUDGET, |rows| {
            rows.len() == 1 && rows[0].contains("deploy_svc")
        })
        .unwrap_or_else(|rows| {
            panic!(
                "the connected drain draws no selection bar on the first row; bars={rows:?}, \
                 screen:\n{}",
                tui.screen()
            )
        });

    // …and moving the cursor moves the bar, mid-drain.
    tui.send(b"j");
    tui.wait_for_selection(BUDGET, |rows| {
        rows.len() == 1 && rows[0].contains("cafe_nee_sync_service")
    })
    .unwrap_or_else(|rows| {
        panic!(
            "the bar never followed the cursor on the draining board: before={before:?} \
             bars={rows:?}, screen:\n{}",
            tui.screen()
        )
    });

    tui.send(b"q");
    assert_eq!(
        tui.wait_exit(BUDGET).status.code(),
        Some(0),
        "the client detaches with exit 0, leaving the daemon draining"
    );
    // A second interrupt forces the wedged run down so the daemon exits (forced → 130) and
    // neither it nor its `sleep 300` child leaks.
    signal_child(&daemon, libc::SIGTERM);
    assert_eq!(
        wait_or_kill(daemon, BUDGET).status.code(),
        Some(130),
        "a second interrupt forces the drain and the daemon exits 130"
    );
}

/// A single autostart `service(interval)` `every 1h` service — settles `Idle`, never runs — the
/// minimal config for the version-skew round-trip tests, which only read the header row.
fn one_service_config() -> tempfile::TempDir {
    dir_with_tree("", &[("grp", &hourly("svc"))])
}

/// The daemon's reported version is `env!("CARGO_PKG_VERSION")` baked at compile time, and
/// e2e spawns the daemon + client from the **same** binary — so they always match and the
/// skew display (`afkd {daemon} · top {client} ·`, shown only when they differ) is dark. A
/// daemon spawned with `AFKD_DAEMON_VERSION=9.9.9` reports 9.9.9 on the wire while the client
/// keeps its real baked version C, so the client stamps `model.version=9.9.9` and renders both
/// the primary `afkd 9.9.9` token AND the `top {C}` skew segment — proving daemon≠client is
/// surfaced end to end, not hidden. Needles are bracket-free per the e2e_top scrape convention.
#[test]
fn top_renders_a_version_skew_on_a_daemon_client_diff() {
    let dir = one_service_config();

    let daemon = spawn_headless_with_env(dir.path(), &[], &[("AFKD_DAEMON_VERSION", "9.9.9")]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = spawn_captured(dir.path(), &["top"]);
    let client = env!("CARGO_PKG_VERSION");
    assert!(
        tui.wait_until(BUDGET, |s| s
            .contains(&format!("afkd 9.9.9 · top {client} · "))),
        "the header never showed the daemon's 9.9.9 as primary with the top {client} skew \
         segment; last screen:\n{}",
        tui.screen()
    );

    detach_and_drain(tui, daemon);
}

/// The operator's regression, reproduced end to end: a still-running `afkd top` must adopt the
/// **new** daemon's version after a reconnect, not keep showing the old one. Start a daemon at
/// `AFKD_DAEMON_VERSION=9.9.9`, confirm the header reads 9.9.9, drain it away (the client shows
/// the reconnecting overlay), then restart at `AFKD_DAEMON_VERSION=8.8.8` on the same HOME. On
/// re-attach the reseed re-stamps `model.version` from the fresh `Welcome`, so the header flips
/// to `afkd 8.8.8` — NOT still 9.9.9, and NOT the client's baked build. The three-way spread
/// (9.9.9 daemon, 8.8.8 daemon, C client) means no single version sticking can pass it.
#[test]
fn top_adopts_the_new_daemon_version_after_a_reconnect() {
    let dir = one_service_config();

    let daemon1 = spawn_headless_with_env(dir.path(), &[], &[("AFKD_DAEMON_VERSION", "9.9.9")]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the first daemon never bound its control socket"
    );

    let tui = spawn_captured(dir.path(), &["top"]);
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("afkd 9.9.9 · ")),
        "the header never showed the first daemon's 9.9.9; last screen:\n{}",
        tui.screen()
    );

    // Drain the first daemon (SIGINT → graceful drain, exit 0, socket released), then fully
    // reap it so its run-lock is free before the second daemon rebinds the same-HOME socket.
    signal_child(&daemon1, libc::SIGINT);
    let out1 = wait_or_kill(daemon1, BUDGET);
    assert_eq!(
        out1.status.code(),
        Some(0),
        "the first daemon drains cleanly on SIGINT; stderr=\n{}",
        String::from_utf8_lossy(&out1.stderr)
    );

    // The client holds the TUI over the lost connection and shows the reconnecting overlay.
    assert!(
        tui.wait_until(BUDGET, |s| s.to_lowercase().contains("reconnecting")),
        "the client never showed the reconnecting overlay; last screen:\n{}",
        tui.screen()
    );

    // A second daemon rebinds the socket, reporting a *different* version.
    let daemon2 = spawn_headless_with_env(dir.path(), &[], &[("AFKD_DAEMON_VERSION", "8.8.8")]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the second daemon never re-bound the control socket"
    );

    // The overlay clears and the header adopts the *new* daemon's 8.8.8 — the regression.
    assert!(
        tui.wait_until(BUDGET, |s| !s.to_lowercase().contains("reconnecting")
            && s.contains("afkd 8.8.8 · ")),
        "the header never flipped to the reconnected daemon's 8.8.8; last screen:\n{}",
        tui.screen()
    );

    detach_and_drain(tui, daemon2);
}

/// The equal-version case must render **no** skew segment, so the diff tests above aren't
/// vacuous: a matched (no-override) daemon + client report the same version C, so the header
/// is the plain `afkd {C} ·` prefix with no `top` segment. Scoped to header row 0 (mirroring
/// the shell.rs unit test) so the word "top" elsewhere on the 40-row grid can't false-hit.
#[test]
fn top_renders_no_skew_segment_when_versions_match() {
    let dir = one_service_config();

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = spawn_captured(dir.path(), &["top"]);
    let client = env!("CARGO_PKG_VERSION");
    assert!(
        tui.wait_until(BUDGET, |s| s.lines().next().is_some_and(|row0| row0
            .starts_with(&format!("afkd {client} · "))
            && !row0.contains(" top "))),
        "the matched header never rendered the plain prefix without a skew segment; last \
         screen:\n{}",
        tui.screen()
    );

    detach_and_drain(tui, daemon);
}

/// The shared teardown for every ported render case: the client `q` **detaches** (exit 0),
/// and the daemon — a pure observer's quit never touches it — still drains cleanly on
/// SIGINT (exit 0). Every render port ends here, mirroring the interactive suite's
/// `q`-and-exit-0 tail split across the client/server boundary.
fn detach_and_drain(tui: CapturedTui, daemon: Daemon) {
    tui.send(b"q");
    assert_eq!(
        tui.wait_exit(BUDGET).status.code(),
        Some(0),
        "the client detaches with exit 0"
    );
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly (exit 0), unaffected by the client's detach; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The `t` on-demand run over the wire (from `interactive_trigger_key_runs_a_none_service_
/// once`): a `service(manual)` arms `Idle`, advertises the `t run now` footer hint
/// (rendered client-side from the selected card), and runs nothing on its own — `runs.log`
/// is absent. `can_run()` is `Idle`, so `t` is a real wire `Run`: the daemon runs
/// `on_trigger` once, the log appears, and over a bounded window it never grows past one line
/// (a `manual` service does not rerun).
#[test]
fn top_trigger_key_runs_a_manual_service_once() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "core"; import "core:manual"
svc :: service(manual) {
  on_run(run: core.Run) {
    $ echo ran >> runs.log
  }
}
"#,
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    let log = dir.path().join("runs.log");
    // The board boots flat with the cursor on the one service (ADR-0066 amendment), so the per-service `t run now` footer hint is up with no navigation step.

    // The `manual` service arms `Idle` and advertises `t run now` (the selected member), but
    // runs nothing on its own: the log must not exist yet.
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Idle") && s.contains("t run now")),
        "svc never armed Idle with the `t run now` hint; last screen:\n{}",
        tui.screen()
    );
    assert!(
        !log.exists(),
        "a `manual` service ran without `t` (runs.log exists); last screen:\n{}",
        tui.screen()
    );

    // `t` → wire `Run` → daemon runs `on_trigger` once: the log appears.
    tui.send(b"t");
    assert!(
        wait_for(&log, BUDGET),
        "`t` never ran the `manual` service over the wire (runs.log absent); last screen:\n{}",
        tui.screen()
    );

    // Exactly one run, and the `manual` service does not rerun: over a bounded window the
    // line count never exceeds one, and settles at exactly one.
    let lines = || {
        std::fs::read_to_string(&log)
            .map(|s| s.lines().count())
            .unwrap_or(0)
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    while std::time::Instant::now() < deadline {
        assert!(
            lines() <= 1,
            "a `manual` service reran without `t`: {} lines",
            lines()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(lines(), 1, "one `t` produces exactly one run");

    detach_and_drain(tui, daemon);
}

/// The group-`t` run-confirm Proof (ADR-0026): a `t` on a group of >1 idle member
/// no longer runs on the first press — it opens a confirm modal naming exactly the services it
/// is about to run, and only `y` releases the fan-out. Two `service(manual)` services share
/// the `grp` package; `g` selects the header, `t` raises the modal (`Run 2 services?`, both names)
/// and **neither** log exists yet (the first `t` wrote nothing); `y` runs both and the daemon
/// runs each once (both logs appear). Proves the gate lives shell-side — an unconfirmed
/// multi-service run never reaches the wire — end to end. Detaches cleanly (exit 0) and the
/// daemon drains on SIGINT.
#[test]
fn top_group_t_confirms_then_runs_every_member() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "core"; import "core:manual"
svc_one :: service(manual) {
  on_run(run: core.Run) {
    $ echo ran >> svc_one.log
  }
}

svc_two :: service(manual) {
  on_run(run: core.Run) {
    $ echo ran >> svc_two.log
  }
}
"#,
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    let one = dir.path().join("svc_one.log");
    let two = dir.path().join("svc_two.log");
    // A group header only exists in the grouped tree, so flip out of the flat board this client
    // boots on (ADR-0066 amendment); the boot seed opens `grp` for free.
    tui.send(b"v");
    // Both `manual` services arm `Idle` and run nothing on their own — neither log exists.
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("📦 grp")
            && s.contains("svc_one")
            && s.contains("svc_two")
            && s.matches("Idle").count() >= 2),
        "both members never armed Idle under their header; last screen:\n{}",
        tui.screen()
    );
    assert!(
        !one.exists() && !two.exists(),
        "a `manual` service ran on its own; last screen:\n{}",
        tui.screen()
    );

    // `g` selects the group header; `t` no longer fans out on the first press — it opens the
    // run confirm naming both services, and NOTHING reaches the wire (neither log appears).
    tui.send(b"g");
    tui.send(b"t");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Run 2 services?")
            && s.contains("svc_one")
            && s.contains("svc_two")
            && s.contains("y run")),
        "the run confirm never named both services; last screen:\n{}",
        tui.screen()
    );
    // The first `t` ran nothing: the gate held the fan-out back.
    assert!(
        !one.exists() && !two.exists(),
        "the first `t` ran before confirmation; last screen:\n{}",
        tui.screen()
    );

    // `y`: confirm → wire `Run` per listed member → the daemon runs both once, so both logs
    // appear. This is the fan-out the first `t` withheld.
    tui.send(b"y");
    assert!(
        wait_for(&one, BUDGET) && wait_for(&two, BUDGET),
        "`y` never ran both members over the wire (a log is absent); last screen:\n{}",
        tui.screen()
    );

    detach_and_drain(tui, daemon);
}

/// The force-stop Proof (ADR-0026): a service wedged in a `Stopping` it cannot leave — its
/// run blocked on a FIFO the stop can never drain — is force-abandoned by the `x` `x` `y`
/// gesture without the daemon dying. Also gates the **second `x`**: while the service is a
/// live `Busy` (running) the footer offers `x stop` and **no** force; only once it is wedged
/// `Stopping` does `x force-stop` appear.
///
/// …and the **reclaim**, which is the transcript that motivated it: because
/// `Force` SIGKILLs the wedge's process group, the abandoned thread joins within
/// milliseconds, so the poison lifts on its own — the card settles `Stopped` and un-poisoned
/// (the `[s]` hint back, the `✕` note gone) and `s` re-arms it, **with no daemon restart**.
/// The daemon-side half is read back off the real `daemon.log`: `abandoned` under its own
/// distinct verb, then `stopped`, then a second `armed`. The daemon stays up throughout (it
/// still drains cleanly at the end).
///
/// `Force` SIGKILLs `cat`'s process group, so at teardown a **non-blocking** write-open of
/// the FIFO finds no reader and fails `ENXIO` — proving the child died at force time (not
/// that it leaked). With `cat` dead the run already unblocked, so the daemon drains exit 0
/// (liveness).
#[test]
fn top_force_stops_a_wedged_service_and_reclaims_it_on_the_join() {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;

    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "core"; import "core:manual"
wedged :: service(manual) {
  on_run(run: core.Run) {
    $ cat wedge.fifo
  }
}
"#,
        )],
    );
    // The FIFO the wedged run blocks on: `cat` blocks on open until a writer appears, so the
    // run is genuinely in flight and a cooperative stop can never drain it.
    let fifo = dir.path().join("wedge.fifo");
    let cpath = std::ffi::CString::new(fifo.as_os_str().as_bytes()).expect("fifo path");
    assert_eq!(
        unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) },
        0,
        "mkfifo failed"
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    // The board boots flat with the cursor on the one service (ADR-0066 amendment), so the per-service footer keys are live from frame one.
    let tui = attach_and_wait_for_board(dir.path());
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("wedged")
            && s.contains("Idle")
            && s.contains("t run now")),
        "wedged never armed Idle with the trigger hint; last screen:\n{}",
        tui.screen()
    );

    // `t` runs the `manual` service → its `cat wedge.fifo` blocks → the card goes `Busy`.
    tui.send(b"t");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Busy")),
        "wedged never went Busy after `t`; last screen:\n{}",
        tui.screen()
    );
    // The second-`x` gate: a live (Busy/running) service offers `x stop`, never `[x]
    // force-stop` — force is only for a wedged `Stopping`.
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("x stop")
            && !s.contains("x force-stop")),
        "a running service must offer x stop, not force; last screen:\n{}",
        tui.screen()
    );

    // First `x`: a wire `Stop`. The run ignores the flipped token (blocked on the FIFO), so
    // the service pins `Stopping` — the wedge. Now the footer advertises `x force-stop`.
    tui.send(b"x");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Stopping")
            && s.contains("x force-stop")),
        "wedged never pinned Stopping with the force-stop hint; last screen:\n{}",
        tui.screen()
    );

    // Second `x`: opens the confirm modal, which states the blast radius AND both honesty
    // halves before `y` (the "do not oversell it" bar) — the running work is killed, the
    // wedged thread is abandoned, and the service reclaims once that thread finishes.
    tui.send(b"x");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Force-stop 1 stuck service?")
            && s.contains("kills the running work")
            && s.contains("abandons")
            && s.contains("reclaim")),
        "the force-stop confirm modal never rendered its count + honesty warning; last screen:\n{}",
        tui.screen()
    );

    // `y`: confirm → wire `Force` → the daemon abandons the wedged thread. `Force` SIGKILLs
    // `cat`'s process group first, so the wedge dies immediately, the abandoned thread joins,
    // and `finish_stop` **reclaims** the entry: the card settles `Stopped`, not a permanent
    // poisoned `Crashed` (the poisoned window here is sub-frame by construction). Reached
    // without the daemon dying — no reconnect, no restart.
    tui.send(b"y");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Stopped")
            && !s.to_lowercase().contains("reconnecting")
            && !s.to_lowercase().contains("lost connection")),
        "wedged never reclaimed to Stopped after force (or the daemon died); last screen:\n{}",
        tui.screen()
    );
    // The poison lifted on the client too (the model half, end to end): the recovery note is
    // gone and `[s]` is **live** again. `s start` is now printed whatever the state, so the
    // shell-level half of this claim rides its weight — a `contains` alone would pass
    // vacuously and only the `Note` would still be under test.
    assert!(
        tui.wait_until(BUDGET, |s| !s.contains("force-abandoned")
            && footer_key_is_live(&tui, "s start") == Some(true)),
        "the reclaimed card must drop its poison note and light `s` again; last screen:\n{}",
        tui.screen()
    );

    // The child is already dead: `Force` SIGKILLed `cat`'s process group, so its `$` line
    // unblocked and the abandoned thread completed on its own. Prove it — a *non-blocking*
    // write-open of the FIFO finds no reader and fails `ENXIO` (a blocking open here would wedge
    // the test forever, which is exactly what a surviving `cat` would let succeed).
    let no_reader = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&fifo)
        .expect_err("the wedged `cat` must be dead — a reader would let this open succeed");
    assert_eq!(
        no_reader.raw_os_error(),
        Some(libc::ENXIO),
        "opening the FIFO for write must fail ENXIO (no reader) — force killed `cat`; got {no_reader}"
    );

    // The whole point: `[s]` re-arms the force-abandoned service, with no daemon
    // restart in between. The `manual` kind parks it `Idle` once `on_start` returns.
    tui.send(b"s");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Idle")
            && !s.to_lowercase().contains("reconnecting")),
        "the reclaimed service never re-armed after `s`; last screen:\n{}",
        tui.screen()
    );

    // Today's tree can produce none of it (no `abandoned` line at all, and nothing after
    // it). The `armed` count is the write barrier the ordering read waits on.
    assert!(
        wait_for_log_count(dir.path(), "service grp.wedged: armed", 2),
        "the re-arm never reached daemon.log"
    );
    let log = std::fs::read_to_string(daemon_log(dir.path())).expect("the daemon log exists");
    let at = |needle: &str| {
        log.find(needle)
            .unwrap_or_else(|| panic!("`{needle}` missing from daemon.log:\n{log}"))
    };
    let abandoned = at("service grp.wedged: abandoned (");
    let stopped = at("service grp.wedged: stopped");
    let rearmed = log
        .match_indices("service grp.wedged: armed")
        .nth(1)
        .unwrap_or_else(|| panic!("the re-arm never reached daemon.log:\n{log}"))
        .0;
    assert!(
        abandoned < stopped && stopped < rearmed,
        "the transcript must read abandon → reclaim → re-arm, in that order:\n{log}"
    );

    // The client detaches (exit 0), and the daemon — still alive after the force — drains
    // cleanly on SIGINT (exit 0). A daemon that had died at force time could not do this.
    tui.send(b"q");
    assert_eq!(
        tui.wait_exit(BUDGET).status.code(),
        Some(0),
        "the client detaches with exit 0"
    );
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon stays up and drains cleanly (exit 0) after the force; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// ADR-0047's `auto` amendment on the dashboard, as decision #8 now reads (amended
/// 2026-10-20): a pool that grows and shrinks mid-session is **one row** in an attached
/// client. A mint and a retire move that row's ` ×N` count in place — no row is added or
/// dropped, nothing reorders, and the cursor resting on a neighbour stays on it.
///
/// Driven against the real binary end to end: a real daemon on an `instances auto` service
/// whose every run is occupied for seconds (so the pool provably has no idle copy and mints),
/// a real `afkd top` on a sized PTY, and the `Meta::Spawned`/`Meta::Dropped` frames folding into
/// the live list. The retire is the CLI's `afkd stop bosse.1` — single-copy addressing outside
/// top is kept — which drops the ephemeral copy on the very edge a cool-down retire uses (the
/// 10-minute clock is not authorable). The row is anchored on its screen line, whatever count
/// the first frame shows: with a 200ms beat the pool may already have minted by then.
#[test]
fn top_keeps_a_pools_row_still_while_it_mints_and_retires() {
    // A wide CJK icon on the base, so the row the copies fold into is provably the base's.
    let dir = dir_with_tree(
        r#"import "core"; import "core:interval"
bosse :: service(interval) {
  every 200ms

  instances auto
  icon      "🈶"

  on_run(run: core.Run) {
    $ sleep 3
  }
}

zulu :: service(interval) {
  every 9m

  on_run(run: core.Run) {
    $ true
  }
}
"#,
        &[],
    );
    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = spawn_captured_sized(dir.path(), &["top"], &[], 100, 24);
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("bosse ×") && s.contains("zulu")),
        "the pool's row never rendered; last screen:\n{}",
        tui.screen()
    );
    // Every frame sampled from here on holds exactly one line naming the pool, and none
    // naming a copy: the dashboard never shows a copy as a row of its own.
    let violation: std::cell::RefCell<Option<String>> = std::cell::RefCell::new(None);
    let one_row = |s: &str| {
        let pool_lines = s.lines().filter(|l| l.contains("bosse")).count();
        if (pool_lines != 1 || s.contains("bosse.")) && violation.borrow().is_none() {
            *violation.borrow_mut() = Some(s.to_string());
        }
    };
    let screen = tui.screen();
    one_row(&screen);
    let line_of = |s: &str, needle: &str| s.lines().position(|l| l.contains(needle));
    let pool_line = line_of(&screen, "bosse ×").expect("the pool's line");
    let pool_row = |s: &str| s.lines().nth(pool_line).unwrap_or_default().to_string();
    assert!(
        pool_row(&screen).contains('🈶') && pool_row(&screen).contains("Every 200ms"),
        "the row carries the pool's icon and trigger: {}",
        pool_row(&screen)
    );
    let zulu_line = line_of(&screen, "zulu").expect("zulu's line");

    // Rest the cursor on `zulu`, then let the pool mint: the count moves on the same line.
    tui.send(b"j");
    assert!(
        tui.wait_until(BUDGET, |s| {
            one_row(s);
            pool_row(s).contains("bosse ×2")
        }),
        "the pool never minted its copy on its own line; last screen:\n{}",
        tui.screen()
    );
    assert_eq!(
        line_of(&tui.screen(), "zulu"),
        Some(zulu_line),
        "nothing reordered"
    );
    // The cursor did not jump: `i` opens zulu's page, not the pool's.
    tui.send(b"i");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("› zulu")),
        "the cursor left zulu across the mint; last screen:\n{}",
        tui.screen()
    );
    tui.send(b"i");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Service") && s.contains("zulu")),
        "the info page never closed; last screen:\n{}",
        tui.screen()
    );

    // The retire moves the count back, on the same line, while the cursor stays on zulu.
    let out = run_subcommand_args(dir.path(), &["stop", "bosse.1"]);
    assert!(
        out.status.success(),
        "afkd stop bosse.1 failed; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        tui.wait_until(BUDGET, |s| {
            one_row(s);
            pool_row(s).contains("bosse ×1")
        }),
        "the retire never moved the count back; last screen:\n{}",
        tui.screen()
    );
    assert_eq!(line_of(&tui.screen(), "zulu"), Some(zulu_line));
    if let Some(screen) = violation.into_inner() {
        panic!("a frame showed the pool as other than one row:\n{screen}");
    }

    tui.send(b"q");
    assert_eq!(tui.wait_exit(BUDGET).status.code(), Some(0));
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains the whole pool cleanly; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// ADR-0047 decision #8 (amended 2026-10-20) end to end: an `instances 3` service is **one
/// row** in `afkd top`, `develop ×3`, and every lifecycle key on it reaches every copy — the
/// client sends one ordinary command per copy, which the daemon's own transcript records —
/// with no confirm, since one family is one service. Its badge folds the copies: two of three
/// busy reads `Busy 2/3`.
#[test]
fn top_shows_a_fixed_family_as_one_row_and_its_keys_reach_every_copy() {
    let dir = dir_with_tree(
        &format!(
            r#"import "core"; import "core:interval"
develop :: service(interval) {{
  every     1h
  instances 3

  on_run(run: core.Run) {{
    $ sleep 2
  }}
}}

{}"#,
            hourly("zulu")
        ),
        &[],
    );
    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );
    for n in 0..3 {
        assert!(
            status_line_containing(dir.path(), &format!("develop.{n}"), "idle").contains("idle"),
            "develop.{n} never armed"
        );
    }
    let tui = attach_and_wait_for_board(dir.path());
    let rows = |s: &str| -> Vec<String> {
        s.lines()
            .filter(|l| l.contains("Every"))
            .map(str::to_string)
            .collect()
    };
    assert!(
        tui.wait_until(BUDGET, |s| rows(s)
            .iter()
            .filter(|l| l.contains("develop ×3"))
            .count()
            == 1),
        "no `develop ×3` row; last screen:\n{}",
        tui.screen()
    );
    let screen = tui.screen();
    assert_eq!(
        rows(&screen).len(),
        2,
        "one row for the family, one for zulu:\n{screen}"
    );
    assert!(
        !screen.contains("develop."),
        "no copy has a row of its own:\n{screen}"
    );
    // The boot cursor rests on the first row: the family.
    let controls =
        |verb: &str| -> Vec<String> { (0..3).map(|n| format!(": {verb} develop.{n}")).collect() };

    // `t`: one run per copy, no modal.
    tui.send(b"t");
    for needle in controls("run") {
        assert!(
            wait_for_log_count(dir.path(), &needle, 1),
            "the daemon never got `{needle}`; screen:\n{}",
            tui.screen()
        );
    }
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Busy 3/3")),
        "the row never read all three copies busy; last screen:\n{}",
        tui.screen()
    );
    assert!(
        !tui.screen().contains("services?"),
        "no confirm for one family"
    );
    assert!(
        tui.wait_until(BUDGET, |s| rows(s)
            .iter()
            .any(|l| l.contains("develop ×3") && l.contains("Idle"))),
        "the runs never settled; last screen:\n{}",
        tui.screen()
    );

    // Two of three busy — started from the CLI, which still addresses one copy — reads 2/3.
    let runs: Vec<_> = ["develop.0", "develop.1"]
        .into_iter()
        .map(|copy| {
            let dir = dir.path().to_path_buf();
            std::thread::spawn(move || run_subcommand_args(&dir, &["run", copy]))
        })
        .collect();
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Busy 2/3")),
        "two busy copies never read `Busy 2/3`; last screen:\n{}",
        tui.screen()
    );
    for run in runs {
        let out = run.join().expect("the run thread");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert!(
        tui.wait_until(BUDGET, |s| rows(s)
            .iter()
            .any(|l| l.contains("develop ×3") && l.contains("Idle"))),
        "the CLI runs never settled; last screen:\n{}",
        tui.screen()
    );

    // `x`: every copy stops, still with no modal.
    tui.send(b"x");
    for n in 0..3 {
        let line = status_line_containing(dir.path(), &format!("develop.{n}"), "stopped");
        assert!(line.contains("stopped"), "develop.{n} did not stop: {line}");
    }
    assert!(
        !tui.screen().contains("services?"),
        "no confirm for one family"
    );
    assert!(
        tui.wait_until(BUDGET, |s| rows(s)
            .iter()
            .any(|l| l.contains("develop ×3") && l.contains("Stopped"))),
        "the row never read stopped; last screen:\n{}",
        tui.screen()
    );

    // `r`: every copy restarts.
    tui.send(b"r");
    for needle in controls("restart") {
        assert!(
            wait_for_log_count(dir.path(), &needle, 1),
            "the daemon never got `{needle}`"
        );
    }
    for n in 0..3 {
        let line = status_line_containing(dir.path(), &format!("develop.{n}"), "idle");
        assert!(
            line.contains("idle"),
            "develop.{n} did not come back: {line}"
        );
    }

    tui.send(b"q");
    assert_eq!(tui.wait_exit(BUDGET).status.code(), Some(0));
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(out.status.code(), Some(0));
}

/// The `Liveness` column is the **last** one a narrow terminal gives up over the wire: layout is
/// a pure client-side render of the pinned PTY width, so the shed ladder — the static `Trigger`
/// label first, then the `Next Run` countdown, then `Last Activity` — ports directly. One
/// daemon, four **sequential** attaches, the client detaching each time (also exercising the
/// re-attach path): 86 and 87 cols both sit in the four-column band, where `Trigger` is gone and
/// both live clocks render; 65 cols is the three-column band, where `Next Run` has gone too and
/// `Last Activity` still stands; and a final attach at 100 cols — past the 90-col threshold
/// where the full set first fits a real name — shows all five columns. The removed
/// `Runs`/`Errors` never appear at any width.
///
/// Every assertion is scoped to the table's **header line** (the screen line spelling `Service`),
/// never the whole screen: the footer and the title bar carry their own text, so a whole-screen
/// needle can pass on something the table never drew.
#[test]
fn top_activity_column_survives_narrow() {
    let dir = dir_with_tree("", &[("grp", &hourly("svc"))]);

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    // The header row is fully painted once `Last Activity` lands; it is the merged signal column.
    let painted =
        |s: &str| s.contains("Service") && s.contains("Last Activity") && s.contains("svc");
    // The table's header line, pulled out of the screen — the one line the column set is
    // readable on. Nothing else on screen spells `Service`.
    let header_line = |s: &str| {
        s.lines()
            .find(|l| l.contains("Service"))
            .unwrap_or_default()
            .to_string()
    };

    // The two narrow bands, each probed in its interior. 86 and 87 cols: the four-column band,
    // where the ladder has given up the static `Trigger` and both live clocks still render. 65
    // cols: the three-column band, where `Next Run` has gone too and `Last Activity` — the last
    // column the ladder sheds — is still there. The removed `Runs`/`Errors` are absent as ever.
    // The board boots flat (ADR-0066 amendment), so the svc row is on screen with no key sent.
    let narrow: [(u16, &[&str], &[&str]); 3] = [
        (
            86,
            &["Service", "State", "Last Activity", "Next Run"],
            &["Trigger", "Runs", "Errors"],
        ),
        (
            87,
            &["Service", "State", "Last Activity", "Next Run"],
            &["Trigger", "Runs", "Errors"],
        ),
        (
            65,
            &["Service", "State", "Last Activity"],
            &["Trigger", "Next Run", "Runs", "Errors"],
        ),
    ];
    for (cols, kept, shed) in narrow {
        let tui = spawn_captured_sized(dir.path(), &["top"], &[], cols, 24);
        assert!(
            tui.wait_until(BUDGET, painted),
            "the list never painted with Last Activity at {cols} cols; last screen:\n{}",
            tui.screen()
        );
        let header = header_line(&tui.screen());
        for label in kept {
            assert!(
                header.contains(label),
                "{label} renders at {cols} cols; header:\n{header}"
            );
        }
        for gone in shed {
            assert!(
                !header.contains(gone),
                "{gone} must not render at {cols} cols; header:\n{header}"
            );
        }
        tui.send(b"q");
        assert_eq!(
            tui.wait_exit(BUDGET).status.code(),
            Some(0),
            "the {cols}-col client detaches with exit 0"
        );
    }

    // Re-attach wide enough for the whole ladder (past the 90-col threshold): all five columns,
    // `Next Run` back.
    {
        let cols = 100u16;
        let tui = spawn_captured_sized(dir.path(), &["top"], &[], cols, 24);
        assert!(
            tui.wait_until(BUDGET, |s| painted(s)
                && header_line(s).contains("Next Run")),
            "the list never painted the full column set at {cols} cols; last screen:\n{}",
            tui.screen()
        );
        let header = header_line(&tui.screen());
        for label in ["Service", "State", "Trigger", "Last Activity", "Next Run"] {
            assert!(
                header.contains(label),
                "{label} renders at {cols} cols; header:\n{header}"
            );
        }
        for gone in ["Runs", "Errors"] {
            assert!(
                !header.contains(gone),
                "the removed {gone} column must not render at {cols} cols; header:\n{header}"
            );
        }
        tui.send(b"q");
        assert_eq!(
            tui.wait_exit(BUDGET).status.code(),
            Some(0),
            "the {cols}-col client detaches with exit 0"
        );
    }

    // All four observer clients detached; the daemon still drains cleanly on SIGINT (exit 0).
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly (exit 0) after all four clients detach; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The run view opens on a readable pane even when there is nothing to show, over the wire
/// (ADR-0071/ADR-0076). The service never runs (`interval 1h`), so its tree is empty and its
/// log is empty — yet `o` still opens on the `Log · all` pane with the run footer
/// (`f follow`, `Tab tree`) — chrome the list never shows — and `Tab` still reaches the empty
/// `Tree` pane, so an empty run is never a blank dead-end. `Esc` backs out to the list (whose
/// `Service` column header the panes lack, and whose footer drops the run-view legend). All
/// client-local `UiIntent`s, no daemon round-trip.
#[test]
fn top_run_view_opens_on_a_readable_pane_even_when_empty() {
    let dir = dir_with_tree("", &[("grp", &hourly("svc"))]);

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    // Arm the row first so `o` lands on a rendered service rather than racing the first frame.
    // The board boots flat with the cursor on the one service (ADR-0066 amendment).
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("svc") && s.contains("Idle")),
        "the svc row never armed Idle; last screen:\n{}",
        tui.screen()
    );

    // `o` opens the output view on the log: even with an empty log, its `Log · all` title and
    // the run footer (`f follow`, `Tab tree`) render — run-view chrome the list never shows.
    tui.send(b"o");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Log · all")
            && s.contains("f follow")
            && s.contains("Tab tree")),
        "the run view never rendered the empty log pane + its footer; last screen:\n{}",
        tui.screen()
    );
    // `Tab` still reaches the empty tree pane — titled, footed, and not a blank dead-end.
    tui.send(b"\t");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Tree")
            && s.contains("f follow")
            && s.contains("Tab log")
            && !s.contains("Log ·")),
        "the empty tree pane never rendered its chrome; last screen:\n{}",
        tui.screen()
    );

    // `Esc` returns to the list — the `Service` column header returns and the run-view chrome
    // (`o/Esc back`) is gone.
    tui.send(b"\x1b");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Service")
            && !s.contains("o/Esc back")),
        "the run view never returned to the list; last screen:\n{}",
        tui.screen()
    );

    detach_and_drain(tui, daemon);
}

/// The service **activity-peek** discoverability + empty state over the wire: a
/// service that never runs (`interval 1h`) has no captured activity, so its peek is empty.
/// With the svc row selected the footer advertises the toggle (`Enter peek`) — the only
/// affordance that teaches the otherwise-invisible gesture — and toggling the peek open
/// (`Space`, the same intent as `Enter`) renders the single `empty` placeholder beneath it,
/// **not** `idle` (which would collide with the `Idle` badge). All client-local
/// `UiIntent`s, no daemon round-trip.
#[test]
fn top_service_peek_advertises_its_toggle_and_empties_to_empty() {
    let dir = dir_with_tree("", &[("grp", &hourly("svc"))]);

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    // The flat boot cursor is already on the svc row (ADR-0066 amendment), so the service-row
    // footer is up with no navigation step.
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("svc") && s.contains("Idle")),
        "the svc row never armed Idle; last screen:\n{}",
        tui.screen()
    );

    // AC: a selected service row advertises the peek toggle — the discoverability fix.
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Enter peek")),
        "the service-row footer never advertised `Enter peek`; last screen:\n{}",
        tui.screen()
    );

    // `Space` (same intent as `Enter`) opens the peek. The service never ran, so it has no
    // captured activity → the single `empty` placeholder, never `idle`.
    tui.send(b" ");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("empty") && !s.contains("idle")),
        "the empty peek never rendered its `empty` placeholder (or leaked `idle`); \
         last screen:\n{}",
        tui.screen()
    );

    detach_and_drain(tui, daemon);
}

/// **Observed end to end**: the dashboard's expand/peek state is held by the
/// **daemon**, so a re-attach comes back to the board the operator left — and a daemon
/// *restart* legitimately loses it.
///
/// One client expands the `lunchbox` group, steps onto a member and opens its peek, then
/// detaches. A **second** client against the *same live daemon* is given the fold back in its
/// attach snapshot: the member row and the `empty` peek row render with **no keys sent**,
/// while the neighbouring `selfdev` group — never expanded — is still collapsed, so this is the
/// restored fold and not an "expand everything" fallback. Then the daemon is killed and a
/// fresh one started: the third client boots on the plain **flat** board, which is the observable
/// proof the blob lived in that process's memory and nowhere on disk.
#[test]
fn top_expand_and_peek_survive_a_reattach_but_not_a_daemon_restart() {
    let dir = dir_with_tree(
        "",
        &[
            ("selfdev", &hourly("prune_runs")),
            ("lunchbox", &hourly("reports_debut")),
        ],
    );

    let daemon1 = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    // Client 1: enter the grouped tree (`v`) and fold it back (`H`) — the board boots flat and
    // grouped view opens pre-expanded (ADR-0066 amendment), so `H` is what produces the
    // two-collapsed-headers start this case needs. Then expand the *first* group (`g` to row 0 —
    // groups sort by package name, so it is `lunchbox` — and `l` to expand), step onto its member
    // and open the peek. `selfdev` is left alone.
    let first = spawn_captured(dir.path(), &["top"]);
    assert!(
        first.wait_until(BUDGET, |s| s.contains("selfdev.prune_runs")),
        "the flat board never rendered on attach; last screen:\n{}",
        first.screen()
    );
    first.send(b"v");
    first.send(b"H");
    assert!(
        first.wait_until(BUDGET, |s| s.contains("⊞ 📦 selfdev")
            && s.contains("⊞ 📦 lunchbox")),
        "the two collapsed group headers never rendered; last screen:\n{}",
        first.screen()
    );
    first.send(b"g");
    first.send(b"l");
    assert!(
        first.wait_until(BUDGET, |s| s.contains("reports_debut")
            && s.contains("Idle")),
        "the member row never armed Idle under the expanded group; last screen:\n{}",
        first.screen()
    );
    first.send(b"j");
    first.send(b" ");
    assert!(
        first.wait_until(BUDGET, |s| s.contains("empty")),
        "the peek never opened on the member row; last screen:\n{}",
        first.screen()
    );
    first.send(b"q");
    assert_eq!(
        first.wait_exit(BUDGET).status.code(),
        Some(0),
        "the first client detaches with exit 0"
    );

    // Client 2, same daemon, **no keys**: the fold comes back with the attach snapshot.
    let second = spawn_captured(dir.path(), &["top"]);
    assert!(
        second.wait_until(BUDGET, |s| s.contains("reports_debut")
            && s.contains("empty")),
        "a re-attach did not restore the expanded group and its open peek; last screen:\n{}",
        second.screen()
    );
    assert!(
        second.screen().contains("⊞ 📦 selfdev") && !second.screen().contains("prune_runs"),
        "the group that was never expanded came back expanded; last screen:\n{}",
        second.screen()
    );
    second.send(b"q");
    assert_eq!(
        second.wait_exit(BUDGET).status.code(),
        Some(0),
        "the second client detaches with exit 0"
    );

    // The daemon holds it in memory only: restart it and the board boots plain flat.
    signal_child(&daemon1, libc::SIGINT);
    let out = wait_or_kill(daemon1, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the first daemon drains cleanly on SIGINT; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let daemon2 = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the second daemon never re-bound the control socket"
    );

    let third = spawn_captured(dir.path(), &["top"]);
    assert!(
        third.wait_until(BUDGET, |s| s.contains("selfdev.prune_runs")
            && s.contains("lunchbox.reports_debut")),
        "a restarted daemon's client never rendered the flat boot board; last screen:\n{}",
        third.screen()
    );
    let screen = third.screen();
    assert!(
        !screen.contains('⊞') && !screen.contains('⊟') && !screen.contains("empty"),
        "a daemon restart resurrected a view/fold state it cannot have held; last screen:\n{screen}",
    );

    detach_and_drain(third, daemon2);
}

/// **Observed end to end**: the `v` view choice is daemon-held across a re-attach exactly like
/// the fold beside it (ADR-0066 2026-07-22 amendment, inverted by the 2026-07-28 one) — and coming
/// home flat does not cost the folds the client left.
///
/// Same two-group fixture as the fold test above (a packaged member's `pkg.name` identity is what
/// a flat row has to spell out in full). Client 1 boots **flat**, presses `v` into the grouped
/// tree and `H` to fold it, expands `lunchbox` and opens its member's peek — so the pushed blob
/// says *grouped* with exactly one group open. Client 2, **with no keys**, must come back on that
/// grouped board — `⊟ 📦 lunchbox` with its member and peek, `⊞ 📦 selfdev` still folded — then
/// presses `v` back to flat. Client 3, again with no keys, boots on the flat board with the peek
/// still open and **no** group header anywhere (a screen no un-attached client can paint, so the
/// negative cannot pass vacuously), and one `v` brings the folds back exactly as client 1 left
/// them: the flag travelled without clobbering `expanded`.
#[test]
fn top_view_choice_survives_a_reattach_and_flat_comes_back_with_its_folds() {
    let dir = dir_with_tree(
        "",
        &[
            ("selfdev", &hourly("prune_runs")),
            ("lunchbox", &hourly("reports_debut")),
        ],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    // Client 1: boots flat, `v` into the grouped tree (which opens expanded) and `H` to fold it,
    // then `g`/`l` to expand `lunchbox` (row 0: groups sort by package name) alone and
    // `j`/`Space` to peek its member.
    let first = spawn_captured(dir.path(), &["top"]);
    assert!(
        first.wait_until(BUDGET, |s| s.contains("lunchbox.reports_debut")
            && s.contains("selfdev.prune_runs")),
        "the flat board never rendered on attach; last screen:\n{}",
        first.screen()
    );
    first.send(b"v");
    first.send(b"H");
    assert!(
        first.wait_until(BUDGET, |s| s.contains("⊞ 📦 selfdev")
            && s.contains("⊞ 📦 lunchbox")),
        "the two collapsed group headers never rendered; last screen:\n{}",
        first.screen()
    );
    first.send(b"g");
    first.send(b"l");
    first.send(b"j");
    first.send(b" ");
    assert!(
        first.wait_until(BUDGET, |s| s.contains("reports_debut")
            && s.contains("empty")),
        "the member's peek never opened under the expanded group; last screen:\n{}",
        first.screen()
    );
    first.send(b"q");
    assert_eq!(
        first.wait_exit(BUDGET).status.code(),
        Some(0),
        "the first client detaches with exit 0"
    );

    // Client 2, **no keys**: the *grouped* board comes back with the attach snapshot — the one
    // expanded group with its member and peek, the other still folded.
    let second = spawn_captured(dir.path(), &["top"]);
    assert!(
        second.wait_until(BUDGET, |s| s.contains("⊟ 📦 lunchbox")
            && s.contains("reports_debut")
            && s.contains("empty")),
        "a re-attach did not restore the grouped view and its fold; last screen:\n{}",
        second.screen()
    );
    assert!(
        second.screen().contains("⊞ 📦 selfdev") && !second.screen().contains("prune_runs"),
        "the group that was never expanded came back expanded; last screen:\n{}",
        second.screen()
    );
    // …and flip back to flat for the next client.
    second.send(b"v");
    assert!(
        second.wait_until(BUDGET, |s| s.contains("lunchbox.reports_debut")
            && !s.contains('⊞')
            && !s.contains('⊟')),
        "`v` never restored the flat board; last screen:\n{}",
        second.screen()
    );
    second.send(b"q");
    assert_eq!(
        second.wait_exit(BUDGET).status.code(),
        Some(0),
        "the second client detaches with exit 0"
    );

    // Client 3, **no keys**: flat again — the qualified names present *and* every group header
    // gone, in the same screen — with the peek still open. One `v` brings the folds back whole:
    // `lunchbox` expanded, `selfdev` untouched. The flat leg never clobbered `expanded`.
    let third = spawn_captured(dir.path(), &["top"]);
    assert!(
        third.wait_until(BUDGET, |s| s.contains("lunchbox.reports_debut")
            && s.contains("selfdev.prune_runs")
            && s.contains("empty")
            && !s.contains('⊞')
            && !s.contains('⊟')),
        "a re-attach did not restore the flat view; last screen:\n{}",
        third.screen()
    );
    third.send(b"v");
    assert!(
        third.wait_until(BUDGET, |s| s.contains("⊟ 📦 lunchbox")
            && s.contains("empty")
            && s.contains("⊞ 📦 selfdev")
            && !s.contains("prune_runs")),
        "the folds did not survive the round trip through flat; last screen:\n{}",
        third.screen()
    );

    detach_and_drain(third, daemon);
}

/// **Observed end to end**: with the inline activity-peek held **open**, a real
/// run's trace folds into that one service's peek **in-band** — the peek renders the newest
/// run-tree node beside the `Last Activity` cell it resets, without waiting on the 1 Hz
/// heartbeat. A service calls a proc whose distinctively-labelled command
/// (`echo peek-node-abc`) folds `wf pulse → ⚙ echo peek-node-abc` over the wire; the client
/// opens the peek (`Space`) and the folded node's label paints under the svc row. The
/// sub-second lockstep window itself is pinned deterministically by the model test
/// `peeked_service_peek_reflects_new_node_in_the_same_fold` (no `refresh_peek()` between fold
/// and assertion); here we prove the real attach→run→`refresh_peek_for` wire path renders it.
#[test]
fn top_open_peek_renders_a_ran_nodes_activity_in_band() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "core"; import "core:interval"
pulse :: proc() {
  $ echo peek-node-abc
}

svc :: service(interval) {
  every 200ms

  on_run(run: core.Run) {
    pulse()
  }
}
"#,
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    // The flat boot cursor is already on the svc row (ADR-0066 amendment), so `Space` peeks a
    // rendered, selected service with no navigation step.
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("svc")),
        "the svc row never rendered; last screen:\n{}",
        tui.screen()
    );

    // `Space` opens the inline peek; the repeating run folds `wf pulse → ⚙ echo peek-node-abc`
    // over the wire, and `refresh_peek_for` (beside the age stamp) paints the node's label into
    // the open peek in the same folded frame — no heartbeat needed.
    tui.send(b" ");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("peek-node-abc")),
        "the open peek never rendered the run node's activity label; last screen:\n{}",
        tui.screen()
    );

    detach_and_drain(tui, daemon);
}

/// **Observed end to end**: a **finished** run's inline peek descends past a
/// trailing childless guard into the deepest container-with-children, so a completed nested
/// phase keeps its leaves instead of resting one level too shallow. The service runs
/// `outer → { inner → [tool-alpha, tool-bravo, tool-charlie], ⊘ false-guard }`; the guard is
/// the **newest-opened** node once the run ends (a childless sibling of `inner`). The old
/// peek anchored on that guard and rolled `outer`'s children `[inner, false]` — the tool
/// leaves never appeared. The fix anchors on the newest node *with* children (`inner`), so
/// the open peek paints all three tool labels. A single `interval 1h` service forced to run
/// once with `t` gives one deterministic finished run; the model tests pin the shape and the
/// live↔finished parity, this proves the real attach→run→fold→peek wire path renders it.
#[test]
fn top_open_peek_descends_into_a_finished_containers_leaves() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "core"; import "core:interval"
inner :: proc() {
  $ echo tool-alpha
  $ echo tool-bravo
  $ echo tool-charlie
}

outer :: proc() {
  inner()
  if sh("false").ok {
    $ unreached
  }
}

svc :: service(interval) {
  every 1h

  on_run(run: core.Run) {
    outer()
  }
}
"#,
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    // The board boots flat with the cursor on the one service (ADR-0066 amendment), so `Space`/`t` act on a selected service with no navigation step.
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("svc") && s.contains("Idle")),
        "the svc row never armed Idle; last screen:\n{}",
        tui.screen()
    );

    // Open the inline peek, then force one run (`interval 1h` never auto-runs, so this is the
    // only run). The run folds `outer → { inner → tools, ⊘ false }`; once it finishes the
    // trailing guard is the newest-opened node, but the peek descends into `inner` and paints
    // its three tool leaves — the leaves the old anchor hid behind the `inner`-beside-guard pair.
    tui.send(b" ");
    tui.send(b"t");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("tool-alpha")
            && s.contains("tool-bravo")
            && s.contains("tool-charlie")),
        "the finished peek never descended into inner's tool leaves (rested on the \
         inner-beside-guard pair); last screen:\n{}",
        tui.screen()
    );

    detach_and_drain(tui, daemon);
}

/// **Observed end to end**: a service that has run several times, whose newest
/// runs are bare childless roots, keeps showing the **latest run with content** — never one
/// row per remembered run. The tree unions a service's whole retained history, so the old
/// peek degraded to `roots()` and painted the bug's screenshot: a stack of identical container
/// rows, no leaves, the real work nowhere on screen.
///
/// The shape is forced deterministically with a marker guard: the first `t` finds no
/// `ran.marker`, so the guard's `sh` passes and `deep` runs (a nested run ending in the
/// `touch`); every later `t` re-runs the guard, whose `sh` now fails and skips `deep` — a
/// **childless root**, id after id, exactly like the report's re-opened sandbox. (A v2 `if`
/// opens no node of its own, lang-v2 §19.8, so the guard is the `sh` call's cmd node, a
/// sibling root of `deep` rather than its parent.) Three of them, each confirmed landed on
/// disk before the next, then the peek must still read `🚀 grp.deep → its tool leaves`, with
/// **no** guard row stacked on the screen — a peek degraded to `roots()` would paint four.
#[test]
fn top_open_peek_holds_the_last_content_run_across_childless_ones() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "core"; import "core:interval"
deep :: proc() {
  $ echo tool-alpha
  $ echo tool-bravo
  $ echo tool-charlie
  $ touch ran.marker
}

svc :: service(interval) {
  every 1h

  on_run(run: core.Run) {
    if sh("test ! -f ran.marker").ok {
      deep()
    }
  }
}
"#,
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("svc") && s.contains("Idle")),
        "the svc row never armed Idle; last screen:\n{}",
        tui.screen()
    );

    // The first run nests: deep → four tool leaves, all painted in the open peek.
    tui.send(b" ");
    tui.send(b"t");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("tool-alpha")
            && s.contains("tool-bravo")
            && s.contains("tool-charlie")),
        "the first (nested) run never painted its tool leaves; last screen:\n{}",
        tui.screen()
    );

    // Three more runs, each a lone failed guard. Every one is waited out on disk (a run dir
    // per run, under the `grp.svc` identity) so the peek is asserted against a settled history, not
    // a race — and so a regression shows up as *three* stacked guard rows, not a one-fold slip.
    let runs = runs_root(dir.path()).join("grp.svc");
    let run_dirs = || std::fs::read_dir(&runs).into_iter().flatten().count();
    let mut settled = run_dirs(); // the nested run's dir, beside whatever the arm left
    for run in 1..=3 {
        tui.send(b"t");
        let deadline = std::time::Instant::now() + BUDGET;
        while std::time::Instant::now() < deadline && run_dirs() <= settled {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            run_dirs() > settled,
            "childless run {run} never landed a run dir under {}",
            runs.display()
        );
        settled = run_dirs();
    }

    const GUARD: &str = "test ! -f ran.marker";
    assert!(
        tui.wait_until(BUDGET, |s| !s.contains(GUARD)
            && s.contains("deep")
            && s.contains("tool-alpha")
            && s.contains("tool-charlie")),
        "the peek did not hold the last run with content across three childless ones \
         (the nested branch, no stacked guard rows); last screen:\n{}",
        tui.screen()
    );

    detach_and_drain(tui, daemon);
}

/// The per-service **run-tree view** over the wire (ADR-0068): a service runs a
/// proc whose one command (`false`) fails, so a real trace folds `wf greet → ⚙ false`
/// over the control wire. `o` is a client-**local** `UiIntent::TreeOpen` that
/// flips the dashboard into the collapsible run tree — the default run view; the painted
/// screen then carries the
/// `└─` connector, the `⊟`/`⊞` chevron, and the failing node's `✗` status glyph — chrome
/// no other view shows. The tree fills forward (live-only attach), so the short interval +
/// `wait_until` covers the attach-before-run race.
#[test]
fn top_tree_view_opens_and_renders_the_run_tree() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "core"; import "core:interval"
greet :: proc() {
  $ false
}

svc :: service(interval) {
  every 200ms

  on_run(run: core.Run) {
    greet()
  }
}
"#,
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    // Wait for the svc row so `o` lands on a rendered service rather than racing the first frame.
    // The board boots flat with the cursor on the one service (ADR-0066 amendment).
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("svc")),
        "the svc row never rendered; last screen:\n{}",
        tui.screen()
    );

    // `o` opens the run view on the log and `Tab` shows the tree pane; a real run folds
    // `wf greet → ⚙ false(Failed)` over the wire, so the tree pane redraws with the connector,
    // a chevron, and the failing `✗`.
    tui.send(b"o");
    tui.send(b"\t");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Tree")
            && s.contains("└─")
            && (s.contains('⊟') || s.contains('⊞'))
            && s.contains('✗')),
        "the run tree pane never rendered its connector + chevron + `✗`; last screen:\n{}",
        tui.screen()
    );

    // `Esc` returns to the list — the `Service` column header comes back, the run-view chrome goes.
    tui.send(b"\x1b");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Service")
            && !s.contains("o/Esc back")),
        "the tree view never returned to the list; last screen:\n{}",
        tui.screen()
    );

    detach_and_drain(tui, daemon);
}

/// **Observed end to end**: a silent command's `OUT` cell is a real `0 ln`, not the old `─`.
/// A service calls a proc whose one command (`true`) prints nothing and succeeds, so a
/// real trace folds `wf silent → ⚙ true(Ok)` over the wire. Once the client opens the run
/// tree (`o`), the painted `⚙ true` row carries `0 ln` under `OUT` (it ran, it was silent) —
/// the em dash that used to mimic a value is gone. The unit tests pin every kind/status cell;
/// this proves the real-zero path paints across the whole chain.
#[test]
fn top_tree_view_renders_a_silent_command_as_zero_lines() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "core"; import "core:interval"
silent :: proc() {
  $ true
}

svc :: service(interval) {
  every 200ms

  on_run(run: core.Run) {
    silent()
  }
}
"#,
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    // Wait for the svc row so `o` lands on a rendered service rather than racing the first frame.
    // The board boots flat with the cursor on the one service (ADR-0066 amendment).
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("svc")),
        "the svc row never rendered; last screen:\n{}",
        tui.screen()
    );

    // `o` then `Tab` shows the run tree; a real run folds `wf silent → ⚙ true(Ok)` over the
    // wire, so the tree redraws with the silent command's `OUT` reading a real `0 ln`
    // (never `─`).
    tui.send(b"o");
    tui.send(b"\t");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Tree") && s.contains("0 ln")),
        "the run tree never rendered a silent command's `0 ln` OUT cell; last screen:\n{}",
        tui.screen()
    );

    detach_and_drain(tui, daemon);
}

/// A daemon runs one service whose run writes a sentinel then **blocks** (`sleep 300`), so a
/// single SIGTERM leaves the daemon draining with in-flight work for the whole test window.
/// Once the sentinel proves the run is in flight, SIGTERM drains the daemon — **no wire signal
/// existed for this before** — and the first client attaches and reads `Quitting`. A second
/// SIGTERM forces the wedged run down so the daemon exits (130).
#[test]
fn top_reattach_mid_drain_still_reads_quitting() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "core"; import "core:interval"
svc :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    $ touch drain.sentinel; sleep 300
  }
}
"#,
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );
    // The run is in flight (its first step touched the sentinel; the second blocks), so the
    // drain below has in-flight work and lingers in Phase 2 for the whole window.
    assert!(
        wait_for(&dir.path().join("drain.sentinel"), BUDGET),
        "the blocking run never started"
    );

    // A single SIGTERM drains the daemon — the case that produced no wire signal today.
    signal_child(&daemon, libc::SIGTERM);

    // First attach, mid-drain: the header reads `Quitting`, not `Running`, and the one
    // blocking run rides the label as a compact `(1 busy)` suffix (not `draining 1 in-flight`).
    let first = spawn_captured(dir.path(), &["top"]);
    assert!(
        first.wait_until(BUDGET, |s| s.contains("Quitting") && s.contains("(1 busy)")),
        "an attach mid-drain never rendered `Quitting … (1 busy)`; last screen:\n{}",
        first.screen()
    );
    // Detach the first client (exit 0); the daemon keeps draining.
    first.send(b"q");
    assert_eq!(
        first.wait_exit(BUDGET).status.code(),
        Some(0),
        "the first client detaches with exit 0, leaving the daemon draining"
    );

    let second = spawn_captured(dir.path(), &["top"]);
    assert!(
        second.wait_until(BUDGET, |s| s.contains("Quitting")),
        "a re-attach mid-drain never rendered Quitting (the reported bug); last screen:\n{}",
        second.screen()
    );
    second.send(b"q");
    assert_eq!(
        second.wait_exit(BUDGET).status.code(),
        Some(0),
        "the second client detaches with exit 0"
    );

    // A second interrupt forces the wedged run down so the daemon exits (forced → 130).
    signal_child(&daemon, libc::SIGTERM);
    assert_eq!(
        wait_or_kill(daemon, BUDGET).status.code(),
        Some(130),
        "a second interrupt forces the drain and the daemon exits 130"
    );
}

///
/// Driven adversarially: the daemon is deliberately let run until its header uptime is a
/// two-digit seconds value *before* the SIGTERM, so a drain that reports the uptime is
/// unmistakable from one that reports its own age. Then a **second** client attaches
/// mid-drain — the late-attach path, which has no local stamp — and must read the drain's
/// true age rather than the age of its own connection.
#[test]
fn top_drain_header_counts_the_drain_not_the_daemon_uptime() {
    let dir = dir_with_tree(
        r#"import "core"; import "core:interval"
staubchen_north :: service(interval) {
  // In package main ⇒ top-level, so the drained service is on the grid the
  // moment either client attaches.
  every 100ms

  on_run(run: core.Run) {
    $ touch drain.sentinel; sleep 300
  }
}
"#,
        &[],
    );

    /// The header's state elapsed, read off the drawn row: the token after the state word.
    fn elapsed_after(screen: &str, word: &str) -> Option<String> {
        let head = screen.lines().next()?;
        let rest = head.split_once(&format!("{word} "))?.1;
        Some(rest.split_whitespace().next()?.to_string())
    }
    /// A `<n>s` elapsed as seconds; `None` for any coarser shape (`1m 2s`, `12h 7m`).
    fn secs(elapsed: &str) -> Option<u64> {
        elapsed.strip_suffix('s')?.parse().ok()
    }

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );
    assert!(
        wait_for(&dir.path().join("drain.sentinel"), BUDGET),
        "the blocking run never started"
    );

    // Let the daemon age first, watching its uptime on a real client, so the drain's age and
    // the uptime are far enough apart to tell apart. Driven by what rendered — the wait is
    // the uptime reaching 4s, never a fixed sleep.
    let watcher = spawn_captured(dir.path(), &["top"]);
    assert!(
        watcher.wait_until(BUDGET, |s| elapsed_after(s, "Running")
            .as_deref()
            .and_then(secs)
            .is_some_and(|n| n >= 4)),
        "the daemon's uptime never reached 4s; last screen:\n{}",
        watcher.screen()
    );
    let uptime_at_drain = elapsed_after(&watcher.screen(), "Running")
        .and_then(|e| secs(&e))
        .expect("a seconds-scale uptime");

    // The drain edge. The attached client's number must RESET to the drain's own age — the
    // regression is precisely that it did not move when the word did.
    signal_child(&daemon, libc::SIGTERM);
    assert!(
        watcher.wait_until(BUDGET, |s| elapsed_after(s, "Quitting")
            .as_deref()
            .and_then(secs)
            .is_some_and(|n| n < uptime_at_drain)),
        "the drain header never counted the drain (uptime at the edge was \
         {uptime_at_drain}s); last screen:\n{}",
        watcher.screen()
    );
    // …and it ticks: a drain is a clock the operator sits and watches.
    let first = elapsed_after(&watcher.screen(), "Quitting")
        .and_then(|e| secs(&e))
        .expect("a seconds-scale drain age");
    assert!(
        watcher.wait_until(BUDGET, |s| elapsed_after(s, "Quitting")
            .as_deref()
            .and_then(secs)
            .is_some_and(|n| n > first)),
        "the drain age never advanced past {first}s; last screen:\n{}",
        watcher.screen()
    );

    // The late attach: a client with no local stamp for an edge that happened before it
    // connected. It must read the drain's age off the wire, not `0s`.
    let late = spawn_captured(dir.path(), &["top"]);
    assert!(
        late.wait_until(BUDGET, |s| s.contains("■ Quitting")),
        "the late client never rendered the drain; last screen:\n{}",
        late.screen()
    );
    let late_age = elapsed_after(&late.screen(), "Quitting")
        .and_then(|e| secs(&e))
        .expect("a seconds-scale drain age on the late client");
    assert!(
        late_age >= first,
        "the late client restarted the drain clock at its own attach ({late_age}s < {first}s)"
    );
    assert!(
        late_age < uptime_at_drain + 60,
        "the late client is showing the daemon's uptime, not the drain ({late_age}s)"
    );

    drop(late);
    drop(watcher);
    // Force the wedged run down so the daemon exits (forced → 130).
    signal_child(&daemon, libc::SIGTERM);
    assert_eq!(
        wait_or_kill(daemon, BUDGET).status.code(),
        Some(130),
        "a second interrupt forces the drain and the daemon exits 130"
    );
}

/// The whole run — `■`, `Quitting`, the uptime, the inter-word spaces and the `(1 busy)`
/// suffix — carries one hue, and that hue is the very one the `■ Stopping` badge paints on the
/// service row below it (both sourced from `Badge::Stopping`, so neither can drift alone). The
/// identity prefix left of the glyph and the telemetry cluster right of the segment stay
/// uncoloured, so the tint neither leaks nor swallows the pad.
#[test]
fn top_drain_header_paints_the_whole_segment_in_the_stopping_hue() {
    let dir = dir_with_tree(
        r#"import "core"; import "core:interval"
staubchen_north :: service(interval) {
  // In package main ⇒ top-level (no group header to collapse over it), so the
  // drained service's badge row is on the grid the moment the client attaches.
  every 100ms

  on_run(run: core.Run) {
    $ touch drain.sentinel; sleep 300
  }
}
"#,
        &[],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );
    assert!(
        wait_for(&dir.path().join("drain.sentinel"), BUDGET),
        "the blocking run never started"
    );
    // SIGTERM leaves the daemon draining that wedged run for the whole window, so the client
    // paints a stable `Quitting … (1 busy)` header to read.
    signal_child(&daemon, libc::SIGTERM);

    let top = spawn_captured(dir.path(), &["top"]);
    assert!(
        top.wait_until(BUDGET, |s| s.contains("■ Quitting")
            && s.contains("(1 busy)")
            && s.contains("■ Stopping")),
        "the drain frame never rendered the header segment beside a Stopping badge; \
         last screen:\n{}",
        top.screen()
    );

    // The segment's extent, taken off the grid in **cells** (never byte offsets — the `■` and
    // the service's `ä` are multi-byte): the `■` glyph through the closing `)` of the suffix.
    let header = top.row_cells(0);
    // A never-written cell reads `""`, so blanks must be restored for the failure message to
    // show the row as the eye sees it.
    let text: String = header
        .iter()
        .map(|(c, _)| if c.is_empty() { " " } else { c.as_str() })
        .collect();
    let start = header
        .iter()
        .position(|(c, _)| c == "■")
        .expect("the header's drain glyph");
    let end = header[start..]
        .iter()
        .position(|(c, _)| c == ")")
        .map(|i| start + i + 1)
        .expect("the `(1 busy)` suffix");
    let hue = header[start].1;
    assert_ne!(hue, vt100::Color::Default, "the drain glyph is tinted");
    for (x, (cell, fg)) in header.iter().enumerate().take(end).skip(start) {
        assert_eq!(
            *fg,
            hue,
            "column {x} ({cell:?}) breaks the drain segment's hue in {:?}",
            text.trim_end()
        );
    }
    // Neither neighbour is swept up: the `afkd <ver> · ` prefix and the telemetry cluster.
    assert_eq!(
        header[start - 1].1,
        vt100::Color::Default,
        "the identity prefix stays plain"
    );
    let last = header
        .iter()
        .rposition(|(c, _)| !c.trim().is_empty())
        .expect("the right telemetry cluster is drawn");
    assert!(last >= end, "the telemetry cluster sits past the segment");
    assert_eq!(
        header[last].1,
        vt100::Color::Default,
        "the telemetry cluster stays plain"
    );

    // Parity, on one grid: the header's drain glyph and hue ARE the `Stopping` badge's.
    let (badge_row, badge_col) = (1..40u16)
        .find_map(|r| {
            let cells = top.row_cells(r);
            let row: String = cells
                .iter()
                .map(|(c, _)| if c.is_empty() { " " } else { c.as_str() })
                .collect();
            row.contains("■ Stopping")
                .then(|| cells.iter().position(|(c, _)| c == "■").map(|c| (r, c)))
                .flatten()
        })
        .expect("the drained service wears the Stopping badge");
    let badge_cells = top.row_cells(badge_row);
    let badge = &badge_cells[badge_col];
    assert_eq!(header[start].0, badge.0, "same glyph as the badge");
    assert_eq!(hue, badge.1, "same hue as the badge");

    top.send(b"q");
    assert_eq!(top.wait_exit(BUDGET).status.code(), Some(0));
    // A second interrupt forces the wedged run down so the daemon exits (forced → 130).
    signal_child(&daemon, libc::SIGTERM);
    assert_eq!(
        wait_or_kill(daemon, BUDGET).status.code(),
        Some(130),
        "a second interrupt forces the drain and the daemon exits 130"
    );
}

/// The drain **footer**, read off a real client's grid: a wedged service can hold a drain for
/// an hour, so this is the footer an operator stares at the whole time. It must be the normal
/// contextual legend — every key that still works is still advertised — minus exactly the
/// one verb `top_command` refuses while quitting, the reload, and it must not restate the
/// drain the header above it already reports. The service verbs stay: a quit serves them
/// per service, by its band, and answers the ones it will not serve itself (ADR-0026's
/// 2026-10-07 amendment).
///
/// The fixture is the adversarial one: the service is wedged in `Stopping`, which off-drain is
/// the single state that advertises the *most* keys (`x force-stop` fills its otherwise-empty
/// slot, `s`/`r`/`Ctrl+R` ride alongside). Being in package main puts it on the grid — and
/// under the cursor — the moment the client attaches.
#[test]
fn top_drain_footer_keeps_the_legend_minus_the_refused_keys() {
    let dir = dir_with_tree(
        r#"import "core"; import "core:interval"
staubchen_north :: service(interval) {
  // In package main ⇒ top-level, so the cursor lands on the service row (not a
  // collapsed group header) and the footer under test is the service-row one.
  every 100ms

  on_run(run: core.Run) {
    $ touch drain.sentinel; sleep 300
  }
}
"#,
        &[],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );
    assert!(
        wait_for(&dir.path().join("drain.sentinel"), BUDGET),
        "the blocking run never started"
    );
    signal_child(&daemon, libc::SIGTERM);

    let top = spawn_captured(dir.path(), &["top"]);
    assert!(
        top.wait_until(BUDGET, |s| s.contains("■ Quitting")
            && s.contains("(1 busy)")
            && s.contains("q quit")),
        "the drain frame never rendered a header + a footer legend; last screen:\n{}",
        top.screen()
    );
    let screen = top.screen();

    // Every still-live affordance is still on the line: the two inspection views, the peek,
    // nav, filter, the busy lens, help and quit. The lens is the pointed one — it is a pure
    // view toggle, so the drain must not swallow it, and a lensed drain board is exactly how
    // an operator watches the last services settle.
    for live in [
        "o output",
        "i info",
        "Enter peek",
        "g/G first/last",
        "b busy ○",
        "/ find",
        "? help",
        "q quit",
    ] {
        assert!(
            screen.contains(live),
            "the drain footer dropped the live hint {live:?}; screen:\n{screen}"
        );
    }
    // The service verbs a quit serves are still advertised — the `force-stop` this very
    // `Stopping` row offers among them, since a quit serves an abandon too — and the refused
    // reload is not.
    for served in ["x force-stop", "s start", "r restart"] {
        assert!(
            screen.contains(served),
            "the drain footer dropped the served {served:?}; screen:\n{screen}"
        );
    }
    assert!(
        !screen.contains("Ctrl+R reload"),
        "the drain footer advertises the refused reload; screen:\n{screen}"
    );
    // The drain is reported once, by the header: no footer banner, and the `(N busy)` count
    // occurs exactly once across the whole grid. The *count* is what is counted, not the word
    // — the footer's `b busy ○` lens cell is a key hint whose `○` reports the lens and names
    // no number, so it is not a restatement.
    assert!(
        !screen.contains("draining"),
        "the footer restates the drain; screen:\n{screen}"
    );
    assert_eq!(
        screen.matches("busy)").count(),
        1,
        "the drain count appears exactly once on screen:\n{screen}"
    );

    // The `?` overlay agrees: the same rule, on the fuller legend. `Reload config` is refused
    // and gone; the navigation and inspection rows are still promised.
    top.send(b"?");
    assert!(
        top.wait_until(BUDGET, |s| s.contains("Help")
            && s.contains("Move selection")),
        "the drained help overlay never rendered its legend; last screen:\n{}",
        top.screen()
    );
    let help = top.screen();
    for live in [
        "Move selection",
        "First / last",
        "Output",
        "Info view",
        "Find (filter)",
    ] {
        assert!(
            help.contains(live),
            "the drained help overlay dropped {live:?}; screen:\n{help}"
        );
    }
    for served in [
        "Start service",
        "Stop service",
        "Run now",
        "Restart service",
    ] {
        assert!(
            help.contains(served),
            "the drained help overlay dropped the served {served:?}; screen:\n{help}"
        );
    }
    assert!(
        !help.contains("Reload config"),
        "the drained help overlay advertises the refused reload; screen:\n{help}"
    );

    // Close the overlay before detaching (`q` is captured by the overlay's own translator).
    top.send(b"?");
    assert!(
        top.wait_until(BUDGET, |s| !s.contains("Move selection")),
        "the help overlay never closed; last screen:\n{}",
        top.screen()
    );
    // The refused reload is not swallowed silently: pressed anyway, it writes nothing and the
    // footer says why — on its own row, for its 4 s, in place of the legend checked above
    // (which is why that check runs first).
    top.send(b"\x12");
    assert!(
        top.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.trim() == "✕ The daemon is shutting down")),
        "a refused `Ctrl+R` during the drain never said why; last screen:\n{}",
        top.screen()
    );
    top.send(b"q");
    assert_eq!(top.wait_exit(BUDGET).status.code(), Some(0));
    signal_child(&daemon, libc::SIGTERM);
    assert_eq!(
        wait_or_kill(daemon, BUDGET).status.code(),
        Some(130),
        "a second interrupt forces the drain and the daemon exits 130"
    );
}

/// End to end: a cooperative stop from
/// **another service's DSL**, with `wait true`, on a service whose run blocks — and the stop
/// waits for the run, forever, rather than abandoning it. `worker` runs, touches
/// `worker.running`, then blocks on a test-created `RELEASE` sentinel (a run held open with no
/// wall-clock bound). `stopper` runs, waits for `worker.running`, touches `stopper.stopping`,
/// then runs `daemon.stop(worker, wait=true)` and — only when that returns — touches
/// `stopper.returned`.
///
/// Before this change the supervisor abandoned `worker`'s join after a 300-second grace,
/// marking it `Stopped` while its thread ran on, logging that it had abandoned the join, and
/// resolving the waiter `Undelivered` early. Now: while the run is in flight `worker` keeps
/// running — `afkd top` reads it `Busy`, then `Stopping` once the `daemon.stop` dispatches (the
/// engine announces its own `Running → Stopping` on the DSL stop; there is no client keypress
/// to paint an optimistic badge), and never `Stopped` until the run ends. `stopper.returned`
/// does **not** exist, and no run
/// log records an abandoned join; the run outlives the observation window with no escalation.
/// Only once
/// `RELEASE` lets the run finish does `worker` settle `Stopped` (proving the stop reached the
/// client) and the waiter return — so `stopper.returned` appears strictly **after** the run
/// ended, the happens-after that proves `wait=true` rode the real edge rather than an early
/// abandon.
#[test]
fn top_stop_from_another_services_dsl_waits_for_the_run() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "core"; import "core:daemon"; import "core:interval"
worker :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    if sh("test ! -f worker.running").ok {
      $ touch worker.running
      $ until [ -f RELEASE ]; do sleep 0.05; done
    }
  }
}

stopper :: service(interval) {
  every 150ms

  on_run(run: core.Run) {
    if sh("test ! -f stopper.started").ok {
      $ touch stopper.started
      $ until [ -f worker.running ]; do sleep 0.05; done
      $ touch stopper.stopping
      daemon.stop(worker, wait=true)
      $ touch stopper.returned
    }
  }
}
"#,
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    // The client attaches and folds `worker`'s run: it renders `Busy`.
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("worker") && s.contains("Busy")),
        "worker never rendered Busy; last screen:\n{}",
        tui.screen()
    );

    // `stopper` has waited for `worker.running` and issued `daemon.stop(worker, wait=true)`.
    // With `worker`'s run still blocked on `RELEASE`, the wait must NOT have returned:
    // `stopper.returned` does not exist, and nothing was abandoned (no join-abandon log).
    assert!(
        wait_for(&dir.path().join("stopper.stopping"), BUDGET),
        "stopper never reached its `daemon.stop(worker)`"
    );
    assert!(
        !dir.path().join("stopper.returned").exists(),
        "the waiting stop returned before the run finished"
    );
    // The core of it: the DSL `daemon.stop` (no keypress, no client optimistic edge)
    // announces its own `Running → Stopping`, so `afkd top` renders `worker` `Stopping` while
    // its run is still blocked on `RELEASE` — the transition that was silent before this fix.
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("worker") && s.contains("Stopping")),
        "worker never rendered Stopping while its DSL-issued stop was in flight; last screen:\n{}",
        tui.screen()
    );
    // And the client never shows `worker` `Stopped` while its thread is still running — the
    // exact lie the deleted escalation told at 300s (`Stopping` does not contain `Stopped`).
    assert!(
        !tui.screen().contains("Stopped"),
        "worker rendered Stopped while its run was still in flight; screen:\n{}",
        tui.screen()
    );
    for log in run_logs(dir.path(), "grp.worker") {
        let body = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(
            !body.contains("abandoning join") && !body.contains("timed out"),
            "the supervisor abandoned a live thread — {log:?}:\n{body}"
        );
    }

    // Let the run finish: `worker` settles `Stopped` (proving the real stop reached the
    // client), and the `wait=true` waiter returns at that moment, so `stopper.returned` now
    // appears — strictly after the run ended.
    std::fs::write(dir.path().join("RELEASE"), b"").expect("create RELEASE sentinel");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("worker") && s.contains("Stopped")),
        "worker never settled Stopped after its run was released; last screen:\n{}",
        tui.screen()
    );
    assert!(
        wait_for(&dir.path().join("stopper.returned"), BUDGET),
        "the waiting stop never returned after the run finished"
    );

    detach_and_drain(tui, daemon);
}

/// `worker`'s run blocks on a `RELEASE` sentinel, so the stop has a real drain window (unlike
/// the instant-run round-trip test, which snaps straight to `Stopped`). The client attaches
/// and renders `worker` `Busy`; pressing `x` folds **both** the client's optimistic `Stopping`
/// edge (minted at the keypress) and the engine's `service_stopping` (announced at the token
/// flip) — idempotently, the row stays `Stopping`. Only once `RELEASE` lets the run finish
/// does the join land and the row settle `Stopped`.
#[test]
fn top_operator_x_stop_shows_stopping_then_settles_stopped() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "core"; import "core:interval"
worker :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    if sh("test ! -f worker.running").ok {
      $ touch worker.running
      $ until [ -f RELEASE ]; do sleep 0.05; done
    }
  }
}
"#,
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    // The client attaches and folds `worker`'s blocked run: it renders `Busy`. // The board boots flat with the cursor on the one service (ADR-0066 amendment),
    // so `x` mints its per-service optimistic edge with no navigation step.
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("worker") && s.contains("Busy")),
        "worker never rendered Busy; last screen:\n{}",
        tui.screen()
    );

    // `x` sends a wire `Stop`; the client paints an optimistic `Stopping` and the engine
    // announces its own `service_stopping` at the token flip — both fold to the same badge.
    // With the run still blocked on `RELEASE`, the row shows `Stopping`, not yet `Stopped`.
    tui.send(b"x");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("worker") && s.contains("Stopping")),
        "worker never rendered Stopping after `x`; last screen:\n{}",
        tui.screen()
    );

    // Release the run: the join lands and the row settles `Stopped` — the double-emit on the
    // keypress path changed nothing observable beyond the honest `Stopping` window.
    std::fs::write(dir.path().join("RELEASE"), b"").expect("create RELEASE sentinel");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("worker") && s.contains("Stopped")),
        "worker never settled Stopped after its run was released; last screen:\n{}",
        tui.screen()
    );

    detach_and_drain(tui, daemon);
}

/// Both halves are snapshot-seeded state — the second client never saw the `ServiceStopping`
/// broadcast and never pressed a key, so its badge can only have come from `Meta::Snapshot`'s
/// coarse `state`. Before this change the restart's drain arm announced nothing, so that snapshot
/// still read `busy` and the second client painted `▶ Busy` with a live `x stop` — an `x` there
/// *cancels* the pending re-arm.
///
/// `worker`'s first run blocks on a `RELEASE` sentinel, holding the drain window open across
/// the detach/re-attach; `HOLD_INIT`, created only after the board has painted `Busy`, is what
/// opens an observable `Starting` window on the **re-arm** (the boot `on_start` passes at once, so
/// the service is genuinely running before the `r`).
#[test]
fn top_operator_r_restart_reads_stopping_then_starting_across_a_reattach() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "core"; import "core:interval"
worker :: service(interval) {
  every 100ms

  on_start() {
    $ while [ -f HOLD_INIT ]; do sleep 0.05; done
  }
  on_run(run: core.Run) {
    if sh("test ! -f worker.running").ok {
      $ touch worker.running
      $ until [ -f RELEASE ]; do sleep 0.05; done
    }
  }
}
"#,
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    // The board boots flat with the cursor on the one service (ADR-0066 amendment), so `r`
    // needs no navigation step. The first run is blocked on `RELEASE`: the row reads `Busy`.
    let first = attach_and_wait_for_board(dir.path());
    assert!(
        first.wait_until(BUDGET, |s| s.contains("worker") && s.contains("Busy")),
        "worker never rendered Busy; last screen:\n{}",
        first.screen()
    );

    // Arm the re-arm's `on_start` to block *before* the restart, so the `Starting` window below is
    // held open by a sentinel rather than raced for.
    std::fs::write(dir.path().join("HOLD_INIT"), b"").expect("create the HOLD_INIT sentinel");

    // `r` sends a wire `Restart`. Waiting on the daemon's own transcript is what proves the
    // keypress crossed the socket — the client's `Stopping` here is its optimistic edge, and
    // the whole point of this test is that the badge must not depend on it.
    first.send(b"r");
    assert!(
        wait_for_log_count(dir.path(), "restart grp.worker", 1),
        "the `r` never reached the daemon as a control; last screen:\n{}",
        first.screen()
    );
    assert!(
        first.wait_until(BUDGET, |s| s.contains("worker") && s.contains("Stopping")),
        "the pressing client never rendered Stopping after `r`; last screen:\n{}",
        first.screen()
    );
    first.send(b"q");
    assert_eq!(
        first.wait_exit(BUDGET).status.code(),
        Some(0),
        "the first client detaches with exit 0, leaving the restart draining"
    );

    // The reported symptom, inverted: a client that attached *after* the `r` reads the same
    // `Stopping`, seeded from the snapshot's coarse state. Read off the row, not the screen,
    // so a `Stopping` word anywhere else cannot satisfy it.
    let second = attach_and_wait_for_board(dir.path());
    assert!(
        second.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("worker") && l.contains("Stopping"))),
        "a re-attach mid-restart never rendered Stopping (the reported bug); last screen:\n{}",
        second.screen()
    );

    // Release the run: the drain's join lands and `finish_stop` re-arms, so the second client
    // — still having pressed nothing — moves to `Starting` and holds it for as long as the
    // re-arm's `on_start` blocks on `HOLD_INIT`.
    std::fs::write(dir.path().join("RELEASE"), b"").expect("create the RELEASE sentinel");
    assert!(
        second.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("worker") && l.contains("Starting"))),
        "the re-arm's init never surfaced as Starting on the re-attached client; last \
         screen:\n{}",
        second.screen()
    );

    // `on_start` returns: the engine's `service_armed` settles the card `Idle`. The interval keeps
    // beating, but `worker.running` already exists so every later run is a skipped `if`.
    std::fs::remove_file(dir.path().join("HOLD_INIT")).expect("release the init");
    assert!(
        second.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("worker") && l.contains("Idle"))),
        "worker never settled Idle once its init finished; last screen:\n{}",
        second.screen()
    );

    detach_and_drain(second, daemon);
}

/// It is the compound of the two halves this change moves: the restart announces its drain
/// (so the reconnect reads `Stopping` rather than `Busy`), and the `Stopping` card is what
/// the force gate is keyed on (`top.rs`'s `Control::StopSelected` force arm). Today the same
/// reconnect reads `Busy`, so `x` there sends a plain `Stop` — which the supervisor takes as
/// *cancel the pending re-arm* — and a wedged restart cannot be abandoned from a fresh client
/// at all.
///
/// The wedge is the FIFO of [`top_force_stops_a_wedged_service_and_reclaims_it_on_the_join`]:
/// `cat wedge.fifo` blocks on the open with no writer, so the restart's drain can never
/// complete on its own. `Force` SIGKILLs that group, the abandoned thread joins at once, and
/// `finish_stop` reclaims the entry — from a `Restarting` state, which its `Stopping |
/// Restarting` arm takes exactly as it takes a plain stop's.
#[test]
fn top_a_reattached_client_force_stops_a_restart_it_did_not_start() {
    use std::os::unix::ffi::OsStrExt;

    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "core"; import "core:manual"
wedged :: service(manual) {
  on_run(run: core.Run) {
    $ cat wedge.fifo
  }
}
"#,
        )],
    );
    let fifo = dir.path().join("wedge.fifo");
    let cpath = std::ffi::CString::new(fifo.as_os_str().as_bytes()).expect("fifo path");
    assert_eq!(
        unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) },
        0,
        "mkfifo failed"
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let first = attach_and_wait_for_board(dir.path());
    assert!(
        first.wait_until(BUDGET, |s| s.contains("wedged") && s.contains("Idle")),
        "wedged never armed Idle; last screen:\n{}",
        first.screen()
    );

    // `t` runs the `manual` service → `cat wedge.fifo` blocks → the card goes `Busy`.
    first.send(b"t");
    assert!(
        first.wait_until(BUDGET, |s| s.contains("Busy")),
        "wedged never went Busy after `t`; last screen:\n{}",
        first.screen()
    );

    // `r`, not `x`: the drain this test abandons is a **restart's**.
    first.send(b"r");
    assert!(
        wait_for_log_count(dir.path(), "restart grp.wedged", 1),
        "the `r` never reached the daemon as a control; last screen:\n{}",
        first.screen()
    );
    assert!(
        first.wait_until(BUDGET, |s| s.contains("Stopping")),
        "the pressing client never rendered Stopping after `r`; last screen:\n{}",
        first.screen()
    );
    first.send(b"q");
    assert_eq!(
        first.wait_exit(BUDGET).status.code(),
        Some(0),
        "the first client detaches with exit 0, leaving the restart wedged"
    );

    // The re-attach: `Stopping` on the row, and the `x` cell reading `force-stop` — **live**,
    // read off its hue, since every operator cell is printed whatever its weight and a bare
    // `contains` would pass on a dim one.
    let second = attach_and_wait_for_board(dir.path());
    assert!(
        second.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("wedged") && l.contains("Stopping"))
            && s.contains("x force-stop")),
        "a re-attach mid-restart never offered force-stop on a Stopping row; last screen:\n{}",
        second.screen()
    );
    assert_eq!(
        footer_key_is_live(&second, "x force-stop"),
        Some(true),
        "the force-stop cell must be live on the re-attached client; last screen:\n{}",
        second.screen()
    );

    // The gesture itself, from the client that started nothing: `x` opens the confirm, `y`
    // sends the `Force`. The SIGKILL frees `cat`, the abandoned thread joins, and
    // `finish_stop` reclaims the `Restarting` entry to a parked `Stopped`.
    second.send(b"x");
    assert!(
        second.wait_until(BUDGET, |s| s.contains("Force-stop 1 stuck service?")),
        "the second `x` never opened the force-stop confirm; last screen:\n{}",
        second.screen()
    );
    second.send(b"y");
    assert!(
        second.wait_until(BUDGET, |s| s.contains("Stopped")
            && !s.to_lowercase().contains("reconnecting")),
        "the forced restart never reclaimed to Stopped (or the daemon died); last screen:\n{}",
        second.screen()
    );

    detach_and_drain(second, daemon);
}

///
/// This is the fold that was actively lying: `rearm` emits `service_paused(false)` *before* it
/// spawns the thread, and both the wire fold and the status file mapped `paused == false` to
/// `armed`/`idle`, so a service eight seconds into a blocking `on_start` reported as parked-armed
/// on every surface. `on_start` here blocks on a `RELEASE` sentinel and then reads a `FAIL` one,
/// so the window is held open by hand and both settles — `Idle` on success, `Crashed` on an
/// init fault — are driven on the same fixture.
///
/// It carries this change's **surface-parity** claim too. `paused == false` is one datum folded
/// independently by two surfaces — `host::BroadcastReporter` for the wire seed and
/// `StatusHandle` for `status.json` — which is exactly the shape that drifts when each is
/// tested alone. Both are read here over the *same* held-open `on_start` window on one live
/// daemon: the board must paint `Starting` and `afkd status` must say `starting` at the same
/// instant. A synthetic fixture could only assert two hand-written words; this asserts the two
/// production folds agree about one real service.
#[test]
fn top_operator_s_start_holds_starting_through_init_across_a_reattach() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "core"; import "core:interval"
svc :: service(interval) {
  every 1h

  autostart false

  on_start() {
    $ until [ -f RELEASE ]; do sleep 0.05; done
    $ test ! -f FAIL
  }
  on_run(run: core.Run) {
    $ true
  }
}
"#,
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let first = attach_and_wait_for_board(dir.path());
    assert!(
        first.wait_until(BUDGET, |s| s.contains("svc") && s.contains("Stopped")),
        "the parked svc row never rendered Stopped; last screen:\n{}",
        first.screen()
    );

    // `s` arms it; `on_start` blocks on the absent `RELEASE`, so the `Starting` window stays open
    // until this test closes it. The transcript wait is what proves the control landed.
    first.send(b"s");
    assert!(
        wait_for_log_count(dir.path(), "start grp.svc", 1),
        "the `s` never reached the daemon as a control; last screen:\n{}",
        first.screen()
    );
    assert!(
        first.wait_until(BUDGET, |s| s.contains("svc") && s.contains("Starting")),
        "the pressing client never rendered Starting after `s`; last screen:\n{}",
        first.screen()
    );
    first.send(b"q");
    assert_eq!(
        first.wait_exit(BUDGET).status.code(),
        Some(0),
        "the first client detaches with exit 0, leaving the arm mid-init"
    );

    // The reported symptom: a client attaching mid-`on_start` used to paint `● Idle` within a
    // beat, because the snapshot's coarse state read `armed`. It reads `starting` now.
    let second = attach_and_wait_for_board(dir.path());
    assert!(
        second.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("svc") && l.contains("Starting"))),
        "a re-attach mid-init never rendered Starting (the reported bug); last screen:\n{}",
        second.screen()
    );

    // The second surface over the same live window: `afkd status` reads the status file, whose
    // own `paused(false)` fold used to say `idle`. Both operator surfaces must agree.
    let starting = status_line_containing(dir.path(), "svc", "starting");
    assert!(
        starting.contains("starting"),
        "`afkd status` must report a mid-init service as starting: {starting:?}"
    );

    // `x` and `r` are **live** on a `Starting` card — read off the hue, since both cells
    // are printed whatever their weight. A service still running its `on_start` holds a live
    // `StopToken`, so both keys genuinely act.
    assert_eq!(
        footer_key_is_live(&second, "x stop"),
        Some(true),
        "`x stop` must be live on a Starting card; last screen:\n{}",
        second.screen()
    );
    assert_eq!(
        footer_key_is_live(&second, "r restart"),
        Some(true),
        "`r restart` must be live on a Starting card; last screen:\n{}",
        second.screen()
    );

    // Pressing `x` mid-`on_start` really moves the service — the supervisor's
    // `Stop`/`Running` arm takes it, because `rearm` spawned the thread before `on_start` ran.
    second.send(b"x");
    assert!(
        wait_for_log_count(dir.path(), "stop grp.svc", 1),
        "the `x` never reached the daemon as a control; last screen:\n{}",
        second.screen()
    );
    let stopping = status_line_containing(dir.path(), "svc", "stopping");
    assert!(
        stopping.contains("stopping"),
        "an `x` on a mid-init service must move the daemon to stopping: {stopping:?}"
    );

    // Let `on_start` finish so the drained thread can exit and park the service.
    std::fs::write(dir.path().join("RELEASE"), b"").expect("create the RELEASE sentinel");
    assert!(
        second.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("svc") && l.contains("Stopped"))),
        "the stopped arm never parked the service; last screen:\n{}",
        second.screen()
    );

    // The other settle: an `on_start` that **faults** lands `Crashed`, on the same re-attached
    // client. `RELEASE` now exists, so step 1 passes at once and step 2 is the fault.
    std::fs::write(dir.path().join("FAIL"), b"").expect("arm the failing init");
    second.send(b"s");
    assert!(
        second.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("svc") && l.contains("Crashed"))),
        "a faulting init never surfaced as Crashed; last screen:\n{}",
        second.screen()
    );

    // And the recovery, once the park has joined the crashed thread (the daemon's second
    // announcement of the same crash): `s` re-arms and the card settles `Idle`.
    assert!(
        wait_for_log_count(dir.path(), "service grp.svc: crashed", 2),
        "the park never joined the crashed thread; last screen:\n{}",
        second.screen()
    );
    std::fs::remove_file(dir.path().join("FAIL")).expect("clear the init's fault");
    second.send(b"s");
    assert!(
        second.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("svc") && l.contains("Idle"))),
        "the re-`Start` never re-armed the crashed service; last screen:\n{}",
        second.screen()
    );

    detach_and_drain(second, daemon);
}

/// The **run history** end to end: every run statistic on the info view is the
/// *daemon's*, folded off its own run dirs at boot — so a client attaching to a daemon that
/// booted seconds ago reads the history of runs that completed under an **earlier** daemon,
/// with no run observed post-attach. Three real runs land on disk under one daemon (two ok of
/// ~1s and one failed, so the average has a failed sample to exclude); that daemon is drained,
/// a **fresh** one is started over the same home, and a **fresh** client attaches cold and
/// presses `i`. The service is `service(manual)`, so the second daemon runs nothing at all:
/// every number on the page can only have come off disk.
///
/// Before this change the same page read `Runs 0`, `Total run time 0s` and `Stats n/a` — the
/// client-session fold, reset by every attach — which is the reset this test would catch coming
/// back.
#[test]
fn top_reads_the_daemons_run_history_after_a_restart() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "core"; import "core:manual"
svc :: service(manual) {
  on_run(run: core.Run) {
    $ sleep 1; test ! -f FAIL
  }
}
"#,
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    // Force a run of three runs under the FIRST daemon. The packaged service writes under its
    // `pkg.name` identity (lang-v2 §3.6); a run has landed once its dir carries a
    // `trace.jsonl`, so the count of trace-bearing dirs is the settle signal (no sleeps).
    let runs = runs_root(dir.path()).join("grp.svc");
    let landed = || {
        std::fs::read_dir(&runs)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.path().join("trace.jsonl").is_file())
            .count()
    };
    let running = attach_and_wait_for_board(dir.path());
    assert!(
        running.wait_until(BUDGET, |s| s.contains("svc") && s.contains("Idle")),
        "the svc row never armed Idle; last screen:\n{}",
        running.screen()
    );
    for run in 1..=3 {
        // The third run faults: its `sleep 1` still costs the service ~1s of real run time,
        // which must reach `Total run time` and `Failures` but never `Avg run time`.
        if run == 3 {
            std::fs::write(dir.path().join("FAIL"), b"").expect("arm the failing run");
        }
        running.send(b"t");
        // Two settles per run, because the run dir is minted when the run *starts*: first the
        // dir appears (the run is under way), then the row falls back to `Idle` (it finished).
        // Running the next `t` while the service is still `Busy` would be dropped on the floor.
        let deadline = std::time::Instant::now() + BUDGET;
        while std::time::Instant::now() < deadline && landed() < run {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            landed(),
            run,
            "run {run} never persisted a run dir under {}",
            runs.display(),
        );
        assert!(
            running.wait_until(BUDGET, |s| s
                .lines()
                .any(|l| l.contains("svc") && l.contains("Idle"))),
            "run {run} never settled back to Idle; last screen:\n{}",
            running.screen()
        );
    }
    running.send(b"q");
    assert_eq!(
        running.wait_exit(BUDGET).status.code(),
        Some(0),
        "the running client detaches with exit 0"
    );

    // Drain that daemon: its in-memory counters die with it, and the three runs are now nothing
    // but directories on disk.
    signal_child(&daemon, libc::SIGINT);
    assert_eq!(
        wait_or_kill(daemon, BUDGET).status.code(),
        Some(0),
        "the first daemon drains cleanly",
    );

    // A second daemon boots over the same home and seeds its run history from those dirs.
    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the second daemon never bound its control socket"
    );

    let cold = attach_and_wait_for_board(dir.path());
    cold.send(b"i");
    assert!(
        cold.wait_until(BUDGET, |s| s.contains("afkd › grp.svc")
            && s.contains("Avg run time")),
        "the info view never opened on the cold client; last screen:\n{}",
        cold.screen()
    );
    let screen = cold.screen();
    // The value of the info-view row labelled `label`, with the panel's box borders dropped —
    // the rows render inside a bordered panel, so the trailing `│` is chrome, not value.
    let row = |label: &str| -> String {
        screen
            .lines()
            .find(|l| l.contains(label))
            .unwrap_or_else(|| panic!("no {label} row; last screen:\n{screen}"))
            .replace('│', " ")
            .split_whitespace()
            .skip(label.split_whitespace().count())
            .collect::<Vec<_>>()
            .join(" ")
    };
    // `sleep 1` twice ⇒ `1s`; the pre-card page read `n/a` here.
    assert_eq!(row("Avg run time"), "1s", "last screen:\n{screen}");
    // …and the counters beside it come off the same history: the failed run raised `Runs` and
    // `Failures`, and 3 runs of ~1s each land `Total run time` in the seconds band — never the
    // `0` / `0s` / `n/a` a client-session fold shows on a fresh attach.
    assert!(
        row("Runs").starts_with('3'),
        "Runs reads the daemon's history; last screen:\n{screen}"
    );
    assert!(
        row("Failures").starts_with('1'),
        "the failed run counted; last screen:\n{screen}"
    );
    assert!(
        row("Stats").contains("66% ok"),
        "the success rate is off the same history; last screen:\n{screen}"
    );
    assert!(
        row("Total run time").ends_with('s') && !row("Total run time").starts_with('0'),
        "the failed run's wall time counts toward the total; last screen:\n{screen}"
    );

    detach_and_drain(cold, daemon);
}

/// The per-service **info/detail view** over the wire (from `interactive_info_view_opens_and_
/// renders_the_service_detail`): `i` is a client-**local** `UiIntent::InfoToggle` that flips
/// into the detail pane — the labelled rows (`Total run time`, `Diagnostics (swallowed)`)
/// that only this view surfaces, under an `afkd › grp.svc` title. A second `i` toggles back.
#[test]
fn top_info_view_opens_and_renders_the_service_detail() {
    let dir = dir_with_tree("", &[("grp", &hourly("svc"))]);

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("svc") && s.contains("Idle")),
        "the svc row never armed Idle; last screen:\n{}",
        tui.screen()
    );
    // The board boots flat with the cursor on the one service (ADR-0066 amendment), so `i` opens its detail view directly.

    // `i` opens the info view: `Total run time` + `Diagnostics (swallowed)` are detail rows
    // the list never renders.
    tui.send(b"i");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("afkd › grp.svc")
            && s.contains("Total run time")
            && s.contains("Diagnostics (swallowed)")),
        "the info view never rendered its detail rows; last screen:\n{}",
        tui.screen()
    );

    // `i` again toggles back to the list.
    tui.send(b"i");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Service")
            && !s.contains("Total run time")),
        "the info view never toggled back to the list; last screen:\n{}",
        tui.screen()
    );

    detach_and_drain(tui, daemon);
}

/// The **structured trigger block** over the wire: the info
/// view breaks a service's trigger config into per-key sub-rows instead of one ` · `-joined
/// dot-line, and carries no `Icon` row. An `fswatch` service is rich enough to prove it — the
/// `Trigger` row reads the bare kind (`fswatch`) and `Paths`/`Events` (the config keys
/// prettified to sentence case) each land on their own row with their real (adversarial: a
/// `**/*.md` glob, a multi-key) values, while the diamond never appears as a detail row. Driving
/// it over the real wire proves the whole daemon→snapshot→client `trigger_fields` plumbing, not
/// just the pure render.
#[test]
fn top_info_view_lays_out_the_structured_trigger_block() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "core"; import "core:fswatch"
watcher :: service(fswatch) {
  paths    [ "watched" ]
  events   [ modify ]
  match    [ "**/*.md" ]
  debounce 50ms

  on_run(run: core.Run, changes: list[string]) {
    $ true
  }
}
"#,
        )],
    );
    // The watched root must exist when the watcher arms (the watcher refuses a missing path).
    std::fs::create_dir_all(dir.path().join("watched")).expect("mk watched dir");

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("watcher")),
        "the watcher row never rendered; last screen:\n{}",
        tui.screen()
    );
    // The board boots flat with the cursor on the one service (ADR-0066 amendment): open its info view.
    tui.send(b"i");
    assert!(
        tui.wait_until(BUDGET, |s| {
            s.contains("afkd › grp.watcher")
                // The trigger config is laid out per-key: each setting is its own row, with the
                // config key prettified to a sentence-case label.
                && s.contains("Paths")
                && s.contains("Events")
                // The `match` glob on a row of its own, labelled from the v2 key — never from
                // the `glob` it lowers to.
                && s.lines().any(|l| l.contains("Match") && l.contains("**/*.md"))
                && !s.contains("Glob")
                // Not the old ` · `-joined dot-line, and no `Icon` row.
                && !s.contains("fswatch · paths")
                && !s.contains("Icon")
        }),
        "the info view never laid out the structured trigger block; last screen:\n{}",
        tui.screen()
    );

    detach_and_drain(tui, daemon);
}

/// The shared-lane fixture of the two `ops.heavy` tests below, package main's half: `b` joins
/// the lane qualified as `queue ops.heavy` at `priority high`, and `loner` joins no lane.
const QUEUE_MAIN: &str = r#"import "core"; import "core:interval"
b :: service(interval) {
  every 1h

  queue    ops.heavy
  priority high

  on_run(run: core.Run) {
    $ true
  }
}

loner :: service(interval) {
  every 1h

  on_run(run: core.Run) {
    $ true
  }
}
"#;

/// …and package `ops`'s half: the `heavy` lane, joined by `a` with the bare in-package
/// spelling `queue heavy` at the default level.
const QUEUE_OPS: &str = r#"import "core"; import "core:interval"
heavy :: queue

a :: service(interval) {
  every 1h

  queue heavy

  on_run(run: core.Run) {
    $ true
  }
}
"#;

/// The **`queue` lane and the level on it** over the wire: the info view's
/// Overview block names a joined service's place on its mutual-exclusion lane on one `Queue`
/// row, `<lane> (<level>)`. The lane half is the *resolved* canonical name — so `ops.a`,
/// which joins with the bare in-package spelling `queue heavy`, and `b`, which joins it
/// qualified as `queue ops.heavy`, both name `ops.heavy`; that equality is what makes the
/// row proof that two cards are on one lane. The level half is the config word, always shown:
/// `ops.a` declares no `priority` and reads `(normal)` — the level it really waits at — while
/// `b` declares `priority high` and reads `(high)`, which is the fact that explains why one
/// of the two is served first. A third, lane-less service shows no `Queue` row at all. Driving
/// it over the real wire proves the whole daemon→snapshot→client plumbing, not just the pure
/// render.
#[test]
fn top_info_view_names_the_shared_queue_lane_and_its_level() {
    let dir = dir_with_tree(QUEUE_MAIN, &[("ops", QUEUE_OPS)]);

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("ops.a") && s.contains("loner")),
        "the three service rows never rendered; last screen:\n{}",
        tui.screen()
    );

    // The board boots flat in config order — packages by name, so main's `b` and `loner` sit
    // above `ops.a` — with the cursor on the first row (ADR-0066 amendment): that is `b`, the
    // **qualified** spelling.
    tui.send(b"i");
    assert!(
        tui.wait_until(BUDGET, |s| {
            s.contains("afkd › b") && s.contains("Queue") && s.contains("ops.heavy (high)")
        }),
        "the qualified-spelling service never named the resolved lane at its declared level; \
         last screen:\n{}",
        tui.screen()
    );

    // Back to the list, down one row to the lane-less `loner`: it has no `Queue` row at all —
    // not a `none` placeholder.
    tui.send(b"i");
    assert!(
        tui.wait_until(BUDGET, |s| !s.contains("afkd › b")),
        "the info view never toggled back to the list; last screen:\n{}",
        tui.screen()
    );
    tui.send(b"j");
    tui.send(b"i");
    assert!(
        tui.wait_until(BUDGET, |s| {
            s.contains("afkd › loner") && !s.contains("Queue") && !s.contains("ops.heavy")
        }),
        "the lane-less service still showed a Queue row; last screen:\n{}",
        tui.screen()
    );

    // …and down once more to `ops.a` — the **bare** in-package spelling — which names the same
    // lane at its default level.
    tui.send(b"i");
    assert!(
        tui.wait_until(BUDGET, |s| !s.contains("afkd › loner")),
        "the info view never toggled back to the list; last screen:\n{}",
        tui.screen()
    );
    tui.send(b"j");
    tui.send(b"i");
    assert!(
        tui.wait_until(BUDGET, |s| {
            s.contains("afkd › ops.a") && s.contains("Queue") && s.contains("ops.heavy (normal)")
        }),
        "the bare-spelling service never named the same lane at its default level; \
         last screen:\n{}",
        tui.screen()
    );

    detach_and_drain(tui, daemon);
}

/// The info view's execution rows over the wire: a service running its **first**
/// run has no completed run yet, so the `Last run` row must show the **current** run
/// (`HH:MM:SS (running, <elapsed>)`) — never the bare `none` it read before — under a `State`
/// row that ends `(running)` (not the old `(fire in flight)`). A `service(manual)` `svc` with a
/// slow `on_run` (`sleep 2`) holds a catchable in-flight window: forced to run with `t`, the info
/// view shows both rows "running"; once the run finishes cleanly the same `Last run` row
/// settles to its completed form `(ok, …)`. Observing the running→completed transition over the
/// real wire proves the fold, not just the pure layout.
#[test]
fn top_info_view_shows_the_in_flight_run_not_none() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "core"; import "core:manual"
svc :: service(manual) {
  on_run(run: core.Run) {
    $ sleep 2
  }
}
"#,
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("svc") && s.contains("Idle")),
        "the svc row never armed Idle; last screen:\n{}",
        tui.screen()
    );

    // The board boots flat with the cursor on the one service (ADR-0066 amendment): force a run of it (the slow `on_run` holds it `Busy`), then open the info view.
    // `Last run` shows the in-flight run `(running, …)` — never `none` — and `State` ends
    // `(running)`. The old `Last fire` / `(fire in flight)` wording is gone.
    tui.send(b"t");
    tui.send(b"i");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("afkd › grp.svc")
            && s.contains("Last run")
            && s.contains("(running,")
            && s.contains("(running)")
            && !s.contains("Last fire")
            && !s.contains("fire in flight")),
        "the info view never showed the in-flight run on its `Last run`/`State` rows; last \
         screen:\n{}",
        tui.screen()
    );

    // The run finishes cleanly: the same `Last run` row settles to its completed form `(ok, …)`
    // — the completed run now wins over any in-flight one.
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Last run") && s.contains("(ok,")),
        "the `Last run` row never settled to its completed `(ok, …)` form; last screen:\n{}",
        tui.screen()
    );

    tui.send(b"q");
    let client = tui.wait_exit(BUDGET);
    assert_eq!(
        client.status.code(),
        Some(0),
        "the client detaches with exit 0"
    );

    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly (exit 0); stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The state dwell survives the attach, observed end to end. A daemon boots one
/// `autostart false` service — seeded `Stopped` at boot, a state the reporter never re-emits
/// — and sits there with **no client attached**; only then does `afkd top` connect. The info
/// view's `State` row must report that whole pre-attach dwell, because the daemon crosses it
/// as `state_ms` and the client back-dates the card's anchor from it. Before the fix the
/// anchor was the attach instant, so the row read `(0s ago)`/`(1s ago)` no matter how long
/// the service had actually been settled. This is the one place the wire field, the daemon's
/// boot stamp, and the client's back-date all meet, over a real socket and a real PTY.
#[test]
fn top_late_attach_shows_the_true_state_dwell() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "core"; import "core:interval"
svc :: service(interval) {
  every 1h

  autostart false

  on_run(run: core.Run) {
    $ true
  }
}
"#,
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );
    // The pre-attach dwell: the service is `Stopped` for this whole window with nobody
    // watching, which is exactly the span an attach-instant anchor throws away.
    let dwell = Duration::from_secs(5);
    std::thread::sleep(dwell);

    let tui = attach_and_wait_for_board(dir.path());
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("svc") && s.contains("Stopped")),
        "the svc row never rendered Stopped; last screen:\n{}",
        tui.screen()
    );
    // The board boots flat with the cursor on the one service (ADR-0066 amendment): open its info view — the `State` row is the surface that shows a dwell for
    // a terminal badge (`<Word> since <HH:MM> (<elapsed> ago)`).
    tui.send(b"i");
    /// The `(<elapsed> ago)` on the row carrying `label`, in seconds. A minute-scale form
    /// (`1m 4s ago`, a very slow runner) rounds down to whole minutes — the bound below only
    /// cares that one row is *much* older than the other.
    fn ago_secs(screen: &str, label: &str) -> Option<u64> {
        let line = screen.lines().find(|l| l.contains(label))?;
        let (_, rest) = line.rsplit_once('(')?;
        let (elapsed, _) = rest.split_once(" ago)")?;
        match elapsed.split_once("m ") {
            Some((mins, _)) => mins.trim().parse::<u64>().ok().map(|m| m * 60),
            None => elapsed.trim().strip_suffix('s')?.parse().ok(),
        }
    }
    // The load-bearing comparison is against the **client's own age**, not a bare number: the
    // `Started` row is anchored at the attach instant (the model seed stamps it), so it reads
    // exactly how long this client has been up. The `State` dwell must run a whole pre-attach
    // window ahead of it. Comparing the two rows is what makes the assertion immune to when
    // the screen happened to be scraped — a bare `>= 5s` on the dwell alone passes even with
    // the anchor at the attach instant, once the client itself has been up 5s.
    assert!(
        tui.wait_until(BUDGET, |s| {
            s.contains("afkd \u{203a} grp.svc")
                && s.contains("Stopped since")
                && match (ago_secs(s, "State"), ago_secs(s, "Started")) {
                    (Some(state), Some(started)) => state >= started + dwell.as_secs() - 1,
                    _ => false,
                }
        }),
        "the `State` dwell never ran ahead of the client's own age — it restarted at the \
         attach instant; last screen:\n{}",
        tui.screen()
    );

    detach_and_drain(tui, daemon);
}

/// **Observed end-to-end** (AC#8, ADR-0068): the whole trace chain — engine emit → the
/// `lib.rs` mount → `BroadcastTraceSink` → the wire → the client fold — proven over a real
/// spawned daemon and the real control socket. A service calls a two-step proc on an
/// interval; an in-test wire client attaches, folds each `Frame::Trace` into a real
/// `afkd_tui` [`TraceTree`] via [`afkd_app::trace_to_engine`], and reads until the proc's
/// `Workflow` root closes.
///
/// The assertion is **via the model**, not the screen: there is no renderer yet, and a
/// separate `afkd top` process's in-memory tree is unreadable, so the test performs the
/// client's own fold — the only "via the model" reading possible pre-renderer. The shape it
/// asserts (one `Workflow` root `grp.wf` — a proc call's node is named `pkg.proc`, lang-v2
/// §8.5 — `Ok`, with two `Cmd` children `true`, `Ok`, `Lines(0)` — 3 nodes) is exactly what
/// the interpreter's per-node bracketing produces.
#[test]
fn top_folds_a_run_tree_from_the_wire() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    use afkd_app::proto::{from_line, Frame};
    use afkd_app::trace_to_engine;
    use afkd_engine::trace::{NodeKind, OutSize};
    use afkd_tui::tracetree::{NodeStatus, TraceTree};

    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "core"; import "core:interval"
wf :: proc() {
  $ true
  $ true
}

svc :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    wf()
  }
}
"#,
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    // Attach a raw wire client (Hello → Welcome → Snapshot), the headless-fan idiom.
    let stream =
        UnixStream::connect(socket_path(dir.path())).expect("attach to the control socket");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    writer
        .write_all(b"{\"afkd\":\"hello\",\"proto\":1}\n")
        .unwrap();
    writer.flush().unwrap();
    let mut welcome = String::new();
    reader.read_line(&mut welcome).unwrap();
    assert!(
        welcome.contains(r#""afkd":"welcome""#),
        "welcomed: {welcome}"
    );
    let mut snapshot = String::new();
    reader.read_line(&mut snapshot).unwrap();
    assert!(
        snapshot.contains(r#""type":"meta""#),
        "a seed snapshot follows the welcome (carrying no trace): {snapshot}"
    );

    // Fold each trace frame into a real per-service tree, reading until the workflow root
    // closes (its two children have closed and it settled `Ok`).
    let mut tree = TraceTree::default();
    let mut folded = false;
    for _ in 0..2000 {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let Ok(frame) = from_line::<Frame>(line.trim_end()) else {
            continue;
        };
        if let Frame::Trace(t) = frame {
            let (service, event) = trace_to_engine(t);
            if service == "grp.svc" {
                tree.apply(event);
            }
        }
        if let Some(root) = tree.roots().first().and_then(|&id| tree.get(id)) {
            if root.kind == NodeKind::Workflow
                && root.status == NodeStatus::Ok
                && root.children.len() == 2
            {
                folded = true;
                break;
            }
        }
    }

    // Tear the daemon down before asserting, so a failure never leaks a process.
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert!(
        folded,
        "the workflow run tree never closed on the wire; daemon stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // The whole chain, asserted via the model: one Workflow root `grp.wf` (Ok) with two Cmd
    // children `true` (Ok, `Lines(0)`) — 3 nodes for the run.
    let root_id = tree.roots()[0];
    let root = tree.get(root_id).expect("the workflow root");
    assert_eq!(root.kind, NodeKind::Workflow);
    assert_eq!(root.label, "grp.wf");
    assert_eq!(root.status, NodeStatus::Ok);
    assert_eq!(root.children.len(), 2, "the workflow has two cmd children");
    for &cid in &root.children {
        let child = tree.get(cid).expect("a cmd child");
        assert_eq!(child.kind, NodeKind::Cmd);
        assert_eq!(child.label, "true");
        assert_eq!(child.status, NodeStatus::Ok);
        assert_eq!(
            child.out,
            Some(OutSize::Lines(0)),
            "an awaited `true` reports 0 output lines"
        );
    }
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly (exit 0), unaffected by the observer"
    );
}

/// ADR-0070: the whole engine → host → wire next-run path, proven over a real
/// spawned daemon and the real control socket. The daemon runs an autostart
/// `service(interval)` `every 1h` service `armed` (which arms and never runs again for an hour)
/// and a non-autostart `parked` service. A raw wire client reads the attach snapshot and
/// asserts `armed` carries a `next_ms` ≈ 1h (a live countdown, not a boot freeze) while
/// `parked` — never armed — carries **none** (absent, never a fabricated `0`).
///
/// Nothing renders `next_ms` in this change (the `Next` column is a sibling), so the value is
/// read off the raw snapshot rather than a `CapturedTui` screen — the established cli-e2e
/// idiom (`top_folds_a_run_tree_from_the_wire` above reads the same wire the same way).
#[test]
fn top_snapshot_carries_a_next_run_for_an_armed_interval_but_not_a_parked_one() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "core"; import "core:interval"
armed :: service(interval) {
  every 1h

  on_run(run: core.Run) {
    $ true
  }
}

parked :: service(interval) {
  every 1h

  autostart false

  on_run(run: core.Run) {
    $ true
  }
}
"#,
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    // The armed service reports its deadline at the top of its drive loop, which can lag
    // the very first attach snapshot by a beat — reconnect (a fresh snapshot each time)
    // until the countdown lands. An `every 1h` service never runs once armed, so the
    // countdown, once present, stays put; `parked` never arms, so it never gains one.
    let deadline = std::time::Instant::now() + BUDGET;
    let mut armed_next = None;
    let mut parked_next = Some(0); // a sentinel that must be overwritten with the real read
    while std::time::Instant::now() < deadline {
        let (a, p) = read_snapshot_next_ms(&socket_path(dir.path()));
        parked_next = p;
        if let Some(n) = a {
            armed_next = Some(n);
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    // Tear the daemon down before asserting, so a failure never leaks a process.
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);

    let armed_next =
        armed_next.expect("the armed service's snapshot never carried a next-run countdown");
    assert!(
        (3_540_000..=3_600_000).contains(&armed_next),
        "the armed interval's next-run is a live ~1h remaining (not a boot freeze or a \
         fabricated 0); got {armed_next}ms"
    );
    assert_eq!(
        parked_next, None,
        "a parked (never-armed) service carries no next-run — absent, never `0`"
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly (exit 0); stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn read_snapshot_next_ms(socket: &std::path::Path) -> (Option<u64>, Option<u64>) {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    use afkd_app::proto::{from_line, Frame, Meta};

    let stream = UnixStream::connect(socket).expect("attach to the control socket");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    writer
        .write_all(b"{\"afkd\":\"hello\",\"proto\":1}\n")
        .unwrap();
    writer.flush().unwrap();
    let mut welcome = String::new();
    reader.read_line(&mut welcome).unwrap();
    let mut snapshot = String::new();
    reader.read_line(&mut snapshot).unwrap();
    match from_line::<Frame>(snapshot.trim_end()) {
        Ok(Frame::Meta(Meta::Snapshot { services, .. })) => {
            let next_of = |name: &str| {
                services
                    .iter()
                    .find(|s| s.name == name)
                    .unwrap_or_else(|| panic!("service `{name}` in the snapshot: {snapshot}"))
                    .next_ms
            };
            (next_of("grp.armed"), next_of("grp.parked"))
        }
        other => panic!("expected a snapshot, got {other:?} from {snapshot}"),
    }
}

/// Write an executable `claude` shell stub into a fresh tempdir that answers `--version`
/// (the readiness probe) and then prints a terminal `stream-json` success envelope carrying
/// `total_cost_usd` — enough for `classify` → `Finished` **and** for a real agent cost to
/// fold onto the run tree. The interpreter rolls the agent's cost up onto the enclosing
/// proc-call node, so a proc row shows a `$`-prefixed cost end to end.
fn stub_claude_cost_dir(cost: f64) -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::TempDir::new().expect("tempdir for a stub claude");
    let claude = dir.path().join("claude");
    let envelope = format!(
        r#"{{"type":"result","subtype":"success","is_error":false,"result":"done","num_turns":1,"total_cost_usd":{cost}}}"#
    );
    let script = format!(
        "#!/bin/sh\n\
         if [ \"$1\" = \"--version\" ]; then echo \"afkd-stub-claude 0.0.0\"; exit 0; fi\n\
         printf '%s\\n' '{envelope}'\n"
    );
    std::fs::write(&claude, script).expect("write stub claude");
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).expect("mark +x");
    dir
}

/// **Observed end-to-end** (ADR-0068): the OUT/TOOK/ST metadata rail
/// rendered over a real PTY client against a real daemon. A service calls a proc whose one
/// `poster <- "go"` send invokes a PATH-stubbed `claude` that reports `total_cost_usd`; the
/// engine rolls that cost onto the enclosing proc node, so once the client opens the run tree
/// (`o`) the painted screen carries a `$`-prefixed cost on the proc row. The rail is
/// right-flushed, so the `ST` glyph (`✓`) of every closed row lands on **one** screen
/// column — asserted directly against the vt100 grid, the alignment the trimmed screen text
/// cannot show. The `TestBackend` unit tests cover the width/shed/elide cases; this proves
/// the whole chain paints.
#[test]
fn top_tree_view_renders_the_metadata_rail_with_a_cost() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "core"; import "core:interval"
poster :: agent(claude) { }

wf :: proc() {
  poster <- "go"
}

svc :: service(interval) {
  every 300ms

  on_run(run: core.Run) {
    wf()
  }
}
"#,
        )],
    );

    // Lead the daemon's child PATH with a stub `claude` that reports a cost, keeping the
    // inherited tail so the stub's own `sh`/`printf` still resolve.
    let stub = stub_claude_cost_dir(0.42);
    let host_path = std::env::var("PATH").unwrap_or_default();
    let path = format!("{}:{host_path}", stub.path().display());
    let daemon = spawn_headless_with_env(dir.path(), &[], &[("PATH", &path)]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    // Wait for the svc row so `o` lands on a rendered service rather than racing the first frame.
    // The board boots flat with the cursor on the one service (ADR-0066 amendment).
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("svc")),
        "the svc row never rendered; last screen:\n{}",
        tui.screen()
    );

    // `o` then `Tab` shows the run tree; a real run folds `wf → 🤖 poster` over the wire with
    // the agent's rolled-up cost, so the tree redraws with a `$`-prefixed OUT cell.
    tui.send(b"o");
    tui.send(b"\t");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Tree") && s.contains("$0.")),
        "the run tree never rendered a `$`-prefixed cost on the rail; last screen:\n{}",
        tui.screen()
    );

    // The rail is right-flushed: every closed row's `ST` glyph lands on one screen column.
    let cols = tui.glyph_columns('✓');
    assert!(
        !cols.is_empty(),
        "no closed status glyph rendered on the rail; last screen:\n{}",
        tui.screen()
    );
    assert_eq!(
        cols.len(),
        1,
        "the rail's ST glyph must land on ONE column at every depth, got {cols:?}; screen:\n{}",
        tui.screen()
    );

    detach_and_drain(tui, daemon);
}

/// **Observed end to end**: the list cursor is a row **identity**, not a row
/// index, so a peek block changing height *above* it cannot walk it onto another service.
/// The bug is only observable against a moving snapshot — a static fixture renders one frame
/// and proves nothing — so this drives two real services: `grp.alpha` runs every 200 ms
/// (its open peek cycles as `pulse`'s nodes open and each new run replaces the branch) and
/// `grp.beta` sits inert on `interval 1h`. `pulse` takes a **branch on alternate runs** (a
/// counter file drives an `if`), so the peek block genuinely changes height run to run rather
/// than only during the sub-frame a run is in flight. The cursor is parked on **beta**, below
/// alpha's open peek, and every sampled frame must still paint the selection bar on beta's row
/// — and on no other. Kept honest against a frozen screen by also
/// collecting alpha's peek-block height per sample and requiring **at least two distinct
/// heights** over the window — never a change between adjacent samples, which would flake
/// whenever two samples straddle the same 200 ms tick.
#[test]
fn top_a_growing_peek_never_moves_the_cursor_off_its_service() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "core"; import "core:interval"
pulse :: proc() {
  $ c=$(cat tick.count 2>/dev/null || echo 0); echo $((c+1)) > tick.count
  $ echo tick-one
  if sh("test $(( $(cat tick.count) % 2 )) -eq 0").ok {
    $ echo tick-even
  }
}

alpha :: service(interval) {
  every 200ms

  on_run(run: core.Run) {
    pulse()
  }
}

beta :: service(interval) {
  every 1h

  on_run(run: core.Run) {
    $ true
  }
}
"#,
        )],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("alpha") && s.contains("beta")),
        "both service rows never rendered; last screen:\n{}",
        tui.screen()
    );
    // The flat boot cursor already sits on alpha (row 0, ADR-0066 amendment): `Space` opens its
    // peek, then `j` steps onto beta — which is now below a peek block whose height moves on its
    // own.
    tui.send(b" ");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("tick-")),
        "alpha's open peek never rendered a run node; last screen:\n{}",
        tui.screen()
    );
    tui.send(b"j");
    // The *selection bar* must be on beta's row — not merely "beta is somewhere on screen",
    // which the alpha-selected frame satisfies too and would let the sampling loop start before
    // the `j` landed.
    tui.wait_for_selection(BUDGET, |rows| rows.iter().any(|r| r.contains("beta")))
        .unwrap_or_else(|rows| {
            panic!(
                "the selection never reached beta (bar rows {rows:?}); last screen:\n{}",
                tui.screen()
            )
        });

    // The rows between alpha's row and beta's row *are* alpha's peek block; its height is
    // what moves beta's row under the resting cursor.
    fn peek_height(screen: &str) -> Option<usize> {
        let lines: Vec<&str> = screen.lines().collect();
        let alpha = lines.iter().position(|l| l.contains("alpha"))?;
        let beta = lines.iter().position(|l| l.contains("beta"))?;
        (beta > alpha).then(|| beta - alpha - 1)
    }

    let mut heights = std::collections::BTreeSet::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let mut samples = 0;
    while std::time::Instant::now() < deadline {
        let screen = tui.screen();
        // The selection bar must sit on beta's row — and on no other — on EVERY frame; the whole
        // point of the card is that no operator key was pressed between them. Read off the
        // vt100 attributes, not the text: the flat board spells both services' qualified names
        // on their own rows (ADR-0066 amendment), so `grp.alpha` on screen means nothing by
        // itself, and the negative is what fails when the cursor wanders onto it or onto a peek
        // line under it.
        let bar = tui.selection_bar_rows();
        assert!(
            bar.iter().any(|r| r.contains("beta")),
            "the selection bar left beta's row after {samples} samples: {bar:?}; screen:\n{screen}"
        );
        assert!(
            !bar.iter().any(|r| r.contains("alpha")),
            "the cursor wandered onto alpha after {samples} samples: {bar:?}; screen:\n{screen}"
        );
        if let Some(h) = peek_height(&screen) {
            heights.insert(h);
        }
        samples += 1;
        std::thread::sleep(Duration::from_millis(60));
    }
    assert!(samples > 10, "only {samples} frames sampled");
    assert!(
        heights.len() >= 2,
        "alpha's peek block never changed height over the window ({heights:?}) — the screen \
         was frozen, so this proved nothing"
    );

    detach_and_drain(tui, daemon);
}

/// `slow` is forced to run with `t` so it really holds `▶ Busy` on the daemon's own board,
/// then `b` lenses it: the quiet row **leaves the painted service rows** while the busy one
/// stays, and the footer's key cell flips `b busy ○` → `b busy ●` so the key that undoes it is
/// still on screen. A second `b` brings the quiet row back. `q` detaches cleanly and the
/// daemon drains on SIGINT.
#[test]
fn top_b_lenses_the_board_to_the_busy_services() {
    let dir = dir_with_tree(
        r#"import "core"; import "core:interval"
slow :: service(interval) {
  every 1h

  on_run(run: core.Run) {
    $ sleep 6
  }
}

quiet :: service(interval) {
  every 1h

  on_run(run: core.Run) {
    $ true
  }
}
"#,
        &[],
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    // The **service rows** only: every one carries its `Every 1h` trigger cell, which no
    // header or footer line does — so a negative read below can never be satisfied by the
    // footer's own `b busy ○` cell or by a header tally.
    let rows = |s: &str| -> Vec<String> {
        s.lines()
            .filter(|l| l.contains("Every 1h"))
            .map(str::to_string)
            .collect()
    };

    // Frame one: both services armed and `Idle`, and the footer advertising the lens as off.
    assert!(
        tui.wait_until(BUDGET, |s| {
            let rows = rows(s);
            rows.len() == 2
                && rows.iter().any(|l| l.contains("slow"))
                && rows.iter().any(|l| l.contains("quiet"))
                && s.contains("b busy ○")
        }),
        "the client never booted on the whole board with an unlit lens cell; last screen:\n{}",
        tui.screen()
    );

    // Force a run of `slow` (the boot selection is on the first config row): its `sleep` holds it
    // `Busy` for the whole lens exchange below. `Busy 1s` rather than `Busy 0s`, which holds
    // for ~2 s and would let the wait pass before the run really started.
    tui.send(b"t");
    assert!(
        tui.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("slow") && l.contains("▶ Busy 1s"))),
        "`t` never put `slow` into a ticking ▶ Busy; last screen:\n{}",
        tui.screen()
    );

    // `b` lenses the board: the quiet service leaves the painted rows, the busy one stays, and
    // the footer's cell lights.
    tui.send(b"b");
    assert!(
        tui.wait_until(BUDGET, |s| {
            let rows = rows(s);
            rows.len() == 1
                && rows[0].contains("slow")
                && rows[0].contains("Busy")
                && s.contains("b busy ●")
        }),
        "`b` never lensed the board to the one working service with a lit cell; last screen:\n{}",
        tui.screen()
    );
    assert!(
        !rows(&tui.screen()).iter().any(|l| l.contains("quiet")),
        "the idle service is off the lensed board; last screen:\n{}",
        tui.screen()
    );

    // …and a second `b` gives the whole board back, cell unlit again.
    tui.send(b"b");
    assert!(
        tui.wait_until(BUDGET, |s| {
            let rows = rows(s);
            rows.len() == 2 && rows.iter().any(|l| l.contains("quiet")) && s.contains("b busy ○")
        }),
        "a second `b` never restored the idle row; last screen:\n{}",
        tui.screen()
    );

    detach_and_drain(tui, daemon);
}

/// The lens's **two deliberate exclusions** on a real screen: a `▷ Queued` and a `◎ Checking`
/// row both leave the lensed board, because neither is running anything of the service's own.
///
/// A board of tracker pollers spends most of its wall time in exactly these two states, which is
/// why an earlier lens that kept them separated nothing — the one question `b` exists to answer
/// went unanswered on the only config that needed it. A unit test over a hand-badged fixture
/// cannot prove the daemon really *produces* those badges on the wire, so this drives them:
/// one `heavy :: queue` lane, a `holder` pinned inside a `sleep`, and a plugin-poller `waiter`
/// whose beat parks at the lane's door (`▷ Queued`), then holds it through a deliberately slow
/// poll ([`CHECK_DELAY`]) once the lane frees (`◎ Checking`).
///
/// `alarm` — a service whose `on_start` faults at boot — is the anchor, and doubles as the lens's
/// one exception: `✕ Crashed` runs nothing of its own either, but a lens that can hide an alarm
/// is a trap, so it survives every leg below. Being terminal it is also free at teardown. Its
/// permanence is what keeps each negative read honest: a blank screen or a dead client would
/// satisfy "the poller is gone" trivially, and it cannot satisfy a board that must still paint
/// the alarm. `holder` supplies the `● Idle` contrast in the second leg — it drops off the
/// lensed board the moment its run settles.
#[test]
fn top_b_lenses_away_a_queued_and_a_checking_poller() {
    // An empty inbox behind a slow poll: the poll claims nothing, so the check is a watchable
    // window rather than a sub-frame blink, and no run ever starts behind it.
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = dir_with_config("\n");
    plant_poller_plugin(dir.path(), CHECK_DELAY);
    let inbox = dir.path().join("inbox");
    std::fs::create_dir_all(&inbox).expect("mk the empty inbox");
    std::fs::write(
        daemon_afkd(dir.path()),
        format!(
            r#"import "core"; import "core:interval"

import "@local/inbox"

heavy :: queue

holder :: service(interval) {{
  every 1h

  queue heavy

  on_run(run: core.Run) {{
    $ sleep 8
  }}
}}

waiter :: service(inbox) {{
  dir           "{inbox}"
  poll_interval 30s

  work_dir "{root}"
  queue    heavy

  on_run(run: core.Run, item: inbox.Item) {{
    $ true
  }}
}}

alarm :: service(interval) {{
  every 1h

  on_start() {{
    $ test -f never-written
  }}
  on_run(run: core.Run) {{
    $ true
  }}
}}
"#,
            root = dir.path().display(),
            inbox = inbox.display(),
        ),
    )
    .expect("write the lensed-poller config");

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    // The **service rows** only, keyed off the status diamond every one carries and no header,
    // footer or overlay line does — so a negative read can never be satisfied by the footer's
    // own `b busy ●` cell or by a header tally. The board walks three cells of the icon's
    // health×executing grid over the run (🔷 executing, 🔹 parked, 🔸 the crashed alarm), so
    // the filter takes all four rather than depending on which one a row is in at the time.
    // The `Every 1h` cell the sibling lens test keys off would miss the plugin poller, which is
    // the row this case is about.
    let rows = |s: &str| -> Vec<String> {
        s.lines()
            .filter(|l| ["🔹", "🔸", "🔷", "🔶"].iter().any(|d| l.contains(d)))
            .map(str::to_string)
            .collect()
    };
    assert!(
        tui.wait_until(BUDGET, |s| rows(s).len() == 3
            && s.lines()
                .any(|l| l.contains("alarm") && l.contains("✕ Crashed"))
            && s.contains("b busy ○")),
        "the client never booted on the whole three-row board with a crashed alarm and an \
         unlit lens cell; last screen:\n{}",
        tui.screen()
    );

    // Force a run of `holder` (the boot cursor is on the first config row): it takes the lane for
    // eight seconds.
    tui.send(b"t");
    assert!(
        tui.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("holder") && l.contains("▶ Busy"))),
        "the holder row never went ▶ Busy; last screen:\n{}",
        tui.screen()
    );

    // …and `waiter` behind it. Its beat parks at the lane's door before it has asked its plugin
    // anything at all, and dwells there measurably rather than for a frame.
    tui.send(b"jt");
    assert!(
        tui.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("waiter") && l.contains("▷ Queued 2s"))),
        "the waiter row never dwelled a measurable `▷ Queued`; last screen:\n{}",
        tui.screen()
    );

    // Leg one — `▷ Queued` is not working: the lens keeps the real run and the alarm, and
    // drops the row that is only promised a turn.
    tui.send(b"b");
    assert!(
        tui.wait_until(BUDGET, |s| {
            let rows = rows(s);
            rows.len() == 2
                && rows.iter().any(|l| l.contains("holder"))
                && rows.iter().any(|l| l.contains("alarm"))
                && s.contains("b busy ●")
        }),
        "`b` never lensed the board down to the running service and the alarm; last screen:\n{}",
        tui.screen()
    );
    assert!(
        !rows(&tui.screen()).iter().any(|l| l.contains("waiter")),
        "the queued poller is off the lensed board — it is parked at a lane's door, burning no \
         run clock; last screen:\n{}",
        tui.screen()
    );

    // Clear the lens and let the lane free: `holder`'s run settles `● Idle` and `waiter` takes
    // the lane, spending `CHECK_DELAY` inside its plugin's poll as `◎ Checking`.
    tui.send(b"b");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("b busy ○")
            && s.lines()
                .any(|l| l.contains("waiter") && l.contains("◎ Checking"))
            && s.lines()
                .any(|l| l.contains("holder") && l.contains("● Idle"))),
        "the waiter never reached `◎ Checking` behind a settled holder; last screen:\n{}",
        tui.screen()
    );

    // Leg two — `◎ Checking` is not working either: the poller is asking its *vendor* for work,
    // which is not the service's own. Only the alarm is left, and the settled `holder` supplies
    // the `● Idle` half of the rule off the same frame.
    tui.send(b"b");
    assert!(
        tui.wait_until(BUDGET, |s| {
            let rows = rows(s);
            rows.len() == 1 && rows[0].contains("alarm") && s.contains("b busy ●")
        }),
        "`b` never lensed the checking board down to the alarm alone; last screen:\n{}",
        tui.screen()
    );
    for gone in ["waiter", "holder"] {
        assert!(
            !rows(&tui.screen()).iter().any(|l| l.contains(gone)),
            "{gone} is off the lensed board while it runs nothing of its own; last screen:\n{}",
            tui.screen()
        );
    }

    // …and a third `b` gives the whole board back, cell unlit again — with `waiter` **still**
    // reading `◎ Checking`. That re-read is what makes the leg above a hiding rather than a
    // settling: the row was dropped mid-check, not because its check had already closed behind
    // the lens. [`CHECK_DELAY`] is what leaves room for the whole exchange inside one window.
    tui.send(b"b");
    assert!(
        tui.wait_until(BUDGET, |s| rows(s).len() == 3
            && s.contains("b busy ○")
            && s.lines()
                .any(|l| l.contains("waiter") && l.contains("◎ Checking"))),
        "a third `b` never restored the whole board with the poller still checking; last \
         screen:\n{}",
        tui.screen()
    );

    detach_and_drain(tui, daemon);
}

/// **Widening and narrowing a queue lane from `afkd top`**, on a real PTY against a real
/// daemon — the whole card end to end, on the one surface a unit test cannot reach.
///
/// The lever exists because the alternative at 2am is editing the config file and reloading:
/// a permanent write for a temporary decision, which marks the changed service stale
/// (ADR-0028) and is unavailable to anyone attached to a daemon whose config they do not own.
/// So `+`/`-` move the **live** lane, in the daemon's memory only.
///
/// Four claims, each observed on the painted screen:
///
/// 1. the info view's `Queue` row names the lane's parallelism beside the level it already
///    named, and it is the *live* number — it moves when the key is pressed;
/// 2. the parallelism is the **lane's**, not the card's: pressing `+` on one member and then
///    on a *different* member of the same lane counts 1 → 2 → 3, and either member's info page
///    reads the same value;
/// 3. `-` at parallelism 1 **pauses** the lane: the client owns no bound, so it writes `0`,
///    and the daemon — which no longer floors — answers `0`. The daemon answers with the
///    effective width, so the client never guesses at a bound;
/// 4. a selection that names no lane renders both hints **dim** and sends nothing.
///
/// Deterministic by construction: every service is on a one-hour cadence and nothing is ever
/// ran, so no badge flickers under the capture and the only thing moving on the screen is
/// what the keystrokes do.
#[test]
fn top_widens_and_narrows_a_queue_lane_from_the_dashboard() {
    let dir = dir_with_tree(QUEUE_MAIN, &[("ops", QUEUE_OPS)]);

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = attach_and_wait_for_board(dir.path());
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("ops.a") && s.contains("loner")),
        "the three service rows never rendered; last screen:\n{}",
        tui.screen()
    );

    // (1) The declared width, read off the live registry through the attach snapshot. The
    // board boots flat in config order — packages by name, so main's `b` and `loner` sit above
    // `ops.a` — with the cursor on `b`.
    tui.send(b"i");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("afkd › b")
            && s.contains("ops.heavy (high) · parallelism 1")),
        "the info view never named the lane's parallelism beside its level; last screen:\n{}",
        tui.screen()
    );
    tui.send(b"i");
    assert!(
        tui.wait_until(BUDGET, |s| !s.contains("afkd › b")),
        "the info view never toggled back to the list; last screen:\n{}",
        tui.screen()
    );

    // …and the footer offers the two keys **live**, because this selection names a lane.
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("+ widen")
            && s.contains("- narrow")
            && footer_key_is_live(&tui, "+ widen") == Some(true)
            && footer_key_is_live(&tui, "- narrow") == Some(true)),
        "the lane keys never read live on a card that names a lane; last screen:\n{}",
        tui.screen()
    );

    // (2) `+` on `b` — the daemon answers with the effective width and every client
    // flashes it, so the footer states the lane and the number it now holds.
    tui.send(b"+");
    assert!(
        tui.wait_until(BUDGET, |s| s
            .contains("Queue ops.heavy · parallelism set to 2")),
        "`+` never flashed the lane's new parallelism; last screen:\n{}",
        tui.screen()
    );
    // …and again from a **different member** of the same lane, which is the claim that the
    // number belongs to the lane rather than to the card the cursor happens to be on: if
    // `ops.a` were still showing the boot-time 1 its `+` would ask for 2 again and this would
    // stall. Two `j`s step past the lane-less `loner`.
    tui.send(b"j");
    tui.send(b"j");
    tui.send(b"+");
    assert!(
        tui.wait_until(BUDGET, |s| s
            .contains("Queue ops.heavy · parallelism set to 3")),
        "`+` on the second member never counted on from the first's change; last screen:\n{}",
        tui.screen()
    );
    // Whichever member is asked, the info page reads the one lane's width.
    tui.send(b"i");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("afkd › ops.a")
            && s.contains("ops.heavy (normal) · parallelism 3")),
        "the second member's info page never showed the shared lane's width; last screen:\n{}",
        tui.screen()
    );
    tui.send(b"i");
    assert!(
        tui.wait_until(BUDGET, |s| !s.contains("afkd › ops.a")),
        "the info view never toggled back to the list; last screen:\n{}",
        tui.screen()
    );

    // (3) Narrow back down to 1, then press `-` once more: there is no floor left, so the
    // extra press takes the lane to `0` — a **pause**. The client owns no bound of its own; it
    // sends `0` and the daemon, which no longer clamps it away, answers `0`.
    for want in [2u32, 1] {
        tui.send(b"-");
        assert!(
            tui.wait_until(BUDGET, |s| s
                .contains(&format!("Queue ops.heavy · parallelism set to {want}"))),
            "`-` never narrowed the lane to {want}; last screen:\n{}",
            tui.screen()
        );
    }
    // The flash has to *expire* first, or the next one is indistinguishable from this one.
    assert!(
        tui.wait_until(BUDGET, |s| !s.contains("Queue ops.heavy")),
        "the flash never expired off the footer; last screen:\n{}",
        tui.screen()
    );
    tui.send(b"-");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Queue ops.heavy paused")),
        "`-` at 1 never paused the lane; last screen:\n{}",
        tui.screen()
    );

    // (4) The lane-less service: both hints render **dim** — the keys exist, this selection
    // withholds them — and pressing either sends nothing; the footer says why instead.
    tui.send(b"k");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("+ widen")
            && s.contains("- narrow")
            && footer_key_is_live(&tui, "+ widen") == Some(false)
            && footer_key_is_live(&tui, "- narrow") == Some(false)),
        "the lane keys never dimmed for a selection that names no lane; last screen:\n{}",
        tui.screen()
    );
    tui.send(b"+");
    tui.send(b"-");
    assert!(
        tui.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.trim() == "✕ loner is not on a queue")),
        "the gated lane keys never said why; last screen:\n{}",
        tui.screen()
    );
    assert!(
        !tui.screen().contains("Queue ops.heavy"),
        "a gated key still reached the daemon; last screen:\n{}",
        tui.screen()
    );
    // …and the lane really did not move: `b`'s info page still reads the `0` claim (3) left
    // it paused at. A `0` is a width the info view renders like any other — the suffix is
    // dropped only when the daemon reports **no** width at all.
    tui.send(b"k");
    tui.send(b"i");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("afkd › b")
            && s.contains("ops.heavy (high) · parallelism 0")),
        "the gated keys moved the lane after all; last screen:\n{}",
        tui.screen()
    );

    detach_and_drain(tui, daemon);
}
