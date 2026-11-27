//! End-to-end **`afkd top` client** tests (ADR-0060 §1/§3/§7): a headless daemon on one
//! side, a frame-capturing PTY client on the other.
//!
//! The suite's rule: a case lives here only when its behaviour exists **between two real
//! processes** — the daemon and client agreeing on a socket under real env, the binary's
//! terminal wiring (its colour depth, its password prompt), real signals, a real FIFO or
//! process-group kill, or real disk under the daemon. Whatever a fixture-fed model, a
//! `TestBackend` or an in-process host can show is pinned in `crates/client` (`top.rs`,
//! `backfill.rs`), `crates/app` (`host.rs`) and `crates/tui` instead. The dashboard is seeded and
//! driven **entirely over the wire**: the client attaches to the daemon's control socket, seeds its
//! model from the attach snapshot, folds the event stream, and sends the operator-subset controls
//! back. The client is a pure observer — the client detaching (`q`) must never wind the daemon
//! down.
//!
//! ## The two-process harness
//!
//! [`spawn_headless`] starts a bare `afkd` (the server/daemon path) with `HOME` pinned to
//! the tempdir, so it binds `~/.local/state/afkd/sock`; [`wait_for`] the socket confirms it is
//! up. [`spawn_captured`] then attaches `afkd top` against the **same** `HOME`, so its
//! `socket_path()` resolves to the daemon's socket. Client keys drive the wire; daemon
//! side effects (a reload marker) and the client's rendered screen are the observables.

use std::fmt::Write as _;
use std::time::Duration;

use crate::common::*;

/// A generous bounded budget for every rendered-content / on-disk wait (mirrors the
/// interactive suite's budget): a never-satisfied predicate fails loudly well before the
/// test binary's own timeout, rather than hanging.
const BUDGET: Duration = Duration::from_secs(10);

/// How long the poller plugin ([`plant_poller_plugin`]) holds each poll before answering, for
/// the test that watches a poller's `◎ Checking` window on a real screen. It stands in for a
/// slow read of a real board, and it is chosen against three bounds at once: ≥ 3 s so a
/// `◎ Checking 2s` dwell is observable at all, ≤ the ten-second hold a lane-mate's `sleep 10`
/// gives, and well inside [`BUDGET`] so the `● Idle` the close brings back is still reached
/// inside one wait. It is also the margin a teardown taken *inside* the window has to land in.
const CHECK_DELAY: Duration = Duration::from_secs(6);

/// An idle hourly interval service `name` running `$ true` — it arms, settles `Idle` and never
/// runs inside a test. The fixture most tests here share.
fn hourly(name: &str) -> String {
    format!("{name} :: service(interval) {{\n  every 1h\n\n  on_run proc(run: afkd.Run) {{\n    $ true\n  }}\n}}\n")
}

