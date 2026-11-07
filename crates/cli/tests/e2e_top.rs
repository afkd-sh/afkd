//! End-to-end **`afkd top` client** tests (ADR-0060 §1/§3/§7): a headless daemon on one
//! side, a frame-capturing PTY client on the other.
//!
//! The suite's rule: a case lives here only when its behaviour exists **between two real
//! processes** — the daemon and client agreeing on a socket under real env, the binary's
//! `top.afkd` wiring, real signals, a real FIFO or process-group kill, or real disk under
//! the daemon. Whatever a fixture-fed model, a `TestBackend` or an in-process host can show
//! is pinned in `crates/app` (`top.rs`, `host.rs`, `backfill.rs`) and `crates/tui` instead.
//! The dashboard is seeded and driven **entirely over the wire**: the client attaches to the
//! daemon's control socket, seeds its model from the attach snapshot, folds the event
//! stream, and sends the operator-subset controls back. The client is a pure observer — the
//! client detaching (`q`) must never wind the daemon down.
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

use common::*;

mod common;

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

/// Whether the footer cell whose text begins `needle` (`"t run now"`, `"s start"`) is
/// painted **live** — its key glyph carrying the same hue as a key that is live in this very
/// frame by construction, the `?` of `? help`. A state-gated key the selection cannot take
/// stays in the footer, printed muted, so a `contains` check would pass
/// vacuously and only the *weight* still carries the claim.
///
/// Comparing against a live reference rather than naming a `vt100::Color` constant survives
/// whatever palette index ratatui's `DarkGray` lands on, and it fails loudly if the whitening
/// itself regresses.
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
    std::fs::write(xdg_config.path().join("afkd").join("daemon.afkd"), &config)
        .expect("seed the xdg config");
    let flat = tempfile::TempDir::new().expect("afkd home");
    std::fs::write(flat.path().join("daemon.afkd"), &config).expect("seed the flat config");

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
            r#"import "afkd"; import "service:interval"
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

/// End-to-end: a `keys { }` rebind in the client's own `top.afkd`
/// **actually drives dispatch**. The file binds `overview.service_stop` to `[ "d" ]` (moving it
/// off the stock `x`); the client reads that block into its `Keymap` at boot
/// ([`Shell::enter`]) and `translate_key` resolves the pressed key through it. So pressing
/// `d` — a key that does *nothing* under the default keymap — stops the service over the
/// wire, and the row settles `Stopped`. This is the whole chain observed on a real
/// PTY client: config → lowered keymap → `chord_of` → `action_for(overview, d)` →
/// `StopSelected` → wire `Stop`. (The stock-key-is-dead and unbound-inert halves are unit-proven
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