/// Polls the daemon's **own** transcript (ADR-0065, `<state dir>/daemon.log`) until `needle`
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
            .to_owned();
        if line.contains(needle) || std::time::Instant::now() >= deadline {
            return line;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Attaches `afkd top` and waits for the painted board. The overview boots **flat** (ADR-0066
/// amendment), so every service is already a top-level, fully-qualified row and the boot cursor
/// is on the first one — there is no header to expand and **no key is sent**. A case that needs
/// the grouped tree sends `v` itself (which enters *expanded*, since `seed` seeds every group
/// path); one that needs a *collapsed* chevron sends `v` then `H`.
///
/// The wait is two signals, not one: the `Service` column header proves the list painted, and a
/// row carrying the **selection bar** proves a row exists *and* is selected. That is the
/// guarantee a wait on the chevron would give for free, so a caller's prologue keys can never race
/// an unpainted model. Selection is style-only (the list carries no cursor glyph, and the
/// footer names nothing), so the second signal is read off the vt100 cell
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

/// Whether the footer badge `key` `label` (`"x"`, `"force-stop"`) is painted **live**: its
/// key cell carrying the same hue as a key that is live in this very frame by construction,
/// the `?` of `? help`. A state-gated key the selection cannot take stays in the footer,
/// printed muted, so a `contains` check would pass vacuously and only the *weight* still
/// carries the claim.
///
/// The badge is found by its label, read from the bottom row up, and its key as the nearest
/// run before the label that spells `key`, within the cells a cap and a space take, so the
/// read holds whichever ends the palette draws. Comparing against a live reference rather
/// than naming a `vt100::Color` constant survives whatever palette index ratatui's `DarkGray`
/// lands on, and it fails loudly if the whitening itself regresses.
/// `None` when either badge is not on screen.
fn footer_key_is_live(tui: &CapturedTui, key: &str, label: &str) -> Option<bool> {
    let hue = |key: &str, label: &str| -> Option<vt100::Color> {
        (0..40u16).rev().find_map(|r| {
            let cells: Vec<(String, vt100::Color)> = tui
                .row_cells(r)
                .into_iter()
                .map(|(cell, fg)| {
                    (
                        if cell.is_empty() {
                            " ".to_owned()
                        } else {
                            cell
                        },
                        fg,
                    )
                })
                .collect();
            // Locate runs by **column**, so a wide glyph left of them cannot slew a byte index.
            let spells = |at: usize, text: &str| {
                let mut got = String::new();
                for (cell, _) in &cells[at..] {
                    got.push_str(cell);
                    if got.len() >= text.len() {
                        break;
                    }
                }
                got.starts_with(text)
            };
            (0..cells.len()).find_map(|at| {
                if !spells(at, label) {
                    return None;
                }
                // The key's last cell sits a space and at most one cap before the label.
                (2..=3)
                    .filter_map(|gap| at.checked_sub(gap + key.len() - 1))
                    .find(|&start| spells(start, key))
                    .map(|start| cells[start].1)
            })
        })
    };
    Some(hue(key, label)? == hue("?", "help")?)
}

/// ADR-0075 — **`afkd top` attaches in all three layout shapes.** The daemon binds
/// and the client connects through the *same* resolver, so a split that repointed only one
/// side would leave the client refusing "no afkd daemon reachable". Drive the real pair —
/// a headless daemon and a real `afkd top` on a PTY — once per shape:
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
    /// One layout shape: the label a failure names it by, the `$HOME` both processes are
    /// pinned to, the extra env they both run under, and the socket path that shape
    /// predicts.
    struct Shape<'a> {
        label: &'a str,
        home: &'a std::path::Path,
        env: Vec<(&'a str, String)>,
        socket: std::path::PathBuf,
    }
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
    std::fs::write(xdg_config.path().join("afkd").join("daemon.afk"), &config)
        .expect("seed the xdg config");
    let flat = tempfile::TempDir::new().expect("afkd home");
    std::fs::write(flat.path().join("daemon.afk"), &config).expect("seed the flat config");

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

/// ADR-0080 — **the host-load strip, end to end against a real afkd.** The client samples
/// nothing: the numbers come off the wire from the daemon's own `/proc`, once a second, and
/// land on row 1 of the list's band.
///
/// The assertion is on the strip's **shape**, never on values: this runs on whatever machine
/// CI hands it, and an idle box legitimately reads `CPU ▁▁▁▁▁▁   0%` with `↓0/s ↑0/s`. So it
/// pins the parts that are structural — the `CPU ` lead-in, a percentage, a cell of the
/// eighths trend ladder, and both rate arrows with their `/s` — plus the geometry:
/// the column headers sit one row below a blank spacer, so the `Service` header is on
/// screen row 3 and row 2 is empty. The 100×40 grid is well above the width four lanes need,
/// and every lane floors at `▁`, so an idle CI box satisfies it.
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

    // The geometry on the real screen: the strip takes row 1, the blank spacer sits
    // directly above the body, and the column headers are on row 3.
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
///    answer reverts it at once, with the park's re-announced crash behind it.
/// 3. `ready` created, `s` → `Idle`: the entry really was parked `Stopped`, so the `Start`
///    is admitted and the service arms on a genuinely fresh thread.
#[test]
fn top_s_recovers_a_service_that_crashed_on_init() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "afkd"; import "svc:interval"
svc :: service(interval) {
  every 1h

  autostart false

  on_start proc() {
    $ test -f ready
  }
  on_run proc(run: afkd.Run) {
    $ true
  }
  on_stop proc() {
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

/// A service whose forced run holds `▶ Busy` for a catchable window: a `service(manual)` with
/// a slow `on_run` (`sleep 4`).
const SLOW_MANUAL: &str = "import \"afkd\"; import \"svc:manual\"\nsvc :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    $ sleep 4\n  }\n}\n";

/// A daemon running [`SLOW_MANUAL`], and an `afkd top` attached to it under `env` whose `t` has
/// forced the run, so the `svc` row reads `▶ Busy`; with the `(row, column)` of the badge's `▶`
/// glyph. The cell is located by **column position** on the row that carries the badge (never
/// a byte index: the `▶` is multi-byte, and a wide glyph left of it would slew one), so its
/// hue is the real SGR the client emitted, not a `TestBackend` value. The client's selection
/// bar is found before any key is sent, at whatever depth it paints. Its terminal is on a dark
/// ground.
fn busy_client(env: &[(&str, &str)]) -> (tempfile::TempDir, Daemon, CapturedTui, (u16, usize)) {
    busy_client_answering(env, Some(DARK_BACKGROUND))
}

/// [`busy_client`] on a terminal that answers the background query with `reply`, or never
/// answers it.
fn busy_client_answering(
    env: &[(&str, &str)],
    reply: Option<&'static [u8]>,
) -> (tempfile::TempDir, Daemon, CapturedTui, (u16, usize)) {
    let dir = dir_with_tree("", &[("grp", SLOW_MANUAL)]);
    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    // The default 100×40 grid.
    let tui = spawn_captured_answering(dir.path(), &["top"], env, 100, 40, reply);
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Service")),
        "the board never painted its column header on attach under {env:?}; last screen:\n{}",
        tui.screen()
    );
    tui.wait_for_selection(BUDGET, |rows| !rows.is_empty())
        .unwrap_or_else(|rows| {
            panic!(
                "no row carried the selection bar on attach under {env:?} (bar rows {rows:?}); \
                 last screen:\n{}",
                tui.screen()
            )
        });

    tui.send(b"t");
    assert!(
        tui.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("svc") && l.contains("▶ Busy"))),
        "the svc row never rendered its `▶ Busy` badge after the forced run; last screen:\n{}",
        tui.screen()
    );
    let badge = (0..40u16)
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
    (dir, daemon, tui, badge)
}

/// Every foreground colour on `tui`'s frame, with the cell's text and position.
fn frame_colours(tui: &CapturedTui) -> Vec<((usize, u16), String, vt100::Color)> {
    (0..40u16)
        .flat_map(|r| {
            tui.row_cells(r)
                .into_iter()
                .enumerate()
                .map(move |(x, (cell, fg))| ((x, r), cell, fg))
        })
        .collect()
}

/// The host-load chips at 24-bit, between the real client and daemon: the client reads its
/// depth and its terminal off its own environment, so under kitty's `TERM` every lane sits
/// between the two Powerline caps in the chip colour, the cpu bars in their blue, and under a
/// plain `TERM` the same strip draws square ends instead, never a glyph that terminal may lack.
/// The shape is asserted, never the values: the readings are this host's.
#[test]
fn top_draws_the_load_graphs_on_chips_under_truecolor() {
    /// The chip colour, `#1f2335`, which a round cap is drawn in.
    const CHIP: vt100::Color = vt100::Color::Rgb(0x1f, 0x23, 0x35);
    /// The cpu lane's blue, `#7dcfff`.
    const CPU: vt100::Color = vt100::Color::Rgb(0x7d, 0xcf, 0xff);
    const LEFT: &str = "\u{E0B6}";
    const RIGHT: &str = "\u{E0B4}";

    let dir = dir_with_tree("", &[("grp", &hourly("svc"))]);
    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    // Every variable the cap check reads is pinned, so the suite's own terminal cannot leak in.
    let client = |term: &str| {
        spawn_captured_with_env(
            dir.path(),
            &["top"],
            &[
                ("TERM", term),
                ("COLORTERM", "truecolor"),
                ("TERM_PROGRAM", ""),
                ("WT_SESSION", ""),
                ("NO_COLOR", ""),
            ],
        )
    };
    let strip_drawn = |s: &str| {
        let strip = s.lines().nth(1).unwrap_or("");
        strip.starts_with("CPU ")
            && strip.contains('%')
            && strip.contains('↓')
            && strip.contains('↑')
    };

    let tui = client("xterm-kitty");
    assert!(
        tui.wait_until(BUDGET, |s| strip_drawn(s)
            && s.lines().nth(1).is_some_and(|strip| {
                strip.matches(LEFT).count() == 4 && strip.matches(RIGHT).count() == 4
            })),
        "row 1 never drew four round chips under kitty; last screen:\n{}",
        tui.screen()
    );
    let cells = tui.row_cells(1);
    let left = cells
        .iter()
        .position(|(c, _)| c == LEFT)
        .expect("a left cap");
    let right = cells
        .iter()
        .position(|(c, _)| c == RIGHT)
        .expect("a right cap");
    assert_eq!(
        (cells[left].1, cells[right].1),
        (CHIP, CHIP),
        "the caps are drawn in the chip colour; row 1: {cells:?}"
    );
    assert_eq!(
        cells[left + 1].1,
        CPU,
        "the first bar cell on the cpu chip is the cpu blue; row 1: {cells:?}"
    );
    tui.send(b"q");
    assert_eq!(tui.wait_exit(BUDGET).status.code(), Some(0));

    let tui = client("xterm-256color");
    assert!(
        tui.wait_until(BUDGET, |s| strip_drawn(s)),
        "row 1 never carried the host-load strip under xterm; last screen:\n{}",
        tui.screen()
    );
    let strip = tui.screen().lines().nth(1).unwrap_or("").to_owned();
    assert!(
        !strip.contains(LEFT) && !strip.contains(RIGHT),
        "a terminal that may lack the caps draws square ends: {strip:?}"
    );
    tui.send(b"q");
    assert_eq!(tui.wait_exit(BUDGET).status.code(), Some(0));

    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The footer's key badges between the real client and daemon, read off the vt100 grid. At 16
/// colours each of the five keys is a reversed block with a blank cell either side and the
/// label after it, so the bottom row's text is the badges' and its reversed cells are exactly
/// the key blocks. A 40-column terminal drops keys from the right and keeps `? help`. Under
/// `NO_COLOR` the badge is the key and its label, with no reversed cell. Every variable the
/// client reads its depth and cap check from is pinned, so the suite's own terminal cannot
/// leak in.
#[test]
fn top_draws_the_footer_as_five_key_badges() {
    /// The idle service's footer at 16 colours, as `(key, label)` badges.
    const BADGES: [(&str, &str); 5] = [
        ("t", "run now"),
        ("o", "output"),
        ("Enter", "peek"),
        ("x", "stop"),
        ("?", "help"),
    ];

    let dir = dir_with_tree("", &[("grp", &hourly("svc"))]);
    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let client = |cols: u16, no_color: &str| {
        spawn_captured_sized(
            dir.path(),
            &["top"],
            &[
                ("TERM", "xterm-256color"),
                ("TERM_PROGRAM", ""),
                ("WT_SESSION", ""),
                ("COLORTERM", ""),
                ("NO_COLOR", no_color),
            ],
            cols,
            40,
        )
    };
    let bottom = |tui: &CapturedTui| -> String {
        tui.row_cells(39)
            .into_iter()
            .map(|(cell, _)| {
                if cell.is_empty() {
                    " ".to_owned()
                } else {
                    cell
                }
            })
            .collect::<String>()
            .trim_end()
            .to_owned()
    };
    // The text and the reversed-cell mask of `badges` at 16 colours, `cols` wide.
    let ansi_row = |badges: &[(&str, &str)], cols: usize| -> (String, Vec<bool>) {
        let mut text = String::new();
        let mut mask = Vec::new();
        for (i, (key, label)) in badges.iter().enumerate() {
            if i > 0 {
                text.push_str("   ");
                mask.extend([false; 3]);
            }
            let _ = write!(text, " {key}  {label}");
            mask.extend(std::iter::repeat_n(true, key.len() + 2));
            mask.extend(std::iter::repeat_n(false, label.len() + 1));
        }
        mask.resize(cols, false);
        (text, mask)
    };

    for (cols, badges) in [
        (100u16, &BADGES[..]),
        (40, &[BADGES[0], BADGES[1], BADGES[4]][..]),
    ] {
        let tui = client(cols, "");
        let (text, mask) = ansi_row(badges, usize::from(cols));
        assert!(
            tui.wait_until(BUDGET, |s| s.contains("svc") && bottom(&tui) == text),
            "the {cols}-column footer never read {text:?}; last screen:\n{}",
            tui.screen()
        );
        assert_eq!(
            tui.row_inverse(39),
            mask,
            "at {cols} columns only the key blocks are reversed; bottom row {:?}",
            bottom(&tui)
        );
        tui.send(b"q");
        assert_eq!(tui.wait_exit(BUDGET).status.code(), Some(0));
    }

    let tui = client(100, "1");
    let text = "t run now   o output   Enter peek   x stop   ? help";
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("svc") && bottom(&tui) == text),
        "the NO_COLOR footer never read {text:?}; last screen:\n{}",
        tui.screen()
    );
    assert!(
        !tui.row_inverse(39).contains(&true),
        "no footer cell is reversed under NO_COLOR"
    );
    tui.send(b"q");
    assert_eq!(tui.wait_exit(BUDGET).status.code(), Some(0));

    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A footer key the selection cannot take, between the real client and daemon: once `x` has
/// stopped the one service, its `t` and `x` badges recede whole at 16 colours, no reversed
/// block and every cell of key and label dark gray and dim, while the other three stay
/// reversed blocks and the row's text does not change. The run view's footer then lights a
/// live key's label with its key. Under `NO_COLOR` a dead badge's key and label are dim, and a
/// live badge's key is bold at full intensity beside a label that is neither.
#[test]
fn top_recedes_a_dead_badge_whole_and_lights_a_run_view_label() {
    /// The stopped service's footer, as `(key, label, live)` badges.
    const BADGES: [(&str, &str, bool); 5] = [
        ("t", "run now", false),
        ("o", "output", true),
        ("Enter", "peek", true),
        ("x", "stop", false),
        ("?", "help", true),
    ];
    /// The 16-colour receded fg, ratatui's `DarkGray`.
    const DARK_GRAY: vt100::Color = vt100::Color::Idx(8);
    /// The 16-colour lit fg, ratatui's `White`.
    const WHITE: vt100::Color = vt100::Color::Idx(15);

    let dir = dir_with_tree("", &[("grp", &hourly("svc"))]);
    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let client = |no_color: &str| {
        spawn_captured_sized(
            dir.path(),
            &["top"],
            &[
                ("TERM", "xterm-256color"),
                ("TERM_PROGRAM", ""),
                ("WT_SESSION", ""),
                ("COLORTERM", ""),
                ("NO_COLOR", no_color),
            ],
            100,
            40,
        )
    };
    // A row's text, one char per column, so a column is a char index.
    let row_text = |tui: &CapturedTui, row: u16| -> String {
        tui.row_cells(row)
            .into_iter()
            .map(|(cell, _)| {
                if cell.is_empty() {
                    " ".to_owned()
                } else {
                    cell
                }
            })
            .collect()
    };
    // The columns of each badge's key run (its blank ends included) and of its label, laid
    // from column 0 with `end` cells either side of a key.
    let badge_runs = |end: usize| -> Vec<(std::ops::Range<usize>, std::ops::Range<usize>, bool)> {
        let mut x = 0;
        let mut runs = Vec::new();
        for (key, label, live) in BADGES {
            let key_run = x..x + key.len() + 2 * end;
            x = key_run.end + 1;
            let label_run = x..x + label.len();
            x = label_run.end + 3;
            runs.push((key_run, label_run, live));
        }
        runs
    };

    // The row's text reads the same before and after the stop, so every wait below is on the
    // styles too: a frame the PTY splits cannot pass for a footer redrawn in the new state.
    // At 16 colours the stopped footer reverses the live key blocks only, and paints each dead
    // badge's key and label cells dark gray and dim.
    let stopped_look = |tui: &CapturedTui| {
        let (inverse, cells, weights) =
            (tui.row_inverse(39), tui.row_cells(39), tui.row_weights(39));
        badge_runs(1).into_iter().all(|(key_run, label_run, live)| {
            key_run.clone().all(|x| inverse[x] == live)
                && (live
                    || key_run
                        .chain(label_run)
                        .all(|x| (cells[x].1, weights[x]) == (DARK_GRAY, (false, true))))
        })
    };

    // 16 colours: stop the service, then read the footer.
    let tui = client("");
    let ansi_text = " t  run now    o  output    Enter  peek    x  stop    ?  help";
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Idle")
            && row_text(&tui, 39).trim_end() == ansi_text),
        "the idle footer never read {ansi_text:?}; last screen:\n{}",
        tui.screen()
    );
    tui.send(b"x");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Stopped")
            && row_text(&tui, 39).trim_end() == ansi_text
            && stopped_look(&tui)),
        "the footer never redrew `t` and `x` receded whole after the stop; last screen:\n{}",
        tui.screen()
    );
    // The same reads again, one assertion per cell, so a regression names its cell.
    let inverse = tui.row_inverse(39);
    let cells = tui.row_cells(39);
    let weights = tui.row_weights(39);
    for (key_run, label_run, live) in badge_runs(1) {
        let what = row_text(&tui, 39)[key_run.start..label_run.end].to_owned();
        for x in key_run.clone() {
            assert_eq!(
                inverse[x], live,
                "`{what}`: a live key is a reversed block, a dead one none; cell {x}"
            );
        }
        if !live {
            for x in key_run.chain(label_run) {
                assert_eq!(
                    (cells[x].1, weights[x]),
                    (DARK_GRAY, (false, true)),
                    "`{what}` recedes whole, dark gray and dim; cell {x}"
                );
            }
        }
    }

    // The run view's footer lights a live key's label with its key: the `?` and the four
    // cells of `help`, white and not dim.
    tui.send(b"o");
    let help_cells = |tui: &CapturedTui| -> Option<Vec<(vt100::Color, bool)>> {
        let row = (0..40u16).find(|&r| row_text(tui, r).contains("? help"))?;
        let text = row_text(tui, row);
        let at = text[..text.find("? help")?].chars().count();
        let (cells, weights) = (tui.row_cells(row), tui.row_weights(row));
        Some(
            std::iter::once(at)
                .chain(at + 2..at + 6)
                .map(|x| (cells[x].1, weights[x].1))
                .collect(),
        )
    };
    assert!(
        tui.wait_until(BUDGET, |_| help_cells(&tui)
            .is_some_and(|cells| cells == [(WHITE, false); 5])),
        "the run view's `? help` was never lit whole, key and label: {:?}; last screen:\n{}",
        help_cells(&tui),
        tui.screen()
    );
    tui.send(b"q");
    assert_eq!(tui.wait_exit(BUDGET).status.code(), Some(0));

    // NO_COLOR, on the stopped service: weight alone carries the two looks. A live badge's key
    // is bold and its label neither bold nor dim; a dead badge's key and label are dim.
    let plain_weights = |live: bool| {
        if live {
            ((true, false), (false, false))
        } else {
            ((false, true), (false, true))
        }
    };
    let plain_look = |tui: &CapturedTui| {
        let weights = tui.row_weights(39);
        badge_runs(0).into_iter().all(|(key_run, label_run, live)| {
            let (key, label) = plain_weights(live);
            weights[key_run].iter().all(|w| *w == key)
                && weights[label_run].iter().all(|w| *w == label)
        })
    };
    let tui = client("1");
    let plain_text = "t run now   o output   Enter peek   x stop   ? help";
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Stopped")
            && row_text(&tui, 39).trim_end() == plain_text
            && plain_look(&tui)),
        "the NO_COLOR footer never drew the stopped service's weights; last screen:\n{}",
        tui.screen()
    );
    let weights = tui.row_weights(39);
    for (key_run, label_run, live) in badge_runs(0) {
        let (key, label) = plain_weights(live);
        for x in key_run {
            assert_eq!(weights[x], key, "NO_COLOR key cell {x} (live={live})");
        }
        for x in label_run {
            assert_eq!(weights[x], label, "NO_COLOR label cell {x} (live={live})");
        }
    }
    tui.send(b"q");
    assert_eq!(tui.wait_exit(BUDGET).status.code(), Some(0));

    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The palette depth end-to-end (ADR-0060 §7): a terminal whose `COLORTERM` advertises 24-bit
/// colour, as `truecolor` or `24bit`, makes a live `afkd top` paint the `▶ Busy` state cell in
/// the night look's accent blue `#7aa2f7` instead of the terminal-defined ANSI cyan, and mark
/// the running row with the one-cell `◆` text mark in that blue. No
/// file asks for it: the client reads its depth off the terminal alone. The `?` legend then
/// explains those marks as drawn: its executing note is the `◆` in the accent and its failed
/// note the `◇` in the alarm red.
///
/// The absence sweep is what makes it a *move*: no cell on the frame carries ANSI cyan, so the
/// accent is out of the 16-colour palette rather than a second spelling of it. And the
/// client's selection bar is found by `selection_bar_rows` before any key is sent, which at
/// this depth is the 24-bit `#232a45` bar: the helper really is palette-independent, not
/// quietly pinned to `Indexed(24)`.
#[test]
fn top_paints_busy_in_the_brand_blue_under_truecolor() {
    /// The TUI's accent at 24-bit depth: the night look's `#7aa2f7`.
    const ACCENT: vt100::Color = vt100::Color::Rgb(0x7a, 0xa2, 0xf7);
    /// ANSI cyan (SGR 36), the accent at the 16-colour depth, which must appear nowhere here.
    const ANSI_CYAN: vt100::Color = vt100::Color::Idx(6);
    /// The TUI's alarm at 24-bit depth: the night look's `#f7768e`.
    const ALARM: vt100::Color = vt100::Color::Rgb(0xf7, 0x76, 0x8e);

    for colorterm in ["truecolor", "24bit"] {
        // `NO_COLOR` is set empty rather than left to the ambient environment: the convention
        // counts a *non-empty* value as "suppress", so this pins the precedence's top rung
        // open without depending on how the suite was launched.
        let env = [("COLORTERM", colorterm), ("NO_COLOR", "")];
        let (_dir, daemon, tui, (row, col)) = busy_client(&env);
        let cells = tui.row_cells(row);
        assert_eq!(
            cells[col].1,
            ACCENT,
            "the `▶ Busy` state cell paints the accent blue under COLORTERM={colorterm}; \
             last screen:\n{}",
            tui.screen()
        );
        // The label rides the same hue as its glyph — the accent is the whole `State` cell,
        // not one decorated character.
        assert_eq!(
            cells[col + 2].0,
            "B",
            "the badge label follows its glyph one space later"
        );
        assert_eq!(
            cells[col + 2].1,
            ACCENT,
            "the badge label carries the accent too"
        );
        // The row leads with its executing mark, the one-cell text diamond in the same blue.
        let (mark, mark_fg) = cells
            .iter()
            .find(|(c, _)| !c.trim().is_empty())
            .expect("the busy row draws its cells");
        assert_eq!(
            (mark.as_str(), *mark_fg),
            ("◆", ACCENT),
            "the busy row's first cell is the executing `◆` in the accent under \
             COLORTERM={colorterm}; last screen:\n{}",
            tui.screen()
        );

        // The move, not an addition: the 16-colour cyan is gone from the whole frame.
        for ((x, r), cell, fg) in frame_colours(&tui) {
            assert_ne!(
                fg, ANSI_CYAN,
                "cell ({x},{r}) {cell:?} still paints the ANSI cyan the accent moved off \
                 under COLORTERM={colorterm}"
            );
        }

        // The legend explains the marks the board draws: each mark note's glyph, the first
        // painted cell left of its label, is the list's text mark in the list's hue.
        tui.send(b"?");
        assert!(
            tui.wait_until(BUDGET, |s| s.contains("Failed runs or crashed")),
            "the `?` legend opens under COLORTERM={colorterm}; last screen:\n{}",
            tui.screen()
        );
        for (label, want) in [
            ("Executing now", ("◆", ACCENT)),
            ("Failed runs or crashed", ("◇", ALARM)),
        ] {
            let screen = tui.screen();
            let row = screen
                .lines()
                .position(|line| line.contains(label))
                .expect("the legend row is on screen") as u16;
            let cells = tui.row_cells(row);
            let at = (0..cells.len())
                .find(|&x| {
                    cells[x..]
                        .iter()
                        .take(label.len())
                        .map(|(c, _)| c.as_str())
                        .collect::<String>()
                        == label
                })
                .expect("the label's cells spell it");
            let (glyph, fg) = cells[..at]
                .iter()
                .rev()
                .find(|(c, _)| !c.trim().is_empty())
                .expect("the note draws a glyph before its label");
            assert_eq!(
                (glyph.as_str(), *fg),
                want,
                "the {label:?} note's glyph under COLORTERM={colorterm}; last screen:\n{screen}"
            );
        }
        tui.send(b"?");
        assert!(
            tui.wait_until(BUDGET, |s| !s.contains("Executing now")),
            "the `?` legend closes under COLORTERM={colorterm}; last screen:\n{}",
            tui.screen()
        );

        tui.send(b"q");
        let client = tui.wait_exit(BUDGET);
        assert_eq!(
            client.status.code(),
            Some(0),
            "the client detaches with exit 0"
        );
        assert!(
            client.stderr.is_empty(),
            "picking the depth prints nothing on stderr: {}",
            String::from_utf8_lossy(&client.stderr)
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
}

/// The other two depths, end-to-end: with no `COLORTERM` the busy accent is the 16-colour ANSI
/// cyan, on the `▶ Busy` cell and on the row's one-cell `◆` mark, and under a non-empty
/// `NO_COLOR` a terminal that advertises 24-bit colour still gets the `◆` mark, no hue on the
/// busy cell or the mark and no 24-bit colour anywhere on the frame, since `NO_COLOR` outranks
/// the depth.
#[test]
fn top_paints_ansi_without_a_truecolor_terminal_and_nothing_under_no_color() {
    // The spawner removes any ambient `COLORTERM`, so this is a terminal that advertises none.
    /// The first painted cell of `row`: the row's mark and its fg.
    fn mark(tui: &CapturedTui, row: u16) -> (String, vt100::Color) {
        tui.row_cells(row)
            .into_iter()
            .find(|(c, _)| !c.trim().is_empty())
            .expect("the busy row draws its cells")
    }

    let (_dir, daemon, tui, (row, col)) = busy_client(&[("NO_COLOR", "")]);
    assert_eq!(
        tui.row_cells(row)[col].1,
        vt100::Color::Idx(6),
        "without a 24-bit terminal the `▶ Busy` cell is the ANSI cyan; last screen:\n{}",
        tui.screen()
    );
    assert_eq!(
        mark(&tui, row),
        ("◆".to_owned(), vt100::Color::Idx(6)),
        "without a 24-bit terminal the busy row leads with the `◆` in the ANSI cyan; last \
         screen:\n{}",
        tui.screen()
    );
    // Neither depth asks the terminal for its ground, though it would answer.
    assert!(
        tui.background_queries().is_empty(),
        "a terminal without 24-bit colour is never asked for its background"
    );
    assert_eq!(
        tui.device_attribute_queries(),
        0,
        "a terminal without 24-bit colour is never asked for its attributes"
    );
    detach_and_drain(tui, daemon);

    let (_dir, daemon, tui, (row, col)) =
        busy_client(&[("COLORTERM", "truecolor"), ("NO_COLOR", "1")]);
    assert_eq!(
        tui.row_cells(row)[col].1,
        vt100::Color::Default,
        "under NO_COLOR the `▶ Busy` cell carries no hue; last screen:\n{}",
        tui.screen()
    );
    assert_eq!(
        mark(&tui, row),
        ("◆".to_owned(), vt100::Color::Default),
        "under NO_COLOR the busy row leads with an unhued `◆`; last screen:\n{}",
        tui.screen()
    );
    for ((x, r), cell, fg) in frame_colours(&tui) {
        assert!(
            !matches!(fg, vt100::Color::Rgb(..)),
            "cell ({x},{r}) {cell:?} paints the 24-bit {fg:?} under NO_COLOR"
        );
    }
    assert!(
        tui.background_queries().is_empty(),
        "NO_COLOR never asks the terminal for its background"
    );
    assert_eq!(
        tui.device_attribute_queries(),
        0,
        "NO_COLOR never asks the terminal for its attributes"
    );
    detach_and_drain(tui, daemon);
}

/// The day look end to end: a 24-bit client asks its terminal for the background once, on the
/// primary screen before the alternate one, and paints by the answer. On a white ground (ST
/// ended) the busy cell, its label and the row's `◆` wear the day accent `#225ec8`, the
/// selected row's bold name the day's darkest step `#1a1b26`, the bar is the day `#dee8fc`,
/// and no cell keeps a night triple. A black ground (BEL ended) keeps the night accent, and a
/// terminal without OSC 11, which answers only the DA1 query sent after it, gets the 16-colour
/// cyan.
#[test]
fn top_wears_the_day_palette_on_a_light_terminal() {
    const DAY_ACCENT: vt100::Color = vt100::Color::Rgb(0x22, 0x5e, 0xc8);
    const DAY_BRIGHT: vt100::Color = vt100::Color::Rgb(0x1a, 0x1b, 0x26);
    const NIGHT_ACCENT: vt100::Color = vt100::Color::Rgb(0x7a, 0xa2, 0xf7);
    const NIGHT_TEXT: vt100::Color = vt100::Color::Rgb(0xc0, 0xca, 0xf5);
    let env = [("COLORTERM", "truecolor"), ("NO_COLOR", "")];

    let white: &[u8] = b"\x1b]11;rgb:ffff/ffff/ffff\x1b\\";
    let (_dir, daemon, tui, (row, col)) = busy_client_answering(&env, Some(white));
    let cells = tui.row_cells(row);
    assert_eq!(
        (cells[col].1, cells[col + 2].0.as_str(), cells[col + 2].1),
        (DAY_ACCENT, "B", DAY_ACCENT),
        "the `▶ Busy` cell and its label wear the day accent; last screen:\n{}",
        tui.screen()
    );
    let (mark, mark_fg) = cells
        .iter()
        .find(|(c, _)| !c.trim().is_empty())
        .expect("the busy row draws its cells");
    assert_eq!(
        (mark.as_str(), *mark_fg),
        ("◆", DAY_ACCENT),
        "the busy row's `◆` wears the day accent; last screen:\n{}",
        tui.screen()
    );
    let name = (0..cells.len())
        .find(|&x| {
            cells[x..]
                .iter()
                .take(3)
                .map(|(c, _)| c.as_str())
                .eq(["s", "v", "c"])
        })
        .expect("the busy row names svc");
    assert_eq!(
        cells[name].1,
        DAY_BRIGHT,
        "the selected row's bold name wears the day's bright; last screen:\n{}",
        tui.screen()
    );
    let bar = tui.selection_bar_rows();
    assert!(
        bar.iter().any(|r| r.contains("svc")),
        "the svc row carries the day bar: {bar:?}"
    );
    for ((x, r), cell, fg) in frame_colours(&tui) {
        assert!(
            fg != NIGHT_ACCENT && fg != NIGHT_TEXT,
            "cell ({x},{r}) {cell:?} keeps the night {fg:?} on a light terminal"
        );
    }
    assert_eq!(
        tui.background_queries(),
        [false],
        "asked once, before the alternate screen"
    );
    detach_and_drain(tui, daemon);

    let black: &[u8] = b"\x1b]11;rgb:0000/0000/0000\x07";
    let (_dir, daemon, tui, (row, col)) = busy_client_answering(&env, Some(black));
    assert_eq!(
        tui.row_cells(row)[col].1,
        NIGHT_ACCENT,
        "a BEL-ended black ground keeps the night accent; last screen:\n{}",
        tui.screen()
    );
    assert_eq!(tui.background_queries(), [false], "asked once");
    detach_and_drain(tui, daemon);

    let (_dir, daemon, tui, (row, col)) = busy_client_answering(&env, None);
    assert_eq!(
        tui.row_cells(row)[col].1,
        vt100::Color::Idx(6),
        "a terminal without OSC 11 gets the 16-colour cyan; last screen:\n{}",
        tui.screen()
    );
    assert_eq!(tui.background_queries(), [false], "asked once, unanswered");
    detach_and_drain(tui, daemon);
}

/// Two services whose forced runs each hold `▶ Busy` for a catchable window, as
/// [`SLOW_MANUAL`] does: `grp.alpha` first, `grp.beta` second.
const TWO_SLOW_MANUAL: &str = "import \"afkd\"; import \"svc:manual\"\nalpha :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    $ sleep 4\n  }\n}\nbeta :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    $ sleep 4\n  }\n}\n";

/// A background reply that comes late, end to end: a 24-bit `afkd top` whose terminal holds its
/// answer to the start-up queries past the 100 ms wait, whole or after its first nine bytes,
/// paints 16 colours, and the reply crossterm reads afterwards reaches the keymap as no key.
/// Its `r` would restart the selected service, its `g` jump from `beta` to `alpha`, its `b` turn
/// the busy lens on and its `/` open the filter and type the rest in. None of it happens: the
/// daemon records no restart, the bar stays where it was, both rows stay listed under the same
/// column header with no lens, and the `t` typed after the reply forces the selected service's
/// run as usual. While a whole reply is owed a `j` moves the bar to `beta`; while the body of a
/// split one is owed a printable key reads as part of it, so none is typed before it comes.
#[test]
fn top_drops_a_background_reply_that_comes_late() {
    let white: &'static [u8] = b"\x1b]11;rgb:ffff/ffff/ffff\x1b\\";
    let env = [("COLORTERM", "truecolor"), ("NO_COLOR", "")];
    for on_time in [0, 9] {
        let dir = dir_with_tree("", &[("grp", TWO_SLOW_MANUAL)]);
        let daemon = spawn_headless(dir.path(), &[]);
        assert!(
            wait_for(&socket_path(dir.path()), BUDGET),
            "the daemon never bound its control socket"
        );
        let tui = spawn_captured_late(dir.path(), &["top"], &env, Some(white), on_time, (100, 40));
        assert!(
            tui.wait_until(BUDGET, |s| s.contains("alpha") && s.contains("beta")),
            "{on_time} on time: the board never listed both services; last screen:\n{}",
            tui.screen()
        );
        let selected = if on_time == 0 {
            tui.send(b"j");
            "beta"
        } else {
            "alpha"
        };
        let bar = tui
            .wait_for_selection(
                BUDGET,
                |rows| matches!(rows, [row] if row.contains(selected)),
            )
            .unwrap_or_else(|rows| {
                panic!("{on_time} on time: the bar is never on {selected} (bar rows {rows:?})")
            });
        let header = |s: &str| s.lines().find(|l| l.contains("Service")).map(str::to_owned);
        let header_before = header(&tui.screen());
        assert!(
            header_before.is_some(),
            "{on_time} on time: a column header"
        );

        tui.release_answers();
        tui.send(b"t");
        assert!(
            tui.wait_until(BUDGET, |s| s
                .lines()
                .any(|l| l.contains(selected) && l.contains("▶ Busy"))),
            "{on_time} on time: the `t` after the late reply never forced {selected}'s run; last \
             screen:\n{}",
            tui.screen()
        );

        let screen = tui.screen();
        assert_eq!(
            tui.selection_bar_rows().len(),
            1,
            "{on_time} on time: one bar; last screen:\n{screen}"
        );
        assert!(
            tui.selection_bar_rows()[0].contains(selected),
            "{on_time} on time: the bar stays on {selected}, as it was {bar:?}; last \
             screen:\n{screen}"
        );
        assert!(
            screen.contains("alpha")
                && screen.contains("beta")
                && !screen.contains("busy only")
                && !screen.contains("ffff"),
            "{on_time} on time: no lens and no filter text; last screen:\n{screen}"
        );
        assert_eq!(
            header(&screen),
            header_before,
            "{on_time} on time: the column header is unchanged"
        );
        let log = std::fs::read_to_string(daemon_log(dir.path())).unwrap_or_default();
        assert!(
            !log.contains("restart grp."),
            "{on_time} on time: the late reply restarted a service; daemon log:\n{log}"
        );
        let badge = (0..40u16).find_map(|r| {
            let cells = tui.row_cells(r);
            let text: String = cells.iter().map(|(c, _)| c.as_str()).collect();
            text.contains(selected)
                .then(|| cells.iter().find(|(c, _)| c == "▶").map(|(_, fg)| *fg))
                .flatten()
        });
        assert_eq!(
            badge,
            Some(vt100::Color::Idx(6)),
            "{on_time} on time: no reply in the wait paints 16 colours; last screen:\n{screen}"
        );
        assert_eq!(
            (tui.background_queries(), tui.device_attribute_queries()),
            (vec![false], 1),
            "{on_time} on time: asked once, before the alternate screen"
        );
        detach_and_drain(tui, daemon);
    }
}

/// A service whose every run fails: a `service(manual)` whose `on_run` is `$ false`.
const FAILING_MANUAL: &str = "import \"afkd\"; import \"svc:manual\"\nbroken :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    $ false\n  }\n}\n";

/// The troubled mark on a client that attached **after** the failure: a run of
/// [`FAILING_MANUAL`] fails before any `afkd top` attaches, so no client folds its live
/// `RunFailed`, and the board still wears the troubled `◇`: bold in the ANSI red at the default
/// depth, bold and unhued under `NO_COLOR`, and in the alarm red under a 24-bit terminal. The
/// mark crosses in the attach snapshot, the daemon's own record of a run failed since the
/// service armed. Every client attaches after the failure and nothing re-arms between them, so
/// one daemon serves them all.
#[test]
fn top_wears_the_troubled_mark_after_a_failed_run_it_did_not_watch() {
    /// The alarm red, `#f7768e`, the troubled `◇` at 24-bit depth.
    const ALARM: vt100::Color = vt100::Color::Rgb(0xf7, 0x76, 0x8e);

    let dir = dir_with_tree("", &[("grp", FAILING_MANUAL)]);
    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for_log_count(dir.path(), "loaded:", 1),
        "the daemon never loaded its config"
    );
    let out = run_subcommand_args(dir.path(), &["run", "grp.broken"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the run was accepted; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The daemon has folded the failure before any client attaches.
    let line = status_line_containing(dir.path(), "grp.broken", "fail 1");
    assert!(line.contains("fail 1"), "the run failed: {line}");

    // (env, the mark's fg, its (bold, dim) below 24-bit). The 24-bit mark is the hue alone,
    // and its weight there is the selected row's.
    for (env, want_fg, want_weight) in [
        (
            vec![("NO_COLOR", "")],
            vt100::Color::Idx(1),
            Some((true, false)),
        ),
        (
            vec![("NO_COLOR", "1")],
            vt100::Color::Default,
            Some((true, false)),
        ),
        (
            vec![("COLORTERM", "truecolor"), ("NO_COLOR", "")],
            ALARM,
            None,
        ),
    ] {
        let tui = spawn_captured_with_env(dir.path(), &["top"], &env);
        assert!(
            tui.wait_until(BUDGET, |s| s
                .lines()
                .any(|l| l.contains("grp.broken") && l.contains("Idle"))),
            "the broken row never settled `Idle` under {env:?}; last screen:\n{}",
            tui.screen()
        );
        let row = (0..40u16)
            .find(|&r| {
                let text: String = tui.row_cells(r).iter().map(|(c, _)| c.as_str()).collect();
                text.contains("grp.broken")
            })
            .unwrap_or_else(|| panic!("the broken row is on screen:\n{}", tui.screen()));
        let cells = tui.row_cells(row);
        let at = cells
            .iter()
            .position(|(c, _)| !c.trim().is_empty())
            .expect("the broken row draws its cells");
        assert_eq!(
            (cells[at].0.as_str(), cells[at].1),
            ("◇", want_fg),
            "the row leads with the troubled `◇` under {env:?}; last screen:\n{}",
            tui.screen()
        );
        if let Some(weight) = want_weight {
            assert_eq!(
                tui.row_weights(row)[at],
                weight,
                "the troubled mark's (bold, dim) under {env:?}; last screen:\n{}",
                tui.screen()
            );
        }
        tui.send(b"q");
        assert_eq!(
            tui.wait_exit(BUDGET).status.code(),
            Some(0),
            "the client detaches with exit 0"
        );
    }
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly (exit 0); stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A **claim-bearing** poller's whole pre-run window on a real screen.
///
/// A claim-bearing beat takes its lane *before* it polls (so a waiter never holds a claimed
/// item it cannot start), which is a level above the `QueuedRunner` the keyless path parks in;
/// an acquire that announced nothing but a scrollback line would leave a plugin poller
/// waiting behind a lane-mate reading `● Idle` with a blank `Next Run` on every surface — the
/// dashboard, `afkd status`, and a `daemon.log` with no `queued` line. The window *after*
/// the lane would read the same way: identity resolve, stale-claim reap, poll and
/// claim, tens of seconds of network under a badge saying the service was resting.
///
/// Driven by the poller plugin over an **empty inbox**, each poll deliberately slowed by
/// [`CHECK_DELAY`]. The empty poll is the leg with no closing `run_started` at all, so a
/// card stranded in `Queued` or `Checking` forever is what a missing close looks
/// like; the slow route is what makes the check's dwell observable rather than a sub-frame
/// blink. The row must read `▷ Queued` with the outline `◇` and a blanked `Next Run` behind a
/// keyless holder, the lane's own row must draw that holder as an executing `◆` and the waiter
/// as a parked `◇` behind its door, `afkd status` must name the lane (`queued … [queue heavy]`),
/// then — once the lane frees — `◎ Checking` with a dwell that visibly advances, and finally a
/// plain `● Idle` with a **live** `Next Run`, the reappearing countdown being the only
/// announcement the close gets. The transcript is read at teardown for its one `queued` line.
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
        daemon_afk(dir.path()),
        format!(
            r#"import "afkd"; import "svc:interval"

import "@local/inbox"

heavy :: queue

holder :: service(interval) {{
  every 1h

  queue heavy

  on_run proc(run: afkd.Run) {{
    $ sleep 10
  }}
}}

waiter :: service(inbox) {{
  dir   "{inbox}"
  every 30s

  work_dir "{root}"
  queue    heavy

  on_run proc(run: afkd.Run, item: inbox.Item) {{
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
            && l.contains("◆")
            && l.contains("▶ Busy"))),
        "the holder row never went ◆ ▶ Busy; last screen:\n{}",
        tui.screen()
    );

    // …then force a run of `waiter` behind it. Its beat parks at the lane's door before it has
    // asked its plugin anything at all: `▷ Queued`, the outline ◇ (nothing is executing), and
    // the countdown it carried a moment ago gone.
    tui.send(b"j");
    tui.send(b"t");
    assert!(
        tui.wait_until(BUDGET, |s| s.lines().any(|l| l.contains("waiter")
            && l.contains("◇")
            && l.contains("▷ Queued"))
            && tui.column_cell("Next Run", "waiter").as_deref() == Some("")),
        "the waiter row never rendered `▷ Queued` with an outline ◇ and a blanked countdown; \
         last screen:\n{}",
        tui.screen()
    );
    // The lane's own row pictures the same two runs in the services' marks: the holder holds
    // the one-wide lane as an executing ◆, and the waiter stands behind its door as a parked ◇.
    assert!(
        tui.wait_until(BUDGET, |s| s.lines().any(|l| {
            let l = l.trim_start();
            l.starts_with("≡ heavy") && l.contains("◆ ╎ ◇")
        })),
        "the `heavy` lane row never drew its holder as ◆ and its waiter as ◇ behind the door; \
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
    // the beat spends *asking* its board, still with the outline ◇ and still with no countdown:
    // nothing has been claimed, so nothing is running.
    assert!(
        tui.wait_until(BUDGET, |s| s.lines().any(|l| l.contains("waiter")
            && l.contains("◇")
            && l.contains("◎ Checking"))
            && tui.column_cell("Next Run", "waiter").as_deref() == Some("")),
        "the waiter row never rendered `◎ Checking` with an outline ◇ and a blanked countdown \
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

/// Stands up a daemon whose `busy` service (`service(manual)`) runs `echo PRE''MARK` then wedges
/// on `cat wedge.fifo`, and holds it there mid-run: a throwaway client forces a run of it, waits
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
/// the tree has real nesting to render — what the TCP test below needs to observe served leaves
/// hanging off a backfilled parent rather than re-rooting as orphans. A released wedge ends on
/// `$ false`, so the run fails and the default `keep_runs`, `On_Fail`, keeps it for the
/// reconnect to reseed.
const WEDGE_NESTED: &str = "wedge()";
const WEDGE_WORKFLOW: &str =
    "wedge :: proc() {\n  $ echo PRE''MARK\n  $ cat wedge.fifo\n  $ false\n}\n";

/// [`wedged_busy_daemon`] with `main_extra` in the entry file (a `daemon { … }` block, for the
/// two-process TCP test below), `grp_extra` beside `busy` in package `grp` (the
/// [`WEDGE_WORKFLOW`] proc its body calls), and `run_body` as the service's `on_run`, one
/// statement per line. `("", "", WEDGE_STEPS)` is the plain fixture the local caller uses.
fn wedged_busy_daemon_with(
    main_extra: &str,
    grp_extra: &str,
    run_body: &str,
) -> (tempfile::TempDir, std::path::PathBuf, Daemon) {
    use std::os::unix::ffi::OsStrExt;

    let run_body: String = run_body.lines().fold(String::new(), |mut out, l| {
        let _ = writeln!(out, "    {l}");
        out
    });
    let dir = dir_with_tree(
        main_extra,
        &[(
            "grp",
            &format!(
                "import \"afkd\"; import \"svc:manual\"\n{grp_extra}\nbusy :: service(manual) {{\n  on_run proc(run: afkd.Run) {{\n{run_body}  }}\n}}\n"
            ),
        )],
    );
    // The FIFO the run wedges on: `cat` blocks on the FIFO's open until a writer appears, so
    // the run is genuinely in flight (the card `Busy`) with no client watching.
    let fifo = dir.path().join("wedge.fifo");
    let cpath = std::ffi::CString::new(fifo.as_os_str().as_bytes()).expect("fifo path");
    assert_eq!(
        // SAFETY: `cpath` is a NUL-terminated `CString` that lives across the call, and
        // `mkfifo` only reads it.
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
            && s.contains("run now")),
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
    // `echo PRE''MARK` already opened AND closed (the run body is sequential). A run that
    // keeps no dir of its own writes them under the live base until it ends, under its
    // `pkg.name` identity (reference §12.7).
    let runs = temp_runs_root(dir.path()).join("grp.busy");
    let trace_has = |needle: &str| {
        std::fs::read_dir(&runs)
            .into_iter()
            .flatten()
            .flatten()
            .any(|entry| {
                std::fs::read_to_string(entry.path().join("trace.jsonl"))
                    .is_ok_and(|body| body.contains(needle))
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

/// Releases the wedge: opens the FIFO's write end (a blocking open succeeds because the wedged
/// `cat` is the reader) and immediately drops it, so `cat` reads EOF, the run drains, and the
/// daemon can exit cleanly on the teardown SIGINT.
fn release_wedge(fifo: &std::path::Path) {
    drop(
        std::fs::OpenOptions::new()
            .write(true)
            .open(fifo)
            .expect("open the FIFO write end to release the wedge"),
    );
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

/// An `afkd @127.0.0.1:<port> top` from an **empty** client home — no config, no services, no
/// runs — that answers the gated daemon's password prompt with `s3cret`. The answer is typed
/// into the PTY right after the spawn: canonical-mode input queues on the terminal until the
/// no-echo prompt reads it, which it does only once the daemon has challenged. The client's own
/// `<state dir>/runs` and `TMPDIR` are empty, so any run-tree node it renders can only have
/// come from the daemon over the wire.
fn tcp_client(port: u16) -> (tempfile::TempDir, CapturedTui) {
    let home = tempfile::TempDir::new().expect("tempdir");
    let tui = spawn_captured(home.path(), &[&format!("@127.0.0.1:{port}"), "top"]);
    tui.send(b"s3cret\r");
    (home, tui)
}

/// Asserts that `client` asked for the password exactly once on its stderr, so every redial
/// after the first carried the answer it was given.
fn prompted_once(client: &std::process::Output) {
    let stderr = String::from_utf8_lossy(&client.stderr);
    assert_eq!(
        stderr.matches("Password:").count(),
        1,
        "the client prompts once and reuses the answer; stderr=\n{stderr}"
    );
}

/// A **TCP** client gets its run tree from the daemon, on attach and again on reconnect. The
/// on-attach backfill is a disk read, and a remote client has no path to the daemon's disk, so
/// the daemon performs that read itself and serves it as a `Frame::Backfill` burst, per
/// *connection* — and `await_reconnect` opens a fresh one, so this is the end-to-end proof that
/// the reconnect path was not forgotten. Mid-run the run keeps no dir of its own, so a client
/// attaching then is served the nodes off the daemon's live base. Released, the run fails, so
/// it is kept, listed once, and is what the reconnect reseeds from. The client's home holds no
/// runs of its own, and the reseed builds a fresh (fully collapsed, empty-tree) model, so the
/// pre-restart nodes reappearing can only have been served over the new connection. The wedged
/// body is the **nested** shape ([`WEDGE_NESTED`]), so the served leaves must also render
/// **indented beneath** their `wedge()` proc ancestor rather than re-root as bare leaves.
#[test]
fn top_tcp_reconnect_reseeds_the_run_tree() {
    let port = free_loopback_port();
    let (dir, fifo, daemon1) =
        wedged_busy_daemon_with(&tcp_daemon_block(port), WEDGE_WORKFLOW, WEDGE_NESTED);
    assert!(
        wait_for_log_count(dir.path(), "tcp endpoint bound", 1),
        "the first daemon never bound its TCP endpoint"
    );

    let (_client_home, remote) = tcp_client(port);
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

    // A second client attaching mid-run is served the run's nodes off the daemon's live base:
    // its own home and `TMPDIR` hold nothing.
    let (_mid_home, mid) = tcp_client(port);
    assert!(
        mid.wait_until(BUDGET, |s| s.contains("busy")),
        "the mid-run client never attached over TCP; last screen:\n{}",
        mid.screen()
    );
    mid.send(b"o");
    mid.send(b"\t");
    assert!(
        mid.wait_until(BUDGET, |s| s.contains("Tree")
            && s.contains("echo PRE")
            && s.contains("cat wedge")),
        "a TCP attach mid-run was not served the run's nodes; last screen:\n{}",
        mid.screen()
    );
    mid.send(b"q");
    let mid = mid.wait_exit(BUDGET);
    assert_eq!(
        mid.status.code(),
        Some(0),
        "the mid-run client detaches with exit 0"
    );
    prompted_once(&mid);

    // Release the wedge first, so the run drains and the first daemon can exit cleanly (a
    // wedged `cat` would park the graceful drain). The run then fails, so it is kept on the
    // *daemon's* disk.
    release_wedge(&fifo);
    signal_child(&daemon1, libc::SIGINT);
    let out1 = wait_or_kill(daemon1, BUDGET);
    assert_eq!(
        out1.status.code(),
        Some(0),
        "the first daemon drains cleanly on SIGINT; stderr=\n{}",
        String::from_utf8_lossy(&out1.stderr)
    );
    let kept =
        std::fs::read_dir(runs_root(dir.path()).join("grp.busy")).map_or_default(Iterator::count);
    assert_eq!(kept, 1, "the failed run is not kept once");
    assert!(
        !temp_runs_root(dir.path()).join("grp.busy").exists(),
        "the failed run left its live dir behind"
    );
    let listed = run_subcommand_args(dir.path(), &["runs", "grp.busy"]);
    let listing = String::from_utf8_lossy(&listed.stdout);
    let rows: Vec<&str> = listing.lines().skip(1).collect();
    assert!(
        rows.len() == 1 && rows[0].ends_with("failed"),
        "the failed run must list once; stdout=\n{listing}\nstderr=\n{}",
        String::from_utf8_lossy(&listed.stderr)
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
    let screen = remote.screen();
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

    // The reconnect redialled with the password typed at the first prompt, never asking again.
    remote.send(b"q");
    let remote = remote.wait_exit(BUDGET);
    assert_eq!(
        remote.status.code(),
        Some(0),
        "the remote client detaches with exit 0"
    );
    prompted_once(&remote);
    signal_child(&daemon2, libc::SIGINT);
    assert_eq!(
        wait_or_kill(daemon2, BUDGET).status.code(),
        Some(0),
        "the second daemon drains cleanly (exit 0)"
    );
}

/// No duplication across the backfill→live seam: after the cold busy
/// attach backfills the in-progress tree, releasing the wedge closes the leaf **live**. The
/// disk-backfilled node must NOT double (its `Opened` is on disk *and*, in the overlap window,
/// on the live channel), and the in-progress leaf must transition to **closed in place**, not
/// spawn a duplicate sibling. Guards the **log** seam the same way: the busy log IS backfilled,
/// and the daemon re-streams that same run's trailing lines live, so the ring's `LogSeam`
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
                      // The backfilled tree shows the still-open `cat wedge.fifo` leaf as Running
                      // (its `⋯` ST glyph), alongside the closed `echo PRE''MARK` leaf.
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
    // in the tree pane. Count the tree-node form (the `⚙︎` kind glyph prefix), which a log
    // line of the narrated tree (`  $ echo PRE…`) lacks — so a leaf's own auto-expanded body
    // can't be mistaken for a duplicate node.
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
    // The log pane keeps the tree's indentation: the command's line is a step of the run, two
    // spaces under its root, after the stamp and its one space.
    assert!(
        screen.contains("   $ echo PRE"),
        "the narrated step keeps its indentation in the log pane; screen:\n{screen}",
    );

    detach_and_drain(cold, daemon);
}

/// The dial-first client never prompts up front (ADR-0060 §6 amendment). A deterministic
/// refused port (`127.0.0.1:1`), with **no** password given and on a **PTY** — the two
/// conditions under which an eager prompt would run. A client that
/// prompted first would `eprint!("Password: ")` and block on a stdin that never answers
/// (the harness would SIGKILL and panic); this one dials first, the connect to
/// `127.0.0.1:1` is refused, and it exits 1 having asked for nothing — proof that no
/// secret is asked for before the daemon has said whether it wants one. No free
/// port, no daemon, no flake.
#[test]
fn top_tcp_to_a_refused_port_never_prompts() {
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

/// `Ctrl-R` cold reload over the wire (the explicit AC): a daemon runs a service `a`; the
/// client attaches, the on-disk config is rewritten to add a service `b`, and `Ctrl-R`
/// (raw byte `0x12` / DC2) is sent. The client's `Ctrl-R` → wire `reload` command →
/// daemon config reconcile **adds `b` as boot would**: `b` `autostart`s, so the reload
/// starts it once its verdict is broadcast, and the daemon-side barrier is the reload's own
/// log line for that `Start`. The reload result crosses the split: the client renders `b`'s
/// row **with its real trigger label** (`interval 2h`, distinct from `a`'s `1h` so it cannot
/// be `a`'s), proving the added service arrives with full metadata, not as a blank husk, and
/// its badge settles `Idle` beside `a`'s — while `b`'s `on_start`, which runs only when it is
/// armed, runs.
#[test]
fn top_ctrl_r_reloads_the_daemon_config() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "afkd"; import "svc:interval"
a :: service(interval) {
  every 1h

  on_start proc() {
    $ touch a.marker
  }
  on_run proc(run: afkd.Run) {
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
        tui.wait_until(BUDGET, |s| s.contains('a') && s.contains("Idle")),
        "the client never rendered service `a` as Idle; last screen:\n{}",
        tui.screen()
    );

    // Add service `b` (an autostart init-marker service) to the on-disk config, then reload.
    // `b`'s cadence is `2h` — distinct from `a`'s `1h` — so its trigger label is unique on
    // screen and its presence proves the added service's *real* label crossed the wire.
    write_tree(
        dir.path(),
        "",
        &[(
            "grp",
            r#"import "afkd"; import "svc:interval"
a :: service(interval) {
  every 1h

  on_start proc() {
    $ touch a.marker
  }
  on_run proc(run: afkd.Run) {
    $ true
  }
}

b :: service(interval) {
  every 2h

  on_start proc() {
    $ touch b.marker
  }
  on_run proc(run: afkd.Run) {
    $ true
  }
}
"#,
        )],
    );

    tui.send(b"\x12");
    // The daemon-side barrier: `headless_reload` logs the add on the reload thread as it
    // sends `b`'s `Start`, after the verdict that seeds `b` `starting` went out, so the arm's
    // own events land after that seed.
    assert!(
        wait_for_log_count(dir.path(), "added service `grp.b` (started)", 1),
        "Ctrl-R never reloaded the daemon (no started-add line in the log); last screen:\n{}",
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
    // Armed as boot arms it: `b` settles `Idle` beside a still-`Idle` `a`, and `b`'s
    // `on_start` — which only runs when armed — ran. Each badge is read off its own row,
    // keyed on the cadence only that service carries, so a third service in the fixture
    // could not satisfy this by accident.
    assert!(
        tui.wait_until(BUDGET, |s| {
            let row = |cadence: &str, badge: &str| {
                s.lines().any(|l| l.contains(cadence) && l.contains(badge))
            };
            row("2h", "Idle") && row("1h", "Idle")
        }),
        "the added `b` never rendered `Idle` beside a still-`Idle` `a`; last screen:\n{}",
        tui.screen()
    );
    assert!(
        wait_for(&dir.path().join("b.marker"), BUDGET),
        "the reload never armed its added `b`: `b`'s `on_start` never ran; last screen:\n{}",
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

/// The `grp` package of [`a_changed_busy_service_wears_the_stale_marker_until_its_run_ends`]:
/// `busy` touches `started.marker`, holds its run until `gate` exists, then touches `step`, so
/// a reload that changes `step` changes the recipe and nothing else.
fn gated_busy(step: &str) -> String {
    format!(
        r#"import "afkd"; import "svc:interval"
busy :: service(interval) {{
  every 100ms

  on_run proc(run: afkd.Run) {{
    r := sh("touch started.marker; while [ ! -f gate ]; do sleep 0.05; done")
    $ touch {step}
  }}
}}
"#
    )
}

/// A reload that changes a service mid-run lets the run finish, and `afkd top` says so: the
/// 🕸️ stale marker sits on `busy`'s row while its run holds, and goes once the gate opens and
/// the service re-arms on its new config. The marker is matched without its VS16, which the
/// terminal grid may keep apart.
#[test]
fn a_changed_busy_service_wears_the_stale_marker_until_its_run_ends() {
    let dir = dir_with_tree("", &[("grp", &gated_busy("old.marker"))]);
    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&dir.path().join("started.marker"), BUDGET),
        "`busy`'s run never started; log=\n{}",
        std::fs::read_to_string(daemon_log(dir.path())).unwrap_or_default()
    );
    let tui = spawn_captured(dir.path(), &["top"]);
    assert!(
        tui.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("grp.busy") && l.contains("Busy"))),
        "the client never rendered `busy` Busy; last screen:\n{}",
        tui.screen()
    );

    write_tree(dir.path(), "", &[("grp", &gated_busy("new.marker"))]);
    let reload = run_subcommand_args(dir.path(), &["reload"]);
    assert_eq!(
        reload.status.code(),
        Some(0),
        "the reload exits 0; stderr=\n{}",
        String::from_utf8_lossy(&reload.stderr)
    );
    assert!(
        tui.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("grp.busy") && l.contains('🕸'))),
        "the held run's row never wore the stale marker; last screen:\n{}",
        tui.screen()
    );

    // Released, the run ends on its old step, and the re-armed service runs its new one.
    std::fs::write(dir.path().join("gate"), "").expect("open the gate");
    assert!(
        wait_for(&dir.path().join("new.marker"), BUDGET),
        "`busy` never ran its new step; log=\n{}",
        std::fs::read_to_string(daemon_log(dir.path())).unwrap_or_default()
    );
    assert!(
        dir.path().join("old.marker").exists(),
        "the held run never finished its old step"
    );
    assert!(
        tui.wait_until(BUDGET, |s| !s.contains('🕸')),
        "the re-armed service still wears the stale marker; last screen:\n{}",
        tui.screen()
    );

    detach_and_drain(tui, daemon);
}

/// A single autostart `service(interval)` `every 1h` service — settles `Idle`, never runs — the
/// minimal config for the version-skew round-trip tests, which only read the header row.
fn one_service_config() -> tempfile::TempDir {
    dir_with_tree("", &[("grp", &hourly("svc"))])
}

/// End to end: a still-running `afkd top` must adopt the
/// **new** daemon's version after a reconnect, not keep showing the old one. Start a daemon at
/// `AFKD_DAEMON_VERSION=9.9.9`, confirm the header reads 9.9.9, drain it away (the client shows
/// the reconnecting overlay), then restart at `AFKD_DAEMON_VERSION=8.8.8` on the same HOME. On
/// re-attach the reseed re-stamps `model.version` from the fresh `Welcome`, so the header flips
/// to `afkd 8.8.8` — NOT still 9.9.9, and NOT the client's baked build. The three-way spread
/// (9.9.9 daemon, 8.8.8 daemon, C client) means no single version sticking can pass it.
///
/// The first leg is also the end-to-end skew proof: daemon and client come from the **same**
/// binary, so only the `AFKD_DAEMON_VERSION` override makes them differ, and the header must
/// then carry the `top {C}` skew segment beside the daemon's primary `afkd 9.9.9` token.
#[test]
fn top_adopts_the_new_daemon_version_after_a_reconnect() {
    let dir = one_service_config();

    let daemon1 = spawn_headless_with_env(dir.path(), &[], &[("AFKD_DAEMON_VERSION", "9.9.9")]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the first daemon never bound its control socket"
    );

    let tui = spawn_captured(dir.path(), &["top"]);
    let client = env!("CARGO_PKG_VERSION");
    assert!(
        tui.wait_until(BUDGET, |s| s
            .contains(&format!("afkd 9.9.9 · top {client} · "))),
        "the header never showed the first daemon's 9.9.9 as primary with the top {client} \
         skew segment; last screen:\n{}",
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

    // The overlay clears and the header adopts the *new* daemon's 8.8.8.
    assert!(
        tui.wait_until(BUDGET, |s| !s.to_lowercase().contains("reconnecting")
            && s.contains("afkd 8.8.8 · ")),
        "the header never flipped to the reconnected daemon's 8.8.8; last screen:\n{}",
        tui.screen()
    );

    detach_and_drain(tui, daemon2);
}

/// The shared teardown: the client `q` **detaches** (exit 0), and the daemon — a pure
/// observer's quit never touches it — still drains cleanly on SIGINT (exit 0).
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

/// The force-stop proof (ADR-0026): a service wedged in a `Stopping` it cannot leave — its
/// run blocked on a FIFO the stop can never drain — is force-abandoned by the `x` `x` `y`
/// gesture without the daemon dying. Also gates the **second `x`**: while the service is a
/// live `Busy` (running) the footer offers `x stop` and **no** force; only once it is wedged
/// `Stopping` does `x force-stop` appear.
///
/// …and the **reclaim**: because
/// `Force` SIGKILLs the wedge's process group, the abandoned thread joins within
/// milliseconds, so the poison lifts on its own — the card settles `Stopped` and un-poisoned
/// (the `[s]` hint back, the `✕` note gone) and `s` re-arms it, **with no daemon restart**.
/// The daemon-side half is read back off the real `daemon.log`: `abandoned` under its own
/// distinct verb, then `stopped`, then a second `armed`. The daemon stays up throughout (it
/// still drains cleanly at the end).
///
/// The wedge is a `$ cat wedge.fifo` blocked on the FIFO's open (no writer), so a
/// control `Stop` flips the token but the run never drains — an unbounded stop, which only
/// `Force` ends. `Force` SIGKILLs
/// `cat`'s process group, so at teardown a **non-blocking** write-open of the FIFO finds no
/// reader and fails `ENXIO` — proving the child died at force time (not that it leaked). With
/// `cat` dead the run already unblocked, so the daemon drains exit 0 (liveness).
#[test]
fn top_force_stops_a_wedged_service_and_reclaims_it_on_the_join() {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;

    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "afkd"; import "svc:manual"
wedged :: service(manual) {
  on_run proc(run: afkd.Run) {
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
        // SAFETY: `cpath` is a NUL-terminated `CString` that lives across the call, and
        // `mkfifo` only reads it.
        unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) },
        0,
        "mkfifo failed"
    );

    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    // The board boots flat with the cursor on the one service (ADR-0066 amendment), so the
    // per-service footer keys are live from frame one.
    let tui = attach_and_wait_for_board(dir.path());
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("wedged")
            && s.contains("Idle")
            && s.contains("run now")),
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
    // The second-`x` gate: a live (Busy/running) service offers `x stop`, never `x
    // force-stop` — force is only for a wedged `Stopping`.
    assert!(
        tui.wait_until(BUDGET, |s| footer_key_is_live(&tui, "x", "stop").is_some()
            && !s.contains("force-stop")),
        "a running service must offer x stop, not force; last screen:\n{}",
        tui.screen()
    );

    // First `x`: a wire `Stop`. The run ignores the flipped token (blocked on the FIFO), so
    // the service pins `Stopping` — the wedge. Now the footer advertises `x force-stop`.
    tui.send(b"x");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Stopping")
            && footer_key_is_live(&tui, "x", "force-stop").is_some()),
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
    // restart in between. The `manual` kind parks it `Idle` once `on_start` returns. The
    // client gates `s` on the same poison flag, so the re-arm also proves the poison lifted
    // on the client too (the model half, end to end).
    tui.send(b"s");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Idle")
            && !s.to_lowercase().contains("reconnecting")),
        "the reclaimed service never re-armed after `s`; last screen:\n{}",
        tui.screen()
    );

    // The daemon-side transcript, read back off the real `daemon.log`: the abandon under
    // its own distinct verb, then the reclaim's `stopped`, then a second `armed`. The
    // `armed` count is the write barrier the ordering read waits on.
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

/// Pinned end to end: a **daemon-side drain must reach the client**, and it
/// must survive a re-attach. A daemon runs one service whose run writes a sentinel then
/// **blocks** (`sleep 300`), so a single SIGTERM leaves the daemon
/// draining with in-flight work for the whole test window. Once the sentinel proves the run
/// is in flight, SIGTERM drains the daemon and
/// the first client attaches and reads `Quitting`. It detaches with `q` (the daemon,
/// still draining, is untouched), and a **second** client attaches and *still* reads
/// `Quitting`: this second attach's `Quitting` can come only from the snapshot seed (the
/// `Meta::Quitting` broadcast is transient and never replayed), which is exactly the state that
/// can drop out silently. A second SIGTERM forces the wedged run down so the daemon exits (130).
#[test]
fn top_reattach_mid_drain_still_reads_quitting() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "afkd"; import "svc:interval"
svc :: service(interval) {
  every 100ms

  on_run proc(run: afkd.Run) {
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

    // A single SIGTERM drains the daemon, and the drain must reach the wire as well.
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

    // Re-attach: the header STILL reads `Quitting` — seeded from the snapshot flag, since the
    // broadcast that flipped the first client is long gone.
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

/// The **second `x`** — the force-stop gesture — must be reachable
/// from a client that attached *after* the `r` that wedged the service. It is the compound of
/// two halves: the restart announces its drain (so the reconnect reads
/// `Stopping` rather than `Busy`), and the `Stopping` card is what the force gate is keyed on
/// (`top.rs`'s `Control::StopSelected` force arm). A reconnect that read `Busy` would send a
/// plain `Stop` on `x` — which the supervisor takes as *cancel the pending re-arm* — and a
/// wedged restart could not be abandoned from a fresh client at all.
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
            r#"import "afkd"; import "svc:manual"
wedged :: service(manual) {
  on_run proc(run: afkd.Run) {
    $ cat wedge.fifo
  }
}
"#,
        )],
    );
    let fifo = dir.path().join("wedge.fifo");
    let cpath = std::ffi::CString::new(fifo.as_os_str().as_bytes()).expect("fifo path");
    assert_eq!(
        // SAFETY: `cpath` is a NUL-terminated `CString` that lives across the call, and
        // `mkfifo` only reads it.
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
            && footer_key_is_live(&second, "x", "force-stop").is_some()),
        "a re-attach mid-restart never offered force-stop on a Stopping row; last screen:\n{}",
        second.screen()
    );
    assert_eq!(
        footer_key_is_live(&second, "x", "force-stop"),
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
/// `rearm` emits `service_paused(false)` *before* it spawns the thread, so a fold that
/// mapped `paused == false` to `armed`/`idle` would report a service eight seconds into a
/// blocking `on_start` as parked-armed on every surface. `on_start` here blocks on a
/// `RELEASE` sentinel and then reads a `FAIL` one,
/// so the window is held open by hand and both settles — `Idle` on success, `Crashed` on an
/// init fault — are driven on the same fixture.
///
/// It carries a **surface-parity** claim too. `paused == false` is one datum folded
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
            r#"import "afkd"; import "svc:interval"
svc :: service(interval) {
  every 1h

  autostart false

  on_start proc() {
    $ until [ -f RELEASE ]; do sleep 0.05; done
    $ test ! -f FAIL
  }
  on_run proc(run: afkd.Run) {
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

    // A client attaching mid-`on_start` paints from the snapshot's coarse state, which
    // reads `starting`, not `armed`, so the row is not `● Idle`.
    let second = attach_and_wait_for_board(dir.path());
    assert!(
        second.wait_until(BUDGET, |s| s
            .lines()
            .any(|l| l.contains("svc") && l.contains("Starting"))),
        "a re-attach mid-init never rendered Starting (the reported bug); last screen:\n{}",
        second.screen()
    );

    // The second surface over the same live window: `afkd status` reads the status file, whose
    // own `paused(false)` fold must not say `idle`. Both operator surfaces must agree.
    let starting = status_line_containing(dir.path(), "svc", "starting");
    assert!(
        starting.contains("starting"),
        "`afkd status` must report a mid-init service as starting: {starting:?}"
    );

    // `x` is **live** on a `Starting` card — read off the hue, since the cell is printed
    // whatever its weight. A service still running its `on_start` holds a live `StopToken`,
    // so the key genuinely acts.
    assert_eq!(
        footer_key_is_live(&second, "x", "stop"),
        Some(true),
        "`x stop` must be live on a Starting card; last screen:\n{}",
        second.screen()
    );

    // The daemon half: pressing `x` mid-`on_start` really moves the service — the supervisor's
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

/// The shared-lane fixture of the `ops.heavy` test below, package main's half: `b` joins
/// the lane qualified at a level of its own, `queue ops.heavy(priority=High)`, and `loner`
/// joins no lane.
const QUEUE_MAIN: &str = r#"import "afkd"; import "svc:interval"
b :: service(interval) {
  every 1h

  queue ops.heavy(priority=High)

  on_run proc(run: afkd.Run) {
    $ true
  }
}

loner :: service(interval) {
  every 1h

  on_run proc(run: afkd.Run) {
    $ true
  }
}
"#;

/// …and package `ops`'s half: the `heavy` lane, joined by `a` with the bare in-package
/// spelling `queue heavy` at the default level.
const QUEUE_OPS: &str = r#"import "afkd"; import "svc:interval"
heavy :: queue

a :: service(interval) {
  every 1h

  queue heavy

  on_run proc(run: afkd.Run) {
    $ true
  }
}
"#;

/// A queue lane's row leads with the one-cell `≡` at every colour depth: a live `afkd top`
/// over the `ops.heavy` fixture, attached at 16 colours, under `NO_COLOR` and on a 24-bit
/// terminal, draws the lane as `≡`, one space and the lane's name two cells in, and the
/// section's text is the same on all three screens. One daemon serves every client: nothing
/// runs, so nothing on the section moves between them.
#[test]
fn top_leads_a_queue_lane_with_its_text_glyph_at_every_depth() {
    let dir = dir_with_tree(QUEUE_MAIN, &[("ops", QUEUE_OPS)]);
    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let mut sections: Vec<Vec<String>> = Vec::new();
    for env in [
        vec![("NO_COLOR", "")],
        vec![("NO_COLOR", "1")],
        vec![("COLORTERM", "truecolor"), ("NO_COLOR", "")],
    ] {
        let tui = spawn_captured_with_env(dir.path(), &["top"], &env);
        assert!(
            tui.wait_until(BUDGET, |s| s.lines().any(|l| l.contains("ops.heavy"))),
            "the lane row never rendered under {env:?}; last screen:\n{}",
            tui.screen()
        );
        // A row's text as painted, one character per cell, a blank cell read as a space.
        let text = |row: u16| -> String {
            tui.row_cells(row)
                .iter()
                .map(|(c, _)| if c.is_empty() { " " } else { c.as_str() })
                .collect()
        };
        let header = (0..40u16)
            .find(|&r| text(r).trim_start().starts_with("Queue "))
            .unwrap_or_else(|| panic!("the section's header under {env:?}:\n{}", tui.screen()));
        let lane = header + 1;
        let cells = tui.row_cells(lane);
        let at = cells
            .iter()
            .position(|(c, _)| !c.trim().is_empty())
            .expect("the lane row draws its cells");
        assert_eq!(
            (
                cells[at].0.as_str(),
                cells[at + 1].0.trim(),
                cells[at + 2].0.as_str()
            ),
            ("≡", "", "o"),
            "the lane leads with `≡`, one space and its name under {env:?}; last screen:\n{}",
            tui.screen()
        );
        assert!(
            text(lane).trim_start().starts_with("≡ ops.heavy "),
            "the lane row under {env:?}: {:?}",
            text(lane)
        );
        sections.push(vec![
            text(header).trim_end().to_owned(),
            text(lane).trim_end().to_owned(),
        ]);
        tui.send(b"q");
        assert_eq!(
            tui.wait_exit(BUDGET).status.code(),
            Some(0),
            "the client detaches with exit 0"
        );
    }
    assert!(
        sections.windows(2).all(|pair| pair[0] == pair[1]),
        "the section's text moved with the colour depth: {sections:#?}"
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

/// A queue lane no run holds is drawn dim, as a stopped service's row is, and lights up while a
/// run holds it: a live `afkd top` at 16 colours reads the `heavy` lane's name in the dark-gray
/// hue with the dim weight while the lane is free, in the default hue at full weight while the
/// one `holder` run keeps it, and dim again once that run ends.
#[test]
fn top_dims_a_queue_lane_no_run_holds_and_lights_it_while_one_does() {
    let dir = dir_with_config("\n");
    std::fs::write(
        daemon_afk(dir.path()),
        r#"import "afkd"; import "svc:interval"

heavy :: queue

holder :: service(interval) {
  every 1h

  queue heavy

  on_run proc(run: afkd.Run) {
    $ sleep 10
  }
}
"#,
    )
    .expect("write the one-lane config");
    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );

    let tui = spawn_captured_sized(
        dir.path(),
        &["top"],
        &[
            ("TERM", "xterm-256color"),
            ("TERM_PROGRAM", ""),
            ("WT_SESSION", ""),
            ("COLORTERM", ""),
            ("NO_COLOR", ""),
        ],
        100,
        40,
    );
    // The lane row's text, one character per cell, and its five `heavy` cells two after the
    // `≡`: each cell's hue and whether it is dim. `None` until the row is painted.
    let lane = || -> Option<(String, Vec<vt100::Color>, Vec<bool>)> {
        let row = (0..40u16).find(|&r| {
            let text: String = tui.row_cells(r).iter().map(|(c, _)| c.as_str()).collect();
            text.trim_start().starts_with("≡ heavy")
        })?;
        let cells = tui.row_cells(row);
        let weights = tui.row_weights(row);
        let at = cells.iter().position(|(c, _)| c == "≡")? + 2;
        let text = cells.iter().map(|(c, _)| c.as_str()).collect();
        Some((
            text,
            cells[at..at + 5].iter().map(|(_, hue)| *hue).collect(),
            weights[at..at + 5].iter().map(|(_, dim)| *dim).collect(),
        ))
    };
    // The one run takes ten seconds, so the wait for its end is longer than [`BUDGET`].
    let run_end = BUDGET + Duration::from_secs(10);
    let looks = |hue: vt100::Color, dim: bool| {
        move |lane: &Option<(String, Vec<vt100::Color>, Vec<bool>)>| {
            lane.as_ref().is_some_and(|(_, hues, dims)| {
                hues.iter().all(|h| *h == hue) && dims.iter().all(|d| *d == dim)
            })
        }
    };

    let dimmed = looks(vt100::Color::Idx(8), true);
    assert!(
        tui.wait_until(BUDGET, |_| dimmed(&lane())),
        "the free lane never read dark gray and dim; lane {:?}; last screen:\n{}",
        lane(),
        tui.screen()
    );

    // The boot cursor is on `holder`, the only service: force its run, which takes the lane.
    tui.send(b"t");
    let lit = looks(vt100::Color::Default, false);
    assert!(
        tui.wait_until(BUDGET, |_| lane()
            .is_some_and(|l| l.0.contains('◆') && lit(&Some(l)))),
        "the held lane never lit up with its ◆; lane {:?}; last screen:\n{}",
        lane(),
        tui.screen()
    );

    assert!(
        tui.wait_until(run_end, |_| dimmed(&lane())),
        "the lane never dimmed again once the run ended; lane {:?}; last screen:\n{}",
        lane(),
        tui.screen()
    );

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
        "the daemon drains cleanly (exit 0); stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// **Widening and narrowing a queue lane from `afkd top`**, on a real PTY against a real
/// daemon — end to end, on the one surface a unit test cannot reach.
///
/// The lever exists because the alternative at 2am is editing the config file and reloading:
/// a permanent write for a temporary decision, which marks the changed service stale
/// (ADR-0028) and is unavailable to anyone attached to a daemon whose config they do not own.
/// So `+`/`-` move the **live** lane, in the daemon's memory only.
///
/// Four claims, each observed on the painted screen:
///
/// 1. the info view's `Queue` row names the lane's capacity beside the level it already
///    named, and it is the *live* number — it moves when the key is pressed;
/// 2. the capacity is the **lane's**, not the card's: pressing `+` on one member and then
///    on a *different* member of the same lane counts 1 → 2 → 3, and either member's info page
///    reads the same value;
/// 3. `-` at capacity 1 **pauses** the lane: the client owns no bound, so it writes `0`,
///    and the daemon, which sets no floor, answers `0`. The daemon answers with the
///    effective capacity, so the client never guesses at a bound;
/// 4. a selection that names no lane sends nothing, and the footer says why.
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

    // (1) The declared capacity, read off the live registry through the attach snapshot. The
    // board boots flat in config order — packages by name, so main's `b` and `loner` sit above
    // `ops.a` — with the cursor on `b`.
    tui.send(b"i");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("afkd › b")
            && s.contains("ops.heavy (High) · capacity 1")),
        "the info view never named the lane's capacity beside its level; last screen:\n{}",
        tui.screen()
    );
    tui.send(b"i");
    assert!(
        tui.wait_until(BUDGET, |s| !s.contains("afkd › b")),
        "the info view never toggled back to the list; last screen:\n{}",
        tui.screen()
    );

    // (2) `+` on `b` — the daemon answers with the effective capacity and every client
    // flashes it, so the footer states the lane and the number it now holds.
    tui.send(b"+");
    assert!(
        tui.wait_until(BUDGET, |s| s
            .contains("Queue ops.heavy · capacity set to 2")),
        "`+` never flashed the lane's new capacity; last screen:\n{}",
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
            .contains("Queue ops.heavy · capacity set to 3")),
        "`+` on the second member never counted on from the first's change; last screen:\n{}",
        tui.screen()
    );
    // Whichever member is asked, the info page reads the one lane's capacity.
    tui.send(b"i");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("afkd › ops.a")
            && s.contains("ops.heavy (Normal) · capacity 3")),
        "the second member's info page never showed the shared lane's capacity; last screen:\n{}",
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
    // sends `0` and the daemon, which does not clamp it away, answers `0`.
    for want in [2u32, 1] {
        tui.send(b"-");
        assert!(
            tui.wait_until(BUDGET, |s| s
                .contains(&format!("Queue ops.heavy · capacity set to {want}"))),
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

    // (4) The lane-less service: the selection withholds both keys, and pressing either
    // sends nothing; the footer says why instead.
    tui.send(b"k");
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
    // it paused at. A `0` is a capacity the info view renders like any other — the suffix is
    // dropped only when the daemon reports **no** capacity at all.
    tui.send(b"k");
    tui.send(b"i");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("afkd › b")
            && s.contains("ops.heavy (High) · capacity 0")),
        "the gated keys moved the lane after all; last screen:\n{}",
        tui.screen()
    );

    detach_and_drain(tui, daemon);
}