/// The palette depth switch end-to-end (ADR-0060 §7): `color truecolor` in the
/// **client's own** `top.afkd` makes a live `afkd top` paint the `▶ Busy` state cell in
/// the night look's accent blue `#7aa2f7` instead of the terminal-defined ANSI cyan, and
/// mark the running row with the one-cell `◆` text mark in that blue instead of the 🔷 emoji.
///
/// A catchable Busy window: a `service(manual)` with a slow `on_run` (`sleep 4`), forced to run
/// with `t`.
/// The hue is read off the **vt100 grid** at the badge glyph's own column (never a byte index —
/// the `▶` is multi-byte), so this is the real SGR the client emitted, not a `TestBackend`
/// value. The absence sweep on the other side is what makes it a *move*: no cell on the frame
/// carries ANSI cyan, so the accent is out of the 16-colour palette rather than a second
/// spelling of it.
///
/// The same run proves two more halves of the switch at no extra cost. The **daemon** never
/// reads `top.afkd` (lang-v2 §17.2), so it drains cleanly at exit 0 whatever depth the client
/// paints at. And the client's selection bar is found by
/// `selection_bar_rows` before any key is sent, which at this depth is the 24-bit `#232a45`
/// bar: the helper really is palette-independent, not quietly pinned to `Indexed(24)`.
#[test]
fn top_paints_busy_in_the_brand_blue_under_truecolor() {
    /// The TUI's accent at 24-bit depth: the night look's `#7aa2f7`.
    const ACCENT: vt100::Color = vt100::Color::Rgb(0x7a, 0xa2, 0xf7);
    /// ANSI cyan (SGR 36), the accent at the 16-colour depth, which must appear nowhere here.
    const ANSI_CYAN: vt100::Color = vt100::Color::Idx(6);

    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            "import \"afkd\"; import \"service:manual\"\nsvc :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    $ sleep 4\n  }\n}\n",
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
    // badge, so a wide glyph left of it cannot slew a byte index.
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
        ACCENT,
        "the `▶ Busy` state cell paints the accent blue under `color truecolor`; \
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
        ACCENT,
        "the badge label carries the accent too"
    );
    // The row leads with its executing mark, the one-cell text diamond in the same blue,
    // and draws no emoji diamond.
    let (mark, mark_fg) = cells
        .iter()
        .find(|(c, _)| !c.trim().is_empty())
        .expect("the busy row draws its cells");
    assert_eq!(
        (mark.as_str(), *mark_fg),
        ("◆", ACCENT),
        "the busy row's first cell is the executing `◆` in the accent; last screen:\n{}",
        tui.screen()
    );
    assert!(
        !cells.iter().any(|(c, _)| c.contains('🔷')),
        "the busy row draws no 🔷 under `color truecolor`; last screen:\n{}",
        tui.screen()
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

/// The host-load chips at 24-bit, between the real client and daemon: the client reads its
/// terminal off its own environment, so under kitty's `TERM` every lane sits between the
/// two Powerline caps in the chip colour, the cpu bars in their blue, and under a plain
/// `TERM` the same strip draws square ends instead, never a glyph that terminal may lack. The
/// shape is asserted, never the values: the readings are this host's.
#[test]
fn top_draws_the_load_graphs_on_chips_under_truecolor() {
    /// The chip colour, `#1f2335`, which a round cap is drawn in.
    const CHIP: vt100::Color = vt100::Color::Rgb(0x1f, 0x23, 0x35);
    /// The cpu lane's blue, `#7dcfff`.
    const CPU: vt100::Color = vt100::Color::Rgb(0x7d, 0xcf, 0xff);
    const LEFT: &str = "\u{E0B6}";
    const RIGHT: &str = "\u{E0B4}";

    let dir = dir_with_tree("", &[("grp", &hourly("svc"))]);
    write_sibling(dir.path(), "top.afkd", "color truecolor\n");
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

/// The fallback half of the switch, end-to-end: a **bad** `color` value is a stamped
/// `<file>:<line>:<col>: error: …` line on plain stderr — emitted *before* the alternate screen
/// swallows it — and the session runs on at the default 16-colour depth rather than refusing to
/// start over a colour. `top`'s config read is best-effort by design, and this is what that means
/// in practice.
#[test]
fn top_reports_a_bad_color_value_and_runs_on_in_ansi() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            "import \"afkd\"; import \"service:manual\"\nsvc :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    $ sleep 4\n  }\n}\n",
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
/// blink. The row must read `▷ Queued` with the small 🔹 and a blanked `Next Run` behind a
/// keyless holder, `afkd status` must name the lane (`queued … [queue heavy]`), then — once
/// the lane frees — `◎ Checking` with a dwell that visibly advances, and finally a plain
/// `● Idle` with a **live** `Next Run`, the reappearing countdown being the only announcement
/// the close gets. The transcript is read at teardown for its one `queued` line.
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
            r#"import "afkd"; import "service:interval"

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
/// `$ false`, so the run fails and the default `keep_runs`, `on_fail`, keeps it for the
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
                "import \"afkd\"; import \"service:manual\"\n{grp_extra}\nbusy :: service(manual) {{\n  on_run proc(run: afkd.Run) {{\n{run_body}  }}\n}}\n"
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
    // `echo PRE''MARK` already opened AND closed (the run body is sequential). A run that
    // keeps no dir of its own writes them under the live base until it ends, under its
    // `pkg.name` identity (lang-v2 §3.6).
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

/// A client home holding **only** a `top.afkd` with `password "s3cret"` — no services, no runs.
/// Two properties the TCP test below rests on: the password comes from config rather than the
/// no-echo TTY prompt (a `Challenge` would otherwise park the client), and the client's own
/// `<state dir>/runs` and `TMPDIR` are **empty**, so any run-tree node it renders can only have
/// come from the daemon over the wire.
fn tcp_client_home() -> tempfile::TempDir {
    let home = tempfile::TempDir::new().expect("tempdir");
    write_sibling(home.path(), "top.afkd", "password \"s3cret\"\n");
    home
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

    // A second client attaching mid-run is served the run's nodes off the daemon's live base:
    // its own home and `TMPDIR` hold nothing.
    let mid_home = tcp_client_home();
    let mid = spawn_captured(mid_home.path(), &[&format!("@127.0.0.1:{port}"), "top"]);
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
    assert_eq!(
        mid.wait_exit(BUDGET).status.code(),
        Some(0),
        "the mid-run client detaches with exit 0"
    );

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
    let kept = std::fs::read_dir(runs_root(dir.path()).join("grp.busy"))
        .map(Iterator::count)
        .unwrap_or_default();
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

    detach_and_drain(remote, daemon2);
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

/// The dial-first client never prompts up front (ADR-0060 §6 amendment). A deterministic
/// refused port (`127.0.0.1:1`), with **no** `password` stored in a `top.afkd` and on a
/// **PTY** — the two conditions under which an eager prompt would run. A client that
/// prompted first would `eprint!("Password: ")` and block on a stdin that never answers
/// (the harness would SIGKILL and panic); this one dials first, the connect to
/// `127.0.0.1:1` is refused, and it exits 1 having asked for nothing — proof that no
/// secret is asked for before the daemon has said whether it wants one. No free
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

/// `Ctrl-R` cold reload over the wire (the explicit AC): a daemon runs a service `a`; the
/// client attaches, the on-disk config is rewritten to add a service `b`, and `Ctrl-R`
/// (raw byte `0x12` / DC2) is sent. The client's `Ctrl-R` → wire `reload` command →
/// daemon config reconcile **inserts `b` parked** — a hot reload never arms, whatever the
/// added service's `autostart` — so the deterministic daemon-side observable is the reload's
/// own log line, not a marker. The reload result crosses the split: the client renders `b`'s
/// row **with its real trigger label** (`interval 2h`, distinct from `a`'s `1h` so it cannot
/// be `a`'s), proving the added service arrives with full metadata, not as a blank husk, and its
/// badge reads `Stopped` from the reload itself rather than after a heartbeat — while `b`'s
/// `on_start` (which only runs when armed) never runs.
#[test]
fn top_ctrl_r_reloads_the_daemon_config() {
    let dir = dir_with_tree(
        "",
        &[(
            "grp",
            r#"import "afkd"; import "service:interval"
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
            r#"import "afkd"; import "service:interval"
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
            r#"import "afkd"; import "service:manual"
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
            r#"import "afkd"; import "service:interval"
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
            r#"import "afkd"; import "service:manual"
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
            r#"import "afkd"; import "service:interval"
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
/// the lane qualified as `queue ops.heavy` at `priority high`, and `loner` joins no lane.
const QUEUE_MAIN: &str = r#"import "afkd"; import "service:interval"
b :: service(interval) {
  every 1h

  queue    ops.heavy
  priority high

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
const QUEUE_OPS: &str = r#"import "afkd"; import "service:interval"
heavy :: queue

a :: service(interval) {
  every 1h

  queue heavy

  on_run proc(run: afkd.Run) {
    $ true
  }
}
"#;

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

    // (1) The declared capacity, read off the live registry through the attach snapshot. The
    // board boots flat in config order — packages by name, so main's `b` and `loner` sit above
    // `ops.a` — with the cursor on `b`.
    tui.send(b"i");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("afkd › b")
            && s.contains("ops.heavy (high) · capacity 1")),
        "the info view never named the lane's capacity beside its level; last screen:\n{}",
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
            && s.contains("ops.heavy (normal) · capacity 3")),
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
    // it paused at. A `0` is a capacity the info view renders like any other — the suffix is
    // dropped only when the daemon reports **no** capacity at all.
    tui.send(b"k");
    tui.send(b"i");
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("afkd › b")
            && s.contains("ops.heavy (high) · capacity 0")),
        "the gated keys moved the lane after all; last screen:\n{}",
        tui.screen()
    );

    detach_and_drain(tui, daemon);
}
