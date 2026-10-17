//! End-to-end tests of the **headless** run path (a bare `afkd`, no `-i`): the
//! server/daemon surface restored alongside the interactive dashboard.
//!
//! Most configs use the sentinel-guard idiom documented in `common`, so assertions are invariant to
//! how many times a trigger runs before the signal lands. The reload tests additionally use a
//! **counting** service ([`counting_service`]), whose ever-growing file makes a service's
//! *liveness* observable — what an orphan's "still the one live instance" needs, and what turns
//! "the parked add never ran" from a sleep into a barrier ([`wait_for_further_runs`]).

mod common;

use std::os::unix::fs::PermissionsExt;
use std::sync::Mutex;
use std::time::Duration;

use common::*;

/// `body` as a whole entry file of `package main`, importing each of `imports` first — the shape
/// every entry file below takes — and the std packages `body` uses, on its first line.
fn main_package(imports: &[&str], body: &str) -> String {
    let imports: String = imports
        .iter()
        .map(|import| format!("import \"{import}\"\n"))
        .collect();
    let gap = if imports.is_empty() { "" } else { "\n" };
    format!("{}\n\n{imports}{gap}{body}", std_imports(body))
}

/// A guarded interval service named `name` that touches `<name>.marker` exactly once.
fn guarded_service(name: &str) -> String {
    format!(
        r#"{name} :: service(interval) {{
  every 100ms

  on_run(run: core.Run) {{
    if sh("test ! -f {name}.marker").ok {{
      $ touch {name}.marker
    }}
  }}
}}
"#
    )
}

/// A counting interval service: every run appends a line to `<file>`. Unlike the guarded
/// marker services above it makes the daemon's *liveness* observable — the file keeps
/// growing — which is what the reload tests need for a clock, and what a renamed service's
/// orphan needs so "it is still the one live instance" can be seen after the reload. `file`
/// is separate from `name` so a service in a package still counts into a plain filename.
fn counting_service(name: &str, file: &str) -> String {
    format!(
        r#"{name} :: service(interval) {{
  every 100ms

  on_run(run: core.Run) {{
    $ echo ran >> {file}
  }}
}}
"#
    )
}

/// Rewrite the entry file of the daemon rooted at `dir` with `body`, the edit a reload test
/// makes before it signals.
fn rewrite_config(dir: &std::path::Path, body: &str) {
    std::fs::write(daemon_afkd(dir), body).expect("rewrite daemon.afkd");
}

/// The number of runs a counting service has recorded in `path` so far.
fn run_count(path: &std::path::Path) -> usize {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .count()
}

/// Wait until the counting service writing `path` has completed `runs` further runs past
/// `baseline`, returning whether it did inside the budget.
///
/// This is what makes the "the parked add never ran" assertions below more than a sleep:
/// the parked-add log line lands at the same instant an unfixed daemon dispatches the
/// `Start`, so reading a marker right after it is a coin flip. Advancing a *live* 100ms
/// service by several runs is a positive, daemon-driven measure that the arm-and-run
/// window has been and gone — an added service armed at the reload runs on the same
/// cadence, so it would have run `runs` times over.
fn wait_for_further_runs(path: &std::path::Path, baseline: usize, runs: usize) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if run_count(path) >= baseline + runs {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The daemon-side barrier every reload-add assertion below hangs off: poll the daemon's
/// own transcript (ADR-0065, `<state dir>/daemon.log`) until it records that `name` was
/// added, returning whether it landed inside the budget.
///
/// It has to be this line and not a marker file: the whole point of these tests is that
/// the add *never* runs. `headless_reload` writes it on the reload thread at the very
/// point an unfixed daemon would have sent the `Start`, so it pins "the reload has fully
/// applied" — and [`wait_for_further_runs`] then pins "long enough for an armed service to
/// have run", which is the half that makes the negative assertions bite.
fn wait_for_parked_add(dir: &std::path::Path, name: &str) -> bool {
    wait_for_daemon_log(dir, &format!("added service `{name}` (parked"), 1)
}

/// Poll the daemon's **own** transcript (ADR-0065, `<state dir>/daemon.log`) until `needle`
/// has been recorded at least `count` times, returning whether it was inside the budget — a
/// daemon-side barrier for the edges that leave no marker file (a staged reload, a re-arm).
fn wait_for_daemon_log(dir: &std::path::Path, needle: &str, count: usize) -> bool {
    let log = daemon_log(dir);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if std::fs::read_to_string(&log)
            .unwrap_or_default()
            .matches(needle)
            .count()
            >= count
        {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Run `afkd status` against the daemon rooted at `dir` and return its stdout.
fn status_output(dir: &std::path::Path) -> String {
    let mut cmd = std::process::Command::new(bin_path());
    let out = clear_layout_env(&mut cmd)
        .env("HOME", dir)
        .arg("status")
        .output()
        .expect("run afkd status");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Poll `<state dir>/daemon.log` until `needle` appears, with a caller-chosen budget —
/// [`wait_for_daemon_log`]'s 10 s is too tight for a pool growing at one mint per tick.
fn wait_for_daemon_log_until(dir: &std::path::Path, needle: &str, budget: Duration) -> bool {
    let log = daemon_log(dir);
    let deadline = std::time::Instant::now() + budget;
    loop {
        if std::fs::read_to_string(&log)
            .unwrap_or_default()
            .contains(needle)
        {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn an_instances_auto_pool_grows_a_real_copy_and_stops_at_the_ceiling() {
    // ADR-0047's `auto` amendment, against the real binary: a service whose every run is
    // occupied for seconds leaves the pool with no idle copy, so afkd mints one — a whole
    // service, armed, running its own `on_start` under its own `AFKD_INSTANCE`, listed by
    // `afkd status` and narrated in the daemon transcript. The pool then grows only to the
    // `MAX_INSTANCES = 10` ceiling, base included: `bosse.10` is never minted, however
    // long every copy stays busy. A final SIGINT drains the whole pool cleanly (exit 0).
    //
    // The 3 s run is what makes "no copy is idle" a fact rather than a race: the trigger
    // comes due every 100 ms, so each copy is occupied ~97% of the time and the controller's
    // one-second tick reliably finds the pool full.
    let dir = dir_with_config(&main_package(
        &[],
        r#"import "core"; import "core:interval"
bosse :: service(interval) {
  instances auto
  every 100ms

  on_start() {
    $ touch init-$AFKD_INSTANCE.marker
  }

  on_run(run: core.Run) {
    $ sleep 3
  }
}
"#,
    ));
    let child = spawn_headless(dir.path(), &[]);

    // The first mint: narrated with its reason, armed (its own `on_start` ran under its own
    // instance index), and listed by `afkd status` — a real service, not a bookkeeping row.
    let spawned = wait_for_daemon_log(dir.path(), "service bosse.1: spawned", 1);
    let inited = wait_for(&dir.path().join("init-1.marker"), Duration::from_secs(15));
    let listed = {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if status_lists(&status_output(dir.path()), "bosse.1") {
                break true;
            }
            if std::time::Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    };

    // The ceiling, observed rather than asserted from the constant: wait for the last
    // legal copy, then give the controller several more ticks and prove the illegal one
    // never came.
    let filled = wait_for_daemon_log_until(
        dir.path(),
        "service bosse.9: spawned",
        Duration::from_secs(60),
    );
    std::thread::sleep(Duration::from_secs(3));
    let log = std::fs::read_to_string(daemon_log(dir.path())).unwrap_or_default();
    let overflowed = log.contains("bosse.10");

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(30));
    assert!(
        spawned,
        "a busy pool must mint a copy; daemon.log=\n{log}\nstderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        inited,
        "the minted copy must arm and run its own on_start with AFKD_INSTANCE=1; \
         daemon.log=\n{log}"
    );
    assert!(listed, "`afkd status` must list the grown copy");
    assert!(
        filled,
        "the pool must grow to the ceiling; daemon.log=\n{log}"
    );
    assert!(
        !overflowed,
        "the pool must stop at 10 copies, base included; daemon.log=\n{log}"
    );
    assert!(
        out.status.success(),
        "SIGINT must drain the whole pool cleanly; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn an_auto_pool_of_pollers_ramps_at_init_speed_not_at_the_poll_interval() {
    // A poller checks the moment it arms, end-to-end through the real binary: an
    // `instances auto` pool of plugin pollers against a never-empty inbox, configured with a
    // `poll_interval` of **five minutes** — far longer than the whole test. Nobody presses
    // `[t]`, so every claim the pool makes is one a freshly armed copy made on its own.
    //
    // That interval is what makes this decisive rather than incidental. Before the arm-time
    // check, the base copy would sit out its first interval, never go busy, and the pool
    // would mint **nothing** at all inside any budget worth having: the ramp was bounded by
    // `poll_interval`. Now each copy claims within its arm time, so the pool fills at the
    // controller's own one-second tick and copies 1..3 land in seconds.
    //
    // The 8 s run keeps every copy occupied across several controller ticks, so "no copy is
    // idle" is a fact and not a race. The inbox never drains, so every copy claims the same
    // item under a key of its own — what "a backlog that never empties" has to mean here,
    // and the pool's decision only reads busy-vs-idle.
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = dir_with_config("placeholder");
    plant_poller_plugin(dir.path(), Duration::ZERO);
    let inbox = dir.path().join("inbox");
    std::fs::create_dir_all(&inbox).expect("mk the inbox");
    std::fs::write(inbox.join("ENG-417.md"), "Ship the release notes.\n").expect("an item");
    rewrite_config(
        dir.path(),
        &main_package(
            &["@local/inbox"],
            &format!(
                r#"import "core"
bosse :: service(inbox) {{
  instances     auto
  work_dir      "{root}"
  dir           "{inbox}"
  poll_interval 5m

  on_run(run: core.Run, item: inbox.Item) {{
    $ sleep 8
  }}
}}
"#,
                root = dir.path().display(),
                inbox = inbox.display(),
            ),
        ),
    );
    let child = spawn_headless(dir.path(), &[]);

    // The ramp: three copies minted while the `poll_interval` has barely started ticking.
    let ramped = wait_for_daemon_log_until(
        dir.path(),
        "service bosse.3: spawned",
        Duration::from_secs(30),
    );
    // Read while the daemon is still up, so the drain's own `stopping`/`stopped` edges are
    // not in it: the per-mint narration must be exactly the spawn and the arm.
    let live_log = std::fs::read_to_string(daemon_log(dir.path())).unwrap_or_default();

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(30));

    assert!(
        ramped,
        "a pool of pollers must ramp at init speed, not at one copy per poll interval; \
         daemon.log=\n{live_log}\nstderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // A mint's transcript is unchanged: one `spawned` line carrying its reason, one `armed`
    // line, and nothing else per copy — no nudge, no extra control, no new noise.
    let minted: Vec<&str> = live_log
        .lines()
        .filter(|l| l.contains("service bosse.1:"))
        .map(|l| l[l.find("service bosse.1:").expect("just matched")..].trim_end())
        .collect();
    assert_eq!(
        minted,
        vec![
            "service bosse.1: spawned (no idle copy left in the pool)",
            "service bosse.1: armed",
        ],
        "the mint narration changed; daemon.log=\n{live_log}"
    );
    assert!(
        out.status.success(),
        "SIGINT must drain the ramped pool cleanly; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn sighup_adds_a_service_parked_not_started() {
    // A live SIGHUP reload **inserts and parks**: start with service `a`, rewrite the
    // config to ALSO define `b` (with `autostart` at its default, i.e. on), send SIGHUP,
    // and prove `b` is added but never armed — its marker never appears and `afkd status`
    // lists it `stopped`. `autostart` means "armed when afkd starts", so the same `b` in
    // the same config **does** run once the daemon is restarted on it, which the tail of
    // this test drives on the same dir. A final SIGINT drains cleanly (exit 0) each time.
    // `a` counts its runs rather than guarding a marker, so it is the clock the negative
    // assertion hangs off: `b` shares its 100ms cadence.
    let a_count = "a.count";
    let dir = dir_with_config(&main_package(&[], &counting_service("a", a_count)));
    let child = spawn_headless(dir.path(), &[]);

    // `a` runs first — its counter proves the supervisor is up.
    let a_path = dir.path().join(a_count);
    assert!(
        wait_for(&a_path, Duration::from_secs(10)),
        "service `a` must run before the reload"
    );

    // Rewrite the config to add `b`, then SIGHUP to reload it in place.
    rewrite_config(
        dir.path(),
        &main_package(
            &[],
            &format!(
                "{}\n{}",
                counting_service("a", a_count),
                guarded_service("b")
            ),
        ),
    );
    signal_child(&child, libc::SIGHUP);

    // Barriers: the reload has applied the add, and the live `a` has then run five more
    // runs — so a `b` armed by the reload, on the same 100ms cadence, would have run
    // several times over by the time the marker is checked.
    let added = wait_for_parked_add(dir.path(), "b");
    let ticked = wait_for_further_runs(&a_path, run_count(&a_path), 5);
    let b_ran = dir.path().join("b.marker").exists();
    let stdout = status_output(dir.path());

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert!(
        added,
        "SIGHUP must add service `b`; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        ticked,
        "the surviving `a` must keep running past the reload (the arm window barrier); \
         stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !b_ran,
        "a reload-added service must not arm: `b` ran; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let b_line = status_line(&stdout, "b").unwrap_or_else(|| panic!("`b` not listed: {stdout}"));
    assert!(
        b_line.contains("stopped"),
        "`afkd status` shows the reload-added `b` parked: {b_line}"
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "the reloaded supervisor still drains cleanly on SIGINT"
    );

    // The per-service line names the add as parked, so the operator reading the log sees a
    // follow-up action rather than "nothing happened"; the summary counts it.
    let log = std::fs::read_to_string(daemon_log(dir.path())).expect("the daemon log exists");
    assert!(
        log.contains("signal: SIGHUP"),
        "the SIGHUP is named in the log: {log}"
    );
    assert!(
        log.contains("reload:") && log.contains("added service `b` (parked; start to arm)"),
        "the reload outcome is recorded in the log: {log}"
    );
    assert!(
        log.contains("Config reloaded · 1 added"),
        "the reload summary counts the add: {log}"
    );

    // The other half of the rule, on the same `b`, the same config, the same dir: boot
    // *does* honour `autostart`. Restart the daemon and `b` runs. Same input, two
    // outcomes — parked when a reload adds it, armed when afkd starts on it.
    let restarted = spawn_headless(dir.path(), &[]);
    let b_ran_at_boot = wait_for(&dir.path().join("b.marker"), Duration::from_secs(10));
    signal_child(&restarted, libc::SIGINT);
    let out = wait_or_kill(restarted, Duration::from_secs(10));
    assert!(
        b_ran_at_boot,
        "restarting the daemon on the same config must arm `b`; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "the restarted supervisor drains cleanly on SIGINT"
    );
}

#[test]
fn sighup_rename_leaves_exactly_one_live_instance() {
    // The card's motivating regression, end to end: renaming a running service is a remove
    // plus an add as far as reconcile can see, so arming the add left TWO live instances
    // polling the same board — the orphan on its stashed recipe, plus a fresh one under a
    // name the config no longer mentions. Each side counts its own runs into its own file
    // (a counter, not a guarded marker, so *liveness* stays observable across the reload).
    // After the reload: `refine.count` keeps growing — the orphan is the one live instance
    // — and `discuss.count` never exists at all. The renamed service lives in package `lun`
    // (`lun/lun.afkd`), so the rename is an edit to a package file the entry imports.
    let dir = dir_with_config(&main_package(&["lun"], &guarded_service("a")));
    write_sibling(
        dir.path(),
        "lun/lun.afkd",
        &package_file(&counting_service("refine", "refine.count")),
    );
    let child = spawn_headless(dir.path(), &[]);

    // `a` (the keep-alive) and the pre-rename `lun.refine` are both live before the edit.
    assert!(
        wait_for(&dir.path().join("a.marker"), Duration::from_secs(10)),
        "service `a` must run before the reload"
    );
    let refine_count = dir.path().join("refine.count");
    assert!(
        wait_for(&refine_count, Duration::from_secs(10)),
        "`lun.refine` must be running before the rename"
    );

    // Rename `lun.refine` → `lun.discuss`, counting into a different file, and SIGHUP.
    write_sibling(
        dir.path(),
        "lun/lun.afkd",
        &package_file(&counting_service("discuss", "discuss.count")),
    );
    signal_child(&child, libc::SIGHUP);
    let added = wait_for_parked_add(dir.path(), "lun.discuss");

    // The orphan is still the one live instance: its counter runs five more runs past the
    // reload. That is also the arm window — `lun.discuss` carries the same 100ms cadence,
    // so had the reload armed it, its own counter would exist several times over by now.
    let grew = wait_for_further_runs(&refine_count, run_count(&refine_count), 5);
    let discuss_ran = dir.path().join("discuss.count").exists();

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert!(
        added,
        "the rename's new name must be added by the reload; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        grew,
        "the orphaned `lun.refine` must keep running (it may be mid-run); stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !discuss_ran,
        "the renamed-in `lun.discuss` must be parked, not a second live instance; \
         stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "the reloaded supervisor still drains cleanly on SIGINT"
    );
}

#[test]
fn a_daemon_reload_call_reloads_the_config_on_the_next_run() {
    // A service that edits its OWN config then calls `daemon.reload()` picks up
    // the change on the next run, with no process restart. Service `a` (guarded) runs once:
    // it copies a staged config over `daemon.afkd` that ALSO defines `b`, then calls
    // `daemon.reload()`. The call only enqueues onto the existing reload channel — the
    // reload applies between runs (the in-flight `a` run finishes against its original
    // config) and `b` is inserted, parked (a hot reload never arms), which the daemon log and
    // `afkd status` both show. This drives the real binary, so the whole interp → reporter →
    // reload-channel → `headless_reload` path is *observed*, not asserted. A final SIGINT
    // drains cleanly.

    // `a`'s guarded body: touch its marker, swap in the two-service config, then reload —
    // once. Identical across both configs, so the reload adopts `a` unchanged and only
    // adds `b` (and `a`'s guard keeps it from re-editing after the swap).
    let editing_a = r#"import "core"; import "core:daemon"; import "core:interval"
a :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    if sh("test ! -f a.marker").ok {
      $ touch a.marker
      $ cp next.afkd .config/afkd/daemon.afkd
      daemon.reload()
    }
  }
}
"#;

    let dir = dir_with_config(&main_package(&[], editing_a));
    // Stage the post-reload config (`a` unchanged + a new `b`) for `a`'s body to copy over
    // `daemon.afkd` — at the home root, outside the config directory: every `.afkd` file
    // under it is loaded as part of the program, so a staged copy there would define `a`
    // twice.
    std::fs::write(
        dir.path().join("next.afkd"),
        main_package(&[], &format!("{editing_a}\n{}", guarded_service("b"))),
    )
    .expect("stage the next config");
    let child = spawn_headless(dir.path(), &[]);

    // `a` runs first — its marker proves the supervisor is up and the editing run ran.
    let a_ran = wait_for(&dir.path().join("a.marker"), Duration::from_secs(10));
    assert!(a_ran, "service `a` must run and edit the config");

    // `daemon.reload()` inserts `b` parked. That the add landed at all is what proves the
    // edit took effect without a process restart — the call's whole subject.
    let added = wait_for_parked_add(dir.path(), "b");
    let stdout = status_output(dir.path());

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert!(
        added,
        "daemon.reload() must reconcile the edited config and add `b`; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let b_line = status_line(&stdout, "b").unwrap_or_else(|| panic!("`b` not listed: {stdout}"));
    assert!(
        b_line.contains("stopped"),
        "the call's added `b` is parked, like any reload add: {b_line}"
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "the reloaded supervisor still drains cleanly on SIGINT"
    );

    // The DSL reload drives the SAME reconcile + verdict broadcast a
    // SIGHUP does, so the daemon log records the reload outcome — recoverable from the
    // file, not just stderr.
    let log = std::fs::read_to_string(daemon_log(dir.path())).expect("the daemon log exists");
    assert!(
        log.contains("reload:") && log.contains("added service `b` (parked; start to arm)"),
        "the reload outcome is recorded in the log: {log}"
    );
}

#[test]
fn a_reload_command_over_the_socket_reconciles_config() {
    // ADR-0060 §2: a `reload` command over the control socket drives the SAME headless
    // reconcile a SIGHUP does. Start with service `a`, rewrite the config to ALSO define
    // `b`, then — instead of `signal_child(SIGHUP)` — attach to the UDS (Hello → Welcome
    // → Snapshot) and write `{"type":"command","command":"reload"}`, and prove `b` is
    // added — parked, as any reload add is, so its marker must NOT appear. A final SIGINT
    // drains cleanly (exit 0). This drives the real binary, so the whole wire → host →
    // reload-channel → `headless_reload` path is *observed*, not just asserted.
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    // `a` counts its runs rather than guarding a marker, so it is the clock the negative
    // assertion hangs off: `b` shares its 100ms cadence.
    let a_count = "a.count";
    let dir = dir_with_config(&main_package(&[], &counting_service("a", a_count)));
    let child = spawn_headless(dir.path(), &[]);

    // `a` runs first — its counter proves the supervisor is up.
    let a_path = dir.path().join(a_count);
    assert!(
        wait_for(&a_path, Duration::from_secs(10)),
        "service `a` must run before the reload"
    );

    // Rewrite the config to add `b`, then attach and send a `reload` over the socket.
    rewrite_config(
        dir.path(),
        &main_package(
            &[],
            &format!(
                "{}\n{}",
                counting_service("a", a_count),
                guarded_service("b")
            ),
        ),
    );

    let socket = socket_path(dir.path());
    let bound = wait_for(&socket, Duration::from_secs(10));
    assert!(bound, "the daemon binds the control socket");
    let stream = UnixStream::connect(&socket).expect("attach to the control socket");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    writer
        .write_all(b"{\"afkd\":\"hello\",\"proto\":1}\n")
        .unwrap();
    writer.flush().unwrap();
    // Drive past the Welcome and the seed Snapshot so we are fully attached before the
    // command, so it cannot race registration.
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
        "a seed snapshot follows the welcome: {snapshot}"
    );
    writer
        .write_all(b"{\"type\":\"command\",\"command\":\"reload\"}\n")
        .unwrap();
    writer.flush().unwrap();

    // The reload inserts `b` parked: the daemon log records the add, and — five further
    // runs of the live `a` later, so the arm window has been and gone — no run follows.
    let added = wait_for_parked_add(dir.path(), "b");
    let ticked = wait_for_further_runs(&a_path, run_count(&a_path), 5);
    let b_ran = dir.path().join("b.marker").exists();

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert!(
        added,
        "a `reload` command must add service `b`; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        ticked,
        "the surviving `a` must keep running past the reload (the arm window barrier); \
         stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !b_ran,
        "a socket reload adds `b` parked, so it must not run; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "the reloaded supervisor still drains cleanly on SIGINT"
    );
}

#[test]
fn a_reload_applies_to_a_stopped_and_a_crashed_service() {
    // The regression this change fixes, observed end to end: a reload that changes a service
    // which is **not running** must actually stage the new recipe, so the next `start` runs
    // the NEW steps. Before the fix the apply path iterated only `added` and `stale` (the
    // *running* subset), so a parked entry kept its boot-time recipe until the daemon
    // restarted — while the summary still claimed the change landed.
    //
    // Asserting on the *markers* the executed commands touch, not on a wire message, is the
    // point: the bug is that no wire message was ever emitted.
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    // Before: `b` parked with a run that would touch `b.v1`; `c` autostarts into an
    // `on_start` that records `c.boot` then faults, so its entry parks Stopped and its
    // `on_run` never runs.
    let before = main_package(
        &[],
        &format!(
            "{}\n{}",
            guarded_service("a"),
            r#"b :: service(interval) {
  every     100ms
  autostart false

  on_run(run: core.Run) {
    if sh("test ! -f b.v1").ok {
      $ touch b.v1
    }
  }
}

c :: service(interval) {
  every     100ms
  autostart true

  on_start() {
    $ touch c.boot
    $ false
  }

  on_run(run: core.Run) {
    if sh("test ! -f c.v1").ok {
      $ touch c.v1
    }
  }
}
"#
        ),
    );
    // After: both drift — `b`'s `on_run` now touches `b.v2`, and `c`'s `on_start` succeeds
    // (recording `c.init2`) so its `on_run` can reach `c.v2`.
    let after = main_package(
        &[],
        &format!(
            "{}\n{}",
            guarded_service("a"),
            r#"b :: service(interval) {
  every     100ms
  autostart false

  on_run(run: core.Run) {
    if sh("test ! -f b.v2").ok {
      $ touch b.v2
    }
  }
}

c :: service(interval) {
  every     100ms
  autostart true

  on_start() {
    $ touch c.init2
  }

  on_run(run: core.Run) {
    if sh("test ! -f c.v2").ok {
      $ touch c.v2
    }
  }
}
"#
        ),
    );

    let dir = dir_with_config(&before);
    let child = spawn_headless(dir.path(), &[]);

    // The barrier: `a` run (the supervisor is up) and `c`'s faulting `on_start` ran (so `c`
    // is parked crashed, not merely slow to arm).
    let a_ran = wait_for(&dir.path().join("a.marker"), Duration::from_secs(10));
    let c_crashed = wait_for(&dir.path().join("c.boot"), Duration::from_secs(10));
    assert!(a_ran, "service `a` must run before the reload");
    assert!(
        c_crashed,
        "service `c`'s on_start must run (and fault) before the reload"
    );

    rewrite_config(dir.path(), &after);

    let socket = socket_path(dir.path());
    assert!(
        wait_for(&socket, Duration::from_secs(10)),
        "the daemon binds the control socket"
    );
    let stream = UnixStream::connect(&socket).expect("attach to the control socket");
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
        "a seed snapshot follows the welcome: {snapshot}"
    );
    writer
        .write_all(b"{\"type\":\"command\",\"command\":\"reload\"}\n")
        .unwrap();
    writer.flush().unwrap();

    // Sync on the reload's own broadcast: the applied arm emits it *after* every
    // `control.send`, and a `start` travels the same control channel the `Restage` went
    // down, so this barrier makes "staged" strictly precede "started" instead of racing it.
    let mut reloaded = false;
    for _ in 0..64 {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if line.contains(r#""meta":"reloaded""#) {
                    reloaded = true;
                    break;
                }
            }
        }
    }
    assert!(reloaded, "the daemon must broadcast the reload verdict");

    // Start the parked service: it must run the NEW recipe.
    writer
        .write_all(b"{\"type\":\"command\",\"command\":\"start\",\"service\":\"b\"}\n")
        .unwrap();
    writer.flush().unwrap();
    let b_v2 = wait_for(&dir.path().join("b.v2"), Duration::from_secs(10));

    // A reload is not a start trigger: `c` is `autostart true` and changed while parked,
    // and by now `b` has been through a full arm+run, so a reload-driven start of `c`
    // would have left its new `on_start` marker behind.
    let c_started_by_reload = dir.path().join("c.init2").exists();

    // Start the crashed service: same result — the crashed and stopped axes must not
    // diverge.
    writer
        .write_all(b"{\"type\":\"command\",\"command\":\"start\",\"service\":\"c\"}\n")
        .unwrap();
    writer.flush().unwrap();
    let c_v2 = wait_for(&dir.path().join("c.v2"), Duration::from_secs(10));
    let b_v1 = dir.path().join("b.v1").exists();

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        b_v2,
        "starting a **stopped** service after a reload must run its NEW on_run; stderr=\n{stderr}"
    );
    assert!(
        !b_v1,
        "the superseded on_run must never execute again; stderr=\n{stderr}"
    );
    assert!(
        c_v2,
        "starting a **crashed** service after a reload must run its NEW on_start+on_run; \
         stderr=\n{stderr}"
    );
    assert!(
        !c_started_by_reload,
        "the reload itself must not start a parked `autostart true` service; stderr=\n{stderr}"
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "the reloaded supervisor still drains cleanly on SIGINT"
    );

    // The `changed` count keeps its meaning (both non-running drifts still count), and the
    // new detail line names what actually happened to them.
    let log = std::fs::read_to_string(daemon_log(dir.path())).expect("the daemon log exists");
    assert!(
        log.contains("Config reloaded · 2 changed"),
        "the reload summary still counts both changed services: {log}"
    );
    assert!(
        log.contains("Service `b` config changed; applied (takes effect on next start)"),
        "the non-running detail line says the change was applied, not staged for an `r`: {log}"
    );
}

#[test]
fn a_cosmetic_reload_recolours_the_card_without_restarting_the_service() {
    // The reload's no-op fast path compared the config with cosmetics stripped, so an
    // icon-only edit looked identical to what was running.
    //
    // Four reloads over one attached socket, each synchronised on its own `meta:reloaded`
    // frame, each proving one thing:
    //
    // 1. an added icon is a change: applied, counted, and carried on the card;
    // 2. a comment is not (the control — the fast path must survive, and the icon is not
    //    re-reported, so reload 1 really swapped the config-of-record);
    // 3. `every 1s` respelled `1000ms` is not either: v2 lowers a duration to its largest
    //    whole unit, so the respelling is the same value, spelled the same on the card;
    // 4. an unused `spare :: queue` declaration is a top-level edit no service's definition
    //    reaches, which still swaps the config-of-record, so the summary must not deny it.
    //
    // The service is a **live counting** one throughout, so "kept running, was never
    // restaged" is measured rather than assumed.
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    let runs = "a.runs";
    let service = |icon_line: &str, every: &str| {
        format!(
            r#"a :: service(interval) {{
  {icon_line}
  every {every}

  on_run(run: core.Run) {{
    $ echo ran >> {runs}
  }}
}}
"#
        )
    };
    let plain = main_package(&[], &service("", "1s"));
    let iconed = main_package(&[], &service(r#"icon "🚀""#, "1s"));
    let commented = main_package(
        &[],
        &format!(
            "// the operator left a note\n{}",
            service(r#"icon "🚀""#, "1s")
        ),
    );
    let respelled = main_package(
        &[],
        &format!(
            "// the operator left a note\n{}",
            service(r#"icon "🚀""#, "1000ms")
        ),
    );
    let with_spare = main_package(
        &[],
        &format!(
            "spare :: queue\n\n// the operator left a note\n{}",
            service(r#"icon "🚀""#, "1000ms")
        ),
    );

    let dir = dir_with_config(&plain);
    let child = spawn_headless(dir.path(), &[]);
    let runs_path = dir.path().join(runs);
    assert!(
        wait_for(&runs_path, Duration::from_secs(10)),
        "service `a` must run before the first reload"
    );

    let socket = socket_path(dir.path());
    assert!(
        wait_for(&socket, Duration::from_secs(10)),
        "the daemon binds the control socket"
    );
    let stream = UnixStream::connect(&socket).expect("attach to the control socket");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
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
        "a seed snapshot follows the welcome: {snapshot}"
    );

    // Rewrite the config, ask for a reload, and hand back the `meta:reloaded` frame it
    // broadcasts — the very frame an attached `afkd top` folds into its cards.
    let mut reload = |body: &str| -> serde_json::Value {
        rewrite_config(dir.path(), body);
        writer
            .write_all(b"{\"type\":\"command\",\"command\":\"reload\"}\n")
            .unwrap();
        writer.flush().unwrap();
        for _ in 0..64 {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if line.contains(r#""meta":"reloaded""#) {
                        return serde_json::from_str(&line).expect("the frame is JSON");
                    }
                }
            }
        }
        panic!("the daemon must broadcast a reload verdict for:\n{body}");
    };

    // 1. The icon-only edit: applied, counted, and the card carries the new glyph.
    let recoloured = reload(&iconed);
    assert_eq!(
        recoloured["changed"][0]["name"], "a",
        "the icon edit must name `a` as changed: {recoloured}"
    );
    assert_eq!(
        recoloured["changed"][0]["icon"], "🚀",
        "the changed card must carry the new glyph: {recoloured}"
    );
    assert!(
        recoloured["message"]
            .as_str()
            .expect("a message")
            .contains("Config reloaded · 1 changed"),
        "the summary must count the recolour: {recoloured}"
    );
    assert!(
        recoloured.get("stale").is_none(),
        "a recolour raises no stale marker: {recoloured}"
    );

    // 2. The control, and the proof reload 1 really swapped the config-of-record: a
    //    comment-only rewrite of the *same* file still takes the fast path. An unswapped
    //    config would re-report the icon here.
    let commented_frame = reload(&commented);
    assert_eq!(
        commented_frame["message"], "Config reloaded · no changes",
        "a genuine no-op still short-circuits, and the icon is not re-reported: \
         {commented_frame}"
    );

    // 3. A respelled cadence is the same value: v2 lowers `1000ms` to `1s`, so nothing
    //    changed and the fast path holds.
    let respelled_frame = reload(&respelled);
    assert_eq!(
        respelled_frame["message"], "Config reloaded · no changes",
        "`1000ms` for `1s` is the same cadence: {respelled_frame}"
    );

    // 4. The second family: a top-level edit no service's effective definition reaches
    //    still swaps the config-of-record, so it must not claim nothing changed.
    let spare_frame = reload(&with_spare);
    assert_eq!(
        spare_frame["message"], "Config reloaded · no service changes",
        "a top-level-only edit is applied, so the summary must not deny it: {spare_frame}"
    );

    // The service kept running across all four reloads, uninterrupted.
    let kept_running = wait_for_further_runs(&runs_path, run_count(&runs_path), 2);

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        kept_running,
        "the recoloured service must keep running past the reloads; stderr=\n{stderr}"
    );

    let log = std::fs::read_to_string(daemon_log(dir.path())).expect("the daemon log exists");
    assert_eq!(
        log.matches("Service `a` display changed; applied (no restart needed)")
            .count(),
        1,
        "exactly the icon reload names the service — the comment, the respelling and the \
         queue emit no per-service detail at all: {log}"
    );
    assert!(
        !log.contains("staged (restart to adopt)") && !log.contains("takes effect on next start"),
        "no cosmetic reload may restage the running service: {log}"
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "the reloaded supervisor still drains cleanly on SIGINT"
    );
}

#[test]
fn a_run_on_a_staged_running_service_runs_its_live_recipe() {
    // The live-daemon repro, end to end: after a reload **stages** a changed running
    // service (ADR-0028 — it keeps its old recipe until an `r`/restart adopts the new one),
    // the operator's `[t]` must still force a run. Before the fix the restage swapped the
    // retained spec, so `Run` requested the *replacement*'s brand-new gate while the drive
    // loop stayed parked on the old one — the key looked live, the badge stayed `Idle`, and
    // nothing ran until a restart.
    //
    // `service(manual)` makes the runs countable: the service never runs on its own, so
    // every line in `discuss.runs` is one `[t]`, tagged with the recipe generation that
    // wrote it. It lives in package `ops`, so its identity is `ops.discuss` on every
    // surface — the control wire, the daemon log.
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    let runs = "discuss.runs";
    let ops = |generation: &str| {
        format!(
            r#"import "core"; import "core:manual"

discuss :: service(manual) {{
  on_run(run: core.Run) {{
    $ echo {generation} >> {runs}
  }}
}}
"#
        )
    };

    let dir = dir_with_config(&main_package(&["ops"], ""));
    write_sibling(dir.path(), "ops/ops.afkd", &ops("v1"));
    let child = spawn_headless(dir.path(), &[]);
    let runs_path = dir.path().join(runs);

    assert!(
        wait_for_daemon_log(dir.path(), "service ops.discuss: armed", 1),
        "the service must arm before the reload"
    );

    let socket = socket_path(dir.path());
    assert!(
        wait_for(&socket, Duration::from_secs(10)),
        "the daemon binds the control socket"
    );
    let stream = UnixStream::connect(&socket).expect("attach to the control socket");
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

    let run = b"{\"type\":\"command\",\"command\":\"run\",\"service\":\"ops.discuss\"}\n";

    // Baseline: `[t]` works on an unstaged service (the control of the experiment).
    writer.write_all(run).unwrap();
    writer.flush().unwrap();
    let ran_before = wait_for_further_runs(&runs_path, 0, 1);

    // Stage a change onto the RUNNING service and sync on the daemon's own staging line —
    // the reload leaves no marker of its own, and nothing must have been bounced.
    write_sibling(dir.path(), "ops/ops.afkd", &ops("v2"));
    writer
        .write_all(b"{\"type\":\"command\",\"command\":\"reload\"}\n")
        .unwrap();
    writer.flush().unwrap();
    let staged = wait_for_daemon_log(
        dir.path(),
        "Service `ops.discuss` config changed; staged (restart to adopt)",
        1,
    );

    // THE REGRESSION: `[t]` while staged forces one run, no restart in between — and it is
    // the recipe on the thread (v1) that runs, not the staged one.
    writer.write_all(run).unwrap();
    writer.flush().unwrap();
    let ran_while_staged = wait_for_further_runs(&runs_path, 1, 1);
    let after_staged_run = std::fs::read_to_string(&runs_path).unwrap_or_default();

    // Adoption still works after a staged run: `restart` re-arms onto v2, and the newly
    // adopted generation's gate is then the live one.
    writer
        .write_all(b"{\"type\":\"command\",\"command\":\"restart\",\"service\":\"ops.discuss\"}\n")
        .unwrap();
    writer.flush().unwrap();
    let readopted = wait_for_daemon_log(dir.path(), "service ops.discuss: armed", 2);
    writer.write_all(run).unwrap();
    writer.flush().unwrap();
    let ran_after_adopt = wait_for_further_runs(&runs_path, 2, 1);
    let final_runs = std::fs::read_to_string(&runs_path).unwrap_or_default();

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(ran_before, "a run on an unstaged service runs; {stderr}");
    assert!(
        staged,
        "the reload must stage the changed running service; {stderr}"
    );
    assert!(
        ran_while_staged,
        "a run on a STAGED running service must run once, with no restart; {stderr}"
    );
    assert_eq!(
        after_staged_run.lines().collect::<Vec<_>>(),
        vec!["v1", "v1"],
        "the staged run drives the recipe on the thread, and the staged one stays inert"
    );
    assert!(
        readopted,
        "the restart must re-arm onto the staged recipe; {stderr}"
    );
    assert!(
        ran_after_adopt,
        "a run after adoption must reach the newly armed generation's gate; {stderr}"
    );
    assert_eq!(
        final_runs.lines().collect::<Vec<_>>(),
        vec!["v1", "v1", "v2"],
        "only the post-restart run executes the adopted recipe"
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon still drains cleanly on SIGINT"
    );
}

#[test]
fn an_agent_edit_behind_a_v2_service_stages_on_reload_and_restart_adopts_it() {
    // The live miss, end to end: a v2 service reaches its agent only through its code, so
    // an edit to just the agent's `timeout` was no drift at all — the reload said nothing,
    // nothing was staged, and `afkd restart` re-armed the old definition, whose 1h timeout
    // kept killing runs the new 2h one would have let finish.
    //
    // The worker is a PATH stub `claude` that takes 3s per turn, so the agent's `timeout`
    // decides each run's outcome: `1s` times the send out (`r.ok` is false), `1m` lets it
    // finish. Each run appends that outcome to `discuss.runs`. The agent lives in a file of
    // its own, and the reload rewrites **only** that file.
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    let runs = "discuss.runs";
    let agents = |timeout: &str| {
        format!(
            r#"import "vendor:claude"

// The discusser: one long, wide turn — 議論 — per run.
bot :: agent(claude) {{
  timeout {timeout}
  model   "sonnet"
}}
"#
        )
    };
    let dir = dir_with_config(&main_package(&["ops"], ""));
    write_sibling(dir.path(), "ops/agents.afkd", &agents("1s"));
    write_sibling(
        dir.path(),
        "ops/ops.afkd",
        &format!(
            r#"import "core"; import "core:manual"

discuss :: service(manual) {{
  on_run(run: core.Run) {{
    r := bot <- "weigh the card's two plans\nand pick one — 日本語で"
    $ echo #{{r.ok}} >> {runs}
  }}
}}
"#
        ),
    );

    let stub = dir.path().join("stub");
    std::fs::create_dir_all(&stub).expect("mk stub dir");
    let claude = stub.join("claude");
    std::fs::write(
        &claude,
        "#!/bin/sh\n\
         if [ \"$1\" = \"--version\" ]; then echo \"afkd-stub-claude 0.0.0\"; exit 0; fi\n\
         sleep 3\n\
         printf '%s\\n' '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"done\",\"num_turns\":1}'\n",
    )
    .expect("write stub claude");
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).expect("chmod stub");
    let path = format!(
        "{}:{}",
        stub.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let child = spawn_headless_with_env(dir.path(), &[], &[("PATH", &path)]);
    let runs_path = dir.path().join(runs);

    assert!(
        wait_for_daemon_log(dir.path(), "service ops.discuss: armed", 1),
        "the service must arm before the first run"
    );
    let socket = socket_path(dir.path());
    assert!(
        wait_for(&socket, Duration::from_secs(10)),
        "the daemon binds the control socket"
    );
    let stream = UnixStream::connect(&socket).expect("attach to the control socket");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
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

    let run = b"{\"type\":\"command\",\"command\":\"run\",\"service\":\"ops.discuss\"}\n";

    // The control: under the 1s timeout the 3s worker is cut off.
    writer.write_all(run).unwrap();
    writer.flush().unwrap();
    let ran_before = wait_for_further_runs(&runs_path, 0, 1);

    // Edit only the agent, reload, and read the verdict the reload broadcasts.
    write_sibling(dir.path(), "ops/agents.afkd", &agents("1m"));
    writer
        .write_all(b"{\"type\":\"command\",\"command\":\"reload\"}\n")
        .unwrap();
    writer.flush().unwrap();
    let reloaded: serde_json::Value = loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => panic!("the daemon must broadcast a reload verdict"),
            Ok(_) if line.contains(r#""meta":"reloaded""#) => {
                break serde_json::from_str(&line).expect("the frame is JSON")
            }
            Ok(_) => {}
        }
    };
    let staged = wait_for_daemon_log(
        dir.path(),
        "Service `ops.discuss` config changed; staged (restart to adopt)",
        1,
    );

    // Adopt it: the run after the restart has the 1m timeout and finishes.
    writer
        .write_all(b"{\"type\":\"command\",\"command\":\"restart\",\"service\":\"ops.discuss\"}\n")
        .unwrap();
    writer.flush().unwrap();
    let readopted = wait_for_daemon_log(dir.path(), "service ops.discuss: armed", 2);
    writer.write_all(run).unwrap();
    writer.flush().unwrap();
    let ran_after_adopt = wait_for_further_runs(&runs_path, 1, 1);
    let outcomes = std::fs::read_to_string(&runs_path).unwrap_or_default();

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(ran_before, "the first run must finish; {stderr}");
    assert!(
        reloaded["message"]
            .as_str()
            .expect("a message")
            .contains("Config reloaded · 1 changed"),
        "the reload must count the service whose agent changed: {reloaded}"
    );
    assert_eq!(
        reloaded["stale"],
        serde_json::json!(["ops.discuss"]),
        "the running service must be marked 🕸️ stale: {reloaded}"
    );
    assert!(
        staged,
        "the reload must stage the running service whose agent changed; {stderr}"
    );
    assert!(readopted, "the restart must re-arm the service; {stderr}");
    assert!(
        ran_after_adopt,
        "the run after the restart must finish; {stderr}"
    );
    assert_eq!(
        outcomes.lines().collect::<Vec<_>>(),
        vec!["false", "true"],
        "the 1s agent times the 3s worker out, and after the restart the 1m one lets it \
         finish"
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon still drains cleanly on SIGINT"
    );
}

/// Send one control command to the daemon rooted at `dir` over a freshly attached session:
/// hello, block on the welcome, then the command. The two `runs_dir` tests below need the
/// operator gestures a reload deliberately does **not** make for them — a parked service's
/// `start`, a staged one's `restart` — and those travel this seam.
fn send_control(dir: &std::path::Path, command: &str) {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    let socket = socket_path(dir);
    assert!(
        wait_for(&socket, Duration::from_secs(10)),
        "the daemon binds the control socket"
    );
    let stream = UnixStream::connect(&socket).expect("attach to the control socket");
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
    writer.write_all(command.as_bytes()).unwrap();
    writer.write_all(b"\n").unwrap();
    writer.flush().unwrap();
}

/// The run dirs a service has minted under `service_root` (`<runs_dir>/<service>`), and
/// whether any of them holds a `run.log` — the "a run landed here" probe
/// `e2e_run::runs_dir_relocates_the_whole_run_tree_out_of_work_dir` uses, counted as well
/// as tested so a *rising* count can stand in for "it kept running where it was".
fn run_dirs(service_root: &std::path::Path) -> usize {
    std::fs::read_dir(service_root)
        .map(|entries| entries.filter_map(Result::ok).count())
        .unwrap_or(0)
}

fn has_run_log(service_root: &std::path::Path) -> bool {
    std::fs::read_dir(service_root)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .any(|e| e.path().join("run.log").is_file())
        })
        .unwrap_or(false)
}

/// Wait until a `run.log` has landed under `service_root`, returning whether it did inside
/// the budget.
fn wait_for_run_log(service_root: &std::path::Path, budget: Duration) -> bool {
    let deadline = std::time::Instant::now() + budget;
    loop {
        if has_run_log(service_root) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The `runs_dir` relocation fixture: the process-global base, a **running** counting
/// service `a`, and a **parked** one `b` (`autostart false`). Both run every 100ms, so
/// each mints a run dir per run under `<base>/<name>/` and the tree is observable within
/// a bounded poll.
fn runs_dir_fixture(base: &std::path::Path) -> String {
    let running = counting_service("a", "a.runs");
    main_package(
        &[],
        &format!(
            r#"import "core"; import "core:interval"
daemon {{
  runs_dir "{}"
}}

{running}
b :: service(interval) {{
  every     100ms
  autostart false

  on_run(run: core.Run) {{
    $ echo ran >> b.runs
  }}
}}
"#,
            base.display()
        ),
    )
}

#[test]
fn a_runs_dir_edit_relocates_a_stopped_services_next_run() {
    // A `runs_dir` edit is drift for a service that reaches
    // nothing the edit touched, so the reload stages the new base onto the **parked** `b`
    // and its next `start` writes under it — with no gesture beyond the start a parked
    // service always needed. Before this change `runs_dir` was in no service's effective def,
    // so the reload named nobody and `b` kept its boot-time base until a daemon restart.
    let central = tempfile::TempDir::new().expect("central runs root");
    let (runs_a, runs_b) = (central.path().join("runs-a"), central.path().join("runs-b"));
    let dir = dir_with_config(&runs_dir_fixture(&runs_a));
    let child = spawn_headless(dir.path(), &[]);

    // The barrier: `a` has run, so the supervisor is up and the *old* base is real.
    assert!(
        wait_for(&dir.path().join("a.runs"), Duration::from_secs(10)),
        "the running service must run before the reload"
    );
    assert!(
        wait_for_run_log(&runs_a.join("a"), Duration::from_secs(10)),
        "the pre-reload run tree lands under the configured base"
    );

    rewrite_config(dir.path(), &runs_dir_fixture(&runs_b));
    signal_child(&child, libc::SIGHUP);
    let applied = wait_for_daemon_log(
        dir.path(),
        "Service `b` config changed; applied (takes effect on next start)",
        1,
    );

    send_control(
        dir.path(),
        "{\"type\":\"command\",\"command\":\"start\",\"service\":\"b\"}",
    );
    let relocated = wait_for_run_log(&runs_b.join("b"), Duration::from_secs(10));
    let stayed_put = runs_a.join("b").exists();

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        applied,
        "a `runs_dir` edit must mark the parked service changed; stderr=\n{stderr}"
    );
    assert!(
        relocated,
        "the parked service's next run must land under the NEW base; stderr=\n{stderr}"
    );
    assert!(
        !stayed_put,
        "…and nothing of it under the old one; stderr=\n{stderr}"
    );
}

#[test]
fn a_runs_dir_edit_marks_a_running_service_stale_until_it_restarts() {
    // A running service is **staged**, never bounced (ADR-0028) — so it
    // keeps writing its run tree under the base it armed with, and adopts the new one on
    // the operator's restart. The counting service's marker lives in its *work dir*, so a
    // rising run count alone would prove only that `a` still runs; the claim is about
    // where its run tree lands, so the run dirs under each base are what is counted.
    let central = tempfile::TempDir::new().expect("central runs root");
    let (runs_a, runs_b) = (central.path().join("runs-a"), central.path().join("runs-b"));
    let dir = dir_with_config(&runs_dir_fixture(&runs_a));
    let child = spawn_headless(dir.path(), &[]);

    let runs = dir.path().join("a.runs");
    assert!(
        wait_for(&runs, Duration::from_secs(10)),
        "the running service must run before the reload"
    );

    rewrite_config(dir.path(), &runs_dir_fixture(&runs_b));
    signal_child(&child, libc::SIGHUP);
    let staged = wait_for_daemon_log(
        dir.path(),
        "Service `a` config changed; staged (restart to adopt)",
        1,
    );

    // Let several more runs land — the daemon-driven barrier this file uses instead of a
    // sleep — then read where they went. It sequences the observation; the claim below is
    // the run-dir count, not the run count.
    let at_reload = run_dirs(&runs_a.join("a"));
    let kept_running = wait_for_further_runs(&runs, run_count(&runs), 3);
    let while_staged = run_dirs(&runs_a.join("a"));
    let jumped_early = runs_b.join("a").exists();

    send_control(
        dir.path(),
        "{\"type\":\"command\",\"command\":\"restart\",\"service\":\"a\"}",
    );
    let adopted = wait_for_run_log(&runs_b.join("a"), Duration::from_secs(10));

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        staged,
        "a `runs_dir` edit must mark the running service stale; stderr=\n{stderr}"
    );
    assert!(
        kept_running,
        "the staged service keeps running; stderr=\n{stderr}"
    );
    assert!(
        while_staged > at_reload,
        "a staged service keeps writing under the base it armed with: {at_reload} → \
         {while_staged} run dirs; stderr=\n{stderr}"
    );
    assert!(
        !jumped_early,
        "…and nothing under the new base until it restarts; stderr=\n{stderr}"
    );
    assert!(
        adopted,
        "the restart must adopt the new base; stderr=\n{stderr}"
    );
}

#[test]
fn a_bind_change_tells_the_operator_on_stderr_and_in_the_daemon_log() {
    // The daemon binds its `daemon { listen … }`
    // endpoint once at startup, so a reloaded block is inert — but it must not be *silent*. One
    // `log_detail` call writes the operator's stderr line and the daemon-log entry, and
    // this pins that they stay one call: the same sentence has to be in both.
    let port = free_loopback_port();
    let endpoint = |password: &str| {
        main_package(
            &[],
            &format!(
                "daemon {{\n  listen   \"127.0.0.1:{port}\"\n  password \"{password}\"\n}}\n\n{}",
                guarded_service("a")
            ),
        )
    };

    let dir = dir_with_config(&endpoint("s3cret"));
    let child = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&dir.path().join("a.marker"), Duration::from_secs(10)),
        "the daemon must be up before the reload"
    );

    rewrite_config(dir.path(), &endpoint("rotated"));
    signal_child(&child, libc::SIGHUP);
    let logged = wait_for_daemon_log(dir.path(), BIND_RESTART_NOTICE, 1);

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        logged,
        "a `bind` change must be recorded in the daemon log; stderr=\n{stderr}"
    );
    assert!(
        stderr.contains(&format!("afkd: reload: {BIND_RESTART_NOTICE}")),
        "…and narrated to the operator on stderr, from the same call; stderr=\n{stderr}"
    );
}

/// A free loopback port: bind `127.0.0.1:0`, read the port the kernel assigned, and release
/// it so the daemon's own `bind { listen … }` can take it — `e2e_top`'s trick, for a config
/// file that must name a known-free port.
fn free_loopback_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
    let port = listener.local_addr().expect("local_addr").port();
    drop(listener);
    port
}

/// The reload detail line a drifted `bind { … }` block earns, as `headless_reload` spells
/// it — the daemon has bound its endpoint and only a restart re-binds it.
const BIND_RESTART_NOTICE: &str = "`bind` endpoint changed; the daemon keeps the endpoint \
                                   it bound at startup (restart afkd to apply)";

#[test]
fn a_run_agent_streams_its_output_to_run_log_not_the_daemon_console() {
    // ADR-0059 (firehose split): under a daemon — stdout is a journald pipe, not a
    // terminal — a `run_agent`'s decoded turn-by-turn output goes to that run's
    // `run.log` ONLY and is kept off the journal, while afkd's own `[RUN]`/`[OK]`
    // narration still tees to the console. A PATH stub stands in for `claude`, emitting
    // one assistant line then the terminal result envelope; we assert the agent line
    // lands complete in `run.log` and never reaches the piped (daemon) console.
    let dir = dir_with_config(&main_package(
        &[],
        r#"import "core"; import "core:interval"
fixer :: agent(claude) {}

demo :: service(interval) {
  every 150ms

  on_run(run: core.Run) {
    fixer <- "fix the bug"
    $ touch ran.marker
  }
}
"#,
    ));
    // The stub `claude`: a `--version` answer for the readiness probe, then one streamed
    // assistant text event and the terminal success envelope.
    let stub = dir.path().join("stub");
    std::fs::create_dir_all(&stub).expect("mk stub dir");
    let claude = stub.join("claude");
    std::fs::write(
        &claude,
        "#!/bin/sh\n\
         if [ \"$1\" = \"--version\" ]; then echo \"afkd-stub-claude 0.0.0\"; exit 0; fi\n\
         printf '%s\\n' '{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"STREAMED-AGENT-LINE\"}]}}'\n\
         printf '%s\\n' '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"done\",\"num_turns\":1}'\n",
    )
    .expect("write stub claude");
    let mut perms = std::fs::metadata(&claude).expect("stat stub").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&claude, perms).expect("chmod stub");

    // Spawn headless with the stub leading `PATH` so `claude` resolves to it — the guard
    // (via `spawn_headless_with_env`) reaps the daemon even if an assertion below panics.
    let path = format!(
        "{}:{}",
        stub.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let child = spawn_headless_with_env(dir.path(), &[], &[("PATH", &path)]);

    // The agent send streams its output to `run.log` before the trailing `$` line touches
    // `ran.marker`, so the marker's appearance is the barrier that the agent line has
    // already been recorded — an on-disk sentinel, not a blind "give the run a moment" sleep.
    let ran = wait_for(&dir.path().join("ran.marker"), Duration::from_secs(10));
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert!(
        ran,
        "the agent run completed and wrote run.log; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    // The verbatim agent output stays OFF the daemon console (the journal firehose)...
    assert!(
        !stdout.contains("STREAMED-AGENT-LINE"),
        "the agent's verbatim output must not reach the daemon console; stdout=\n{stdout}"
    );
    // ...and lands complete in this run's `run.log` — the forensic record stays whole,
    // carrying both afkd's `[RUN]` narration and the agent's verbatim line. (That afkd's
    // narration still tees to the journal is proven by the run_cmd JSON test above and
    // the `interpreter_narration_reaches_the_sink_on_every_trigger` unit test, without
    // this rapid-fire scenario's stdout-flush race.)
    let logs = run_logs(dir.path(), "demo");
    assert!(
        logs.iter().any(|p| std::fs::read_to_string(p)
            .map(|s| s.contains("[RUN] run_agent") && s.contains("STREAMED-AGENT-LINE"))
            .unwrap_or(false)),
        "run.log carries both the narration and the verbatim agent line; logs={logs:?}"
    );
    assert_eq!(out.status.code(), Some(0), "SIGINT drains → exit 0");
}

#[test]
fn afkd_status_reports_liveness_and_per_service_state() {
    // ADR-0059: while a daemon runs, `afkd status` exits 0 and reports the running pid
    // + per-service state; after it stops (lock free) it exits 1 and says "not running".
    let dir = dir_with_config(&main_package(&[], &guarded_service("a")));
    let child = spawn_headless(dir.path(), &[]);
    // Wait for a run so the status snapshot has folded at least one.
    let ran = wait_for(&dir.path().join("a.marker"), Duration::from_secs(10));
    assert!(ran, "service `a` must run before we query status");

    // `afkd status` against the SAME home reports the running daemon (exit 0).
    let mut running_cmd = std::process::Command::new(bin_path());
    let running = clear_layout_env(&mut running_cmd)
        .env("HOME", dir.path())
        .arg("status")
        .output()
        .expect("run afkd status");
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));

    let stdout = String::from_utf8_lossy(&running.stdout);
    assert_eq!(
        running.status.code(),
        Some(0),
        "a running daemon → status exit 0"
    );
    assert!(
        stdout.contains("running (pid"),
        "status names the pid: {stdout}"
    );
    assert!(stdout.contains('a'), "status lists the service: {stdout}");
    // The header carries the run-wide usage clause (mirrors the interactive header)...
    assert!(
        stdout.lines().next().unwrap_or("").contains("tok"),
        "status header shows aggregate usage: {stdout}"
    );
    // ...and a run/in-flight service shows its total run time ("busy" figure).
    assert!(
        stdout.contains("run "),
        "status shows per-service run time: {stdout}"
    );
    assert_eq!(out.status.code(), Some(0), "the daemon drained cleanly");

    // After the stop, the lock is free → status exits 1 (not running).
    let mut stopped_cmd = std::process::Command::new(bin_path());
    let stopped = clear_layout_env(&mut stopped_cmd)
        .env("HOME", dir.path())
        .arg("status")
        .output()
        .expect("run afkd status");
    assert_eq!(stopped.status.code(), Some(1), "no daemon → status exit 1");
    assert!(
        String::from_utf8_lossy(&stopped.stdout).contains("not running"),
        "status says not running: {}",
        String::from_utf8_lossy(&stopped.stdout)
    );
}

/// The queue end-to-end (`queue NAME`), through the real daemon and the real `afkd
/// status` surface: two services sharing one declared lane never overlap, and the one
/// waiting for it reads **queued** with a `[queue ops.heavy]` breadcrumb rather than
/// wearing `busy` while it burns nothing.
///
/// The lane is proven by the *bodies*, not by a log line: `holder`'s run writes
/// `holder.begin`, sleeps a second, then writes `holder.end`, while `waiter`'s run
/// records whether `holder.begin` exists without `holder.end` — i.e. whether it got in
/// while the holder was still inside. On a working lane that file stays empty forever.
/// The cross-package spelling is exercised too: the declaration is `heavy` in package
/// `ops`, reached bare from inside `ops` and as `ops.heavy` from `main`, which must be one
/// lane at run time and not two.
#[test]
fn two_services_on_one_queue_take_turns_and_the_waiter_reads_queued() {
    let config = main_package(
        &["ops"],
        r#"import "core"; import "core:interval"
waiter :: service(interval) {
  every 100ms
  queue ops.heavy

  on_run(run: core.Run) {
    $ touch waiter.ran; if [ -f holder.begin ] && [ ! -f holder.end ]; then echo overlap >> overlap.log; fi
  }
}
"#,
    );
    let dir = dir_with_config(&config);
    write_sibling(
        dir.path(),
        "ops/ops.afkd",
        r#"import "core"; import "core:interval"

heavy :: queue

holder :: service(interval) {
  every 100ms
  queue heavy

  on_run(run: core.Run) {
    $ touch holder.begin; sleep 1; touch holder.end
  }
}
"#,
    );
    let child = spawn_headless(dir.path(), &[]);

    // Both services must have run at least once, so the assertions below are about a
    // lane that was actually contended rather than about a daemon that never started.
    assert!(
        wait_for(&dir.path().join("holder.end"), Duration::from_secs(15)),
        "the queued holder never completed a run"
    );
    assert!(
        wait_for(&dir.path().join("waiter.ran"), Duration::from_secs(15)),
        "the queued waiter never got the lane"
    );

    // While the holder is inside its second-long body, the waiter's run is parked on the
    // lane — and `afkd status` shows that wait as its own state: `queued`, with the lane as
    // its breadcrumb. Not `busy`: nothing of that run has run. Polled rather than slept
    // on: the window is the holder's body, which is always open again within a run or two.
    let mut saw_wait = String::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while std::time::Instant::now() < deadline {
        let mut cmd = std::process::Command::new(bin_path());
        let out = clear_layout_env(&mut cmd)
            .env("HOME", dir.path())
            .arg("status")
            .output()
            .expect("run afkd status");
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        if stdout
            .lines()
            .any(|l| l.contains("queued") && l.contains("[queue ops.heavy]"))
        {
            saw_wait = stdout;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !saw_wait.is_empty(),
        "no service ever read `queued` with a `[queue ops.heavy]` breadcrumb"
    );
    // …and the wait is not billed as run time. The waiter's own body is a `touch` and a
    // test — milliseconds — while every wait it serves is the holder's second-long body,
    // so its cumulative `run` figure stays in `human_duration`'s sub-second `Nms` form. A
    // run bracketed *around* the wait would have added a whole second per contended run,
    // which is a hundredfold margin, not a tight one.
    let waiting = saw_wait
        .lines()
        .find(|l| l.contains("queued"))
        .expect("the queued line was just matched");
    let run = waiting
        .split("  run ")
        .nth(1)
        .and_then(|tail| tail.split_whitespace().next());
    assert!(
        run.is_none_or(|figure| figure.ends_with("ms")),
        "the wait was billed as run time: {waiting:?}"
    );

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(15));
    assert_eq!(
        out.status.code(),
        Some(0),
        "a daemon whose services contend on a queue must still drain cleanly; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // The lane held for every run of the whole run: the waiter never once got in while
    // the holder was inside its body.
    let overlaps = std::fs::read_to_string(dir.path().join("overlap.log")).unwrap_or_default();
    assert!(
        overlaps.is_empty(),
        "two services on one queue overlapped {} time(s)",
        overlaps.lines().count()
    );
}

/// A parked (`autostart false`) guarded interval service. It never runs on its own
/// (autostart off), so it exercises the reload-seed path: it must appear in `afkd
/// status` without ever touching its marker.
fn parked_service(name: &str) -> String {
    format!(
        r#"{name} :: service(interval) {{
  every     100ms
  autostart false

  on_run(run: core.Run) {{
    if sh("test ! -f {name}.marker").ok {{
      $ touch {name}.marker
    }}
  }}
}}
"#
    )
}

#[test]
fn reload_seeds_added_and_removes_dropped_in_status() {
    // The reload-added service surfaces in `afkd status` immediately — parked, whatever its
    // `autostart` — and a dropped service is purged, so the status snapshot is kept in step
    // with the config on a live reload. Boot config: `a` (autostart, keeps the daemon
    // alive) + `b` + `d` (both `autostart false`). Reload adds `c` with `autostart` at its
    // **default** (on), keeps `b`, drops `d`: a hot reload never arms, so `c` must land
    // exactly where boot-parked `b` does and must never run.
    let dir = dir_with_config(&main_package(
        &[],
        &format!(
            "{}\n{}\n{}",
            guarded_service("a"),
            parked_service("b"),
            parked_service("d"),
        ),
    ));
    let child = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&dir.path().join("a.marker"), Duration::from_secs(10)),
        "service `a` must run before the reload"
    );

    // Rewrite: drop `d`, add `c`, keep `a`+`b`. SIGHUP to reload in place.
    rewrite_config(
        dir.path(),
        &main_package(
            &[],
            &format!(
                "{}\n{}\n{}",
                guarded_service("a"),
                parked_service("b"),
                guarded_service("c"),
            ),
        ),
    );
    signal_child(&child, libc::SIGHUP);

    // A parked add has no marker to wait on, so poll `afkd status` until the reload has
    // landed. The barrier is **both** halves of the apply — `c` seeded *and* `d` purged —
    // because they happen at different points of one reload (the added loop seeds `c`
    // before the dropped loop purges `d`), so waiting on `c` alone can snapshot a
    // half-applied reload and read a `d` that is about to go.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut stdout = status_output(dir.path());
    while (!status_lists(&stdout, "c") || status_lists(&stdout, "d"))
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(50));
        stdout = status_output(dir.path());
    }

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));

    // The added service `c` is listed, coarse state `stopped`, without a run — even
    // though its `autostart` defaults on, because a hot reload inserts and parks.
    let c_line = status_line(&stdout, "c").unwrap_or_else(|| panic!("`c` not listed: {stdout}"));
    assert!(
        c_line.contains("stopped"),
        "reload-added `c` shows coarse state stopped: {c_line}"
    );
    // The reload-added `c` and the boot-config parked `b` render identically bar name.
    let b_line = status_line(&stdout, "b").unwrap_or_else(|| panic!("`b` not listed: {stdout}"));
    assert_eq!(
        &b_line[22..],
        &c_line[22..],
        "reload-added `c` matches boot-parked `b` bar the name:\n  b={b_line}\n  c={c_line}"
    );
    // The dropped service `d` is gone from the snapshot.
    assert!(
        !status_lists(&stdout, "d"),
        "dropped service `d` must be purged from status: {stdout}"
    );
    // No parked service ever ran — the seed is pure snapshot bookkeeping, and the
    // autostart-default `c` is parked by the reload rather than armed by it.
    for parked in ["b", "c", "d"] {
        assert!(
            !dir.path().join(format!("{parked}.marker")).exists(),
            "parked service `{parked}` must not have run"
        );
    }
    assert_eq!(out.status.code(), Some(0), "the daemon drained cleanly");
}

/// Whether `afkd status` output lists a service named `name` (a service line, not a
/// header substring): `name` appears left-justified in the 20-wide name column.
fn status_lists(stdout: &str, name: &str) -> bool {
    status_line(stdout, name).is_some()
}

/// The `afkd status` service line for `name` (`format!("  {name:<20} ...")`), if present.
fn status_line(stdout: &str, name: &str) -> Option<String> {
    stdout
        .lines()
        .find(|l| l.starts_with(&format!("  {name:<20} ")))
        .map(str::to_string)
}

#[test]
fn log_format_json_emits_one_json_object_per_line() {
    // ADR-0059: `--log-format=json` renders each service line as a JSON object on
    // stdout with ts/service/stream/message fields.
    let dir = dir_with_config(&main_package(
        &[],
        r#"import "core"; import "core:interval"
demo :: service(interval) {
  every 150ms

  on_run(run: core.Run) {
    $ echo hello
    $ touch ran.marker
  }
}
"#,
    ));
    let child = spawn_headless(dir.path(), &["--log-format=json"]);
    // Wait for a real run (`ran.marker`, touched by the step *after* `echo hello`) rather
    // than a blind sleep. That ordering means the `[RUN] run_cmd: echo hello` narration has
    // already been emitted to the daemon's stdout by the time the marker appears, so no flush
    // sleep is needed before draining — the collected stdout carries the narration line.
    let ran = wait_for(&dir.path().join("ran.marker"), Duration::from_secs(10));
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert!(
        ran,
        "the service must run in JSON mode; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    // ADR-0059: the verbatim child echo is NO LONGER on the daemon's json stream (the
    // firehose is kept off the journal) — it lives in `run.log` instead.
    assert!(
        !stdout.contains(r#""message":"[echo] hello""#),
        "child output must not reach the daemon json stream; stdout=\n{stdout}"
    );
    // afkd's own narration IS a JSON object on stderr with a ts and the demo service —
    // the record path still honours `--log-format` and keeps the live tail.
    let json_line = stdout
        .lines()
        .find(|l| l.starts_with('{') && l.contains(r#""message":"[RUN] run_cmd: echo hello""#))
        .unwrap_or_else(|| {
            panic!(
                "no narration JSON line; stdout ({} bytes)=\n{stdout}",
                stdout.len()
            )
        });
    assert!(json_line.contains(r#""service":"demo""#), "{json_line}");
    assert!(json_line.contains(r#""stream":"stderr""#), "{json_line}");
    assert!(json_line.contains(r#""ts":""#), "{json_line}");
    // ADR-0083 §1.4: no daemon narration spells the retired verb. Read off each line's
    // `message` rather than the whole line, so a temp path cannot trip it.
    for line in stdout.lines().filter(|l| l.starts_with('{')) {
        let value: serde_json::Value = serde_json::from_str(line)
            .unwrap_or_else(|e| panic!("a json-mode line is not JSON ({e}): {line}"));
        let message = value["message"].as_str().unwrap_or_default();
        assert!(
            !message.to_lowercase().contains("fire"),
            "a daemon log line still says `fire`: {line}"
        );
    }
    // The child echo is still complete in this run's `run.log` (console-stamped, verbatim).
    let logs = run_logs(dir.path(), "demo");
    assert!(
        logs.iter().any(|p| std::fs::read_to_string(p)
            .map(|s| s.contains("[echo] hello"))
            .unwrap_or(false)),
        "the child echo lands verbatim in run.log; logs={logs:?}"
    );
    assert_eq!(out.status.code(), Some(0), "SIGINT drains → exit 0");
}

/// With no `$AFKD_HOME` and no `$XDG_*_HOME` (every spawn helper clears all three), a bare
/// `afkd` against a temp `$HOME` must put each file in the family it belongs to: the
/// seeded config in `~/.config/afkd`, and its live state leaves **plus** the run corpus in
/// `~/.local/state/afkd` — with the retired dotfolder created nowhere at all.
///
/// Two of the six state leaves are conditional and so are witnessed elsewhere rather than
/// faked here: `claims.json` needs a real forge claim
/// (`e2e_trigger_forge::legacy_afkd_prefixed_state_files_are_left_untouched_on_start`
/// asserts it under `state_dir`) and `codex-sessions.json` needs a codex conversation
/// (`app`'s `every_state_file_resolves_under_the_state_dir` pins its resolved path).
///
/// One test covering both families together is what makes it non-vacuous: a resolver that
/// quietly collapsed them would still pass two separate per-family assertions, but cannot
/// pass the cross-family "these are two distinct directories, each holding exactly its own
/// leaves" shape below.
///
/// Then the loop is **closed**: the run the daemon just wrote is read back by a real
/// `afkd trace <service>/<run>` under the same `$HOME`, so the writer and the resolver are
/// observed agreeing on the state dir's `runs/` over one genuine run — not over a planted
/// fixture.
///
/// The service deliberately lives in a package (`forvaltning.stada_cafe`), so the corpus is
/// exercised on a qualified identity, which is the run directory's name verbatim (lang-v2
/// §3.6), not on a bare `foo` placeholder. v2 identifiers are ASCII, so the wide/unicode
/// payload is the command's own output, which the run log and the rendered trace must carry
/// intact.
#[test]
fn a_daemon_writes_its_state_and_runs_into_the_xdg_dirs() {
    let dir = dir_with_config(&main_package(&["forvaltning"], ""));
    write_sibling(
        dir.path(),
        "forvaltning/forvaltning.afkd",
        r#"import "core"; import "core:interval"

stada_cafe :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    if sh("test ! -f done.marker").ok {
      $ echo 'bänke — 全角' ; touch done.marker
    }
  }
}
"#,
    );

    let child = spawn_headless(dir.path(), &[]);
    // Wait for the socket (the state family's live leaf) and the run's own marker, so both
    // families have certainly been written before we look.
    let bound = wait_for(&socket_path(dir.path()), Duration::from_secs(10));
    let ran = wait_for(&dir.path().join("done.marker"), Duration::from_secs(10));
    assert!(bound, "the daemon binds its socket under the state dir");
    assert!(ran, "the service runs at least once");
    // `claims.json` is written by the journal's flush and `status.json` by the reporter, so
    // read the socket-live set before the drain and the rest after it.
    let live: Vec<String> = std::fs::read_dir(state_dir(dir.path()))
        .expect("the state dir exists while the daemon runs")
        .map(|e| {
            e.expect("dir entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert!(
        live.contains(&"sock".to_string()) && live.contains(&"lock".to_string()),
        "the socket and the run lock are live in the state dir: {live:?}"
    );

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert_eq!(
        out.status.code(),
        Some(0),
        "graceful drain exits 0; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Config family: the entry, `daemon.afkd`, with no v1 `afkd.conf` beside it, and
    // nothing of the state family.
    assert!(
        daemon_afkd(dir.path()).is_file() && !config_dir(dir.path()).join("afkd.conf").exists(),
        "~/.config/afkd/daemon.afkd is the entry; no afkd.conf is seeded beside it"
    );
    for stray in ["lock", "status.json", "runs"] {
        assert!(
            !config_dir(dir.path()).join(stray).exists(),
            "`{stray}` does not belong in the config directory"
        );
    }

    // State family: every ADR-0059/0065 leaf the daemon rewrites lives here. The socket is
    // unlinked by the clean drain, so it is asserted live above rather than here.
    for leaf in ["lock", "status.json", "daemon.log"] {
        assert!(
            state_dir(dir.path()).join(leaf).is_file(),
            "`{leaf}` lands in ~/.local/state/afkd; the dir holds {:?}",
            std::fs::read_dir(state_dir(dir.path()))
                .map(|d| d.map(|e| e.unwrap().file_name()).collect::<Vec<_>>())
                .unwrap_or_default()
        );
    }

    // …and the run corpus, the state family's eighth tenant, under the service's qualified
    // identity and nowhere else. `run_logs` reads the same base, so a fold that missed the
    // state dir would return nothing.
    let segment = "forvaltning.stada_cafe";
    assert_eq!(
        runs_root(dir.path()),
        state_dir(dir.path()).join("runs"),
        "the corpus hangs off the state dir, not a family of its own"
    );
    assert!(
        runs_root(dir.path()).join(segment).is_dir(),
        "the run tree lands in ~/.local/state/afkd/runs/{segment}"
    );
    let logs = run_logs(dir.path(), segment);
    assert!(
        logs.iter().any(|p| std::fs::read_to_string(p)
            .map(|body| body.contains("bänke — 全角"))
            .unwrap_or(false)),
        "the run's run.log is readable under the state dir; logs={logs:?}"
    );

    // The resolver half: `afkd trace <service>/<run>` — spelled with the identity the
    // operator types, against the run dir the daemon just minted — finds that run under the SAME
    // state anchor and renders its tree. A writer/resolver disagreement about the family
    // would surface here as "no trace found", which is what makes this more than a second
    // spelling of the assertion above.
    //
    // The guard re-fires every 100ms, so several run dirs exist; pick the one that actually
    // ran the body (existentially, by its own transcript) rather than by index or order.
    let did_work = logs
        .iter()
        .find(|p| {
            std::fs::read_to_string(p)
                .map(|body| body.contains("bänke — 全角"))
                .unwrap_or(false)
        })
        .and_then(|p| p.parent())
        .expect("the run that ran the body left a run dir");
    assert!(
        run_traces(dir.path(), segment).contains(&did_work.join("trace.jsonl")),
        "that run dir also holds its trace.jsonl under the state dir's runs/"
    );
    let run_id = did_work
        .file_name()
        .expect("the run dir has a name")
        .to_string_lossy()
        .into_owned();
    let traced = run_subcommand_args(dir.path(), &["trace", &format!("{segment}/{run_id}")]);
    let rendered = String::from_utf8_lossy(&traced.stdout);
    assert_eq!(
        traced.status.code(),
        Some(0),
        "`afkd trace {segment}/{run_id}` resolves under the state dir; stderr=\n{}",
        String::from_utf8_lossy(&traced.stderr)
    );
    assert!(
        rendered.contains("bänke — 全角"),
        "the rendered tree carries the run's own wide/unicode command:\n{rendered}"
    );

    // …and the retired dotfolder is created nowhere at all (ADR-0075: no fallback read,
    // no migration, no compat shim).
    assert!(
        !dir.path().join(".afkd").exists(),
        "the retired dotfolder is created nowhere"
    );
}

#[test]
fn a_headless_daemon_hosts_the_control_socket_for_afkd_top() {
    // ADR-0060 §4 (amended by ADR-0075): a running daemon always hosts a UDS at
    // `~/.local/state/afkd/sock`
    // (0600), gated on the running flag (this headless run binds it; `validate`/`doctor`
    // never do). A client speaking the part-B JSONL codec attaches — Hello → Welcome with
    // `auth: none` (local trust) — receives the seed snapshot and the live event stream,
    // and a graceful drain unlinks the socket. This drives the real binary, so the whole
    // `run_headless` wiring (bind + broadcasting reporter) is *observed*, not just asserted.
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    let dir = dir_with_config(&main_package(&[], &guarded_service("a")));
    let child = spawn_headless(dir.path(), &[]);

    // The socket appears under afkd's state dir once the daemon is up.
    let socket = socket_path(dir.path());
    let bound = wait_for(&socket, Duration::from_secs(10));
    assert!(bound, "the daemon binds the control socket");
    let mode = std::fs::metadata(&socket).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "the socket is created 0600");
    // The leaf is `sock` and nothing else: ADR-0075 de-stuttered it (the containing
    // directory is now literally named `afkd`), so no file named `afkd.sock` may be
    // created beside it.
    assert!(
        !state_dir(dir.path()).join("afkd.sock").exists(),
        "the daemon creates no file named `afkd.sock`"
    );
    // Nor is the retired dotfolder created anywhere (ADR-0075: no fallback, no migration).
    assert!(
        !dir.path().join(".afkd").exists(),
        "the retired dotfolder is created nowhere"
    );
    // The other operator-facing rendering of the leaf (ADR-0065): the daemon's own transcript
    // records the resolved path it bound.
    assert!(
        wait_for_daemon_log(
            dir.path(),
            &format!("socket bound: path={}", socket.display()),
            1
        ),
        "the daemon log records the bound socket path"
    );

    // Attach and speak the codec: Hello → Welcome(auth none), then the seed snapshot,
    // then the live event stream.
    let stream = UnixStream::connect(&socket).expect("attach to the control socket");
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
    assert!(
        welcome.contains(r#""auth":"none""#),
        "UDS auth is none: {welcome}"
    );

    let mut snapshot = String::new();
    reader.read_line(&mut snapshot).unwrap();
    assert!(
        snapshot.contains(r#""type":"meta""#),
        "a seed snapshot follows the welcome: {snapshot}"
    );
    assert!(
        snapshot.contains(r#""name":"a""#),
        "the snapshot names the configured service: {snapshot}"
    );
    // ADR-0060 §3 / card [D1]: the seed is a *full* dashboard, so it carries the
    // per-service fields the afkd-tui model needs — trigger label + expanded detail —
    // computed from the config app-side, not just the host relaying a name.
    assert!(
        snapshot.contains(r#""trigger_label":"Every 100ms""#),
        "the snapshot carries the trigger label from config: {snapshot}"
    );
    assert!(
        snapshot.contains(r#""trigger_detail":"interval · every 100ms""#),
        "the snapshot carries the expanded trigger detail from config: {snapshot}"
    );
    // ADR-0072: the service `group` (its namespace) rides the wire too. Service `a` is bare
    // (un-namespaced), so its group is the empty string — the top-level, no-bucket render.
    assert!(
        snapshot.contains(r#""group":"""#),
        "the snapshot carries the config-derived service group: {snapshot}"
    );

    // The interval service runs on its own; a live engine event fans out to the client.
    let mut saw_event = false;
    for _ in 0..100 {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        if line.contains(r#""type":"event""#) && line.contains(r#""service":"a""#) {
            saw_event = true;
            break;
        }
    }
    assert!(
        saw_event,
        "a live engine event fans out to the attached client"
    );

    // A graceful drain exits 0 and unlinks the socket (clean-shutdown removal).
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert_eq!(
        out.status.code(),
        Some(0),
        "SIGINT drains → exit 0; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!socket.exists(), "a clean shutdown unlinks the socket");
}

#[test]
fn the_control_socket_follows_afkd_home_not_home() {
    // ADR-0060 §4 + ADR-0075: the socket is `<state dir>/sock`, and with `$AFKD_HOME` set
    // that whole family collapses flat into it — so the leaf sits **directly** in
    // `$AFKD_HOME`, with no `afkd` leaf and no dot-directory. One placement rule, so
    // `systemctl --user` (systemd sets `HOME`) and the packaged system unit
    // (`Environment=AFKD_HOME=/var/lib/afkd`) both work with no code. This is also the
    // standing witness that the socket is keyed by **directory**, not by uid — it runs
    // alongside every other `HOME`-pinned daemon in this suite, under one uid, with no
    // contention.
    let dir = dir_with_config(&main_package(&[], &guarded_service("a")));
    let decoy = tempfile::TempDir::new().expect("decoy home");
    let child = spawn_headless_with_env(
        dir.path(),
        &[],
        &[
            ("HOME", decoy.path().to_str().expect("utf-8 decoy home")),
            ("AFKD_HOME", dir.path().to_str().expect("utf-8 afkd home")),
        ],
    );

    let socket = dir.path().join("sock");
    assert!(
        wait_for(&socket, Duration::from_secs(10)),
        "the daemon binds its socket directly in $AFKD_HOME"
    );
    let mode = std::fs::metadata(&socket).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "the socket is created 0600");
    assert!(
        !dir.path().join("afkd.sock").exists(),
        "the daemon creates no file named `afkd.sock`"
    );
    assert!(
        !dir.path().join(".afkd").exists() && !state_dir(dir.path()).exists(),
        "$AFKD_HOME is used verbatim — no dot-directory, no XDG leaf inside it"
    );
    assert!(
        !socket_path(decoy.path()).exists() && !decoy.path().join("sock").exists(),
        "$HOME is not the anchor when $AFKD_HOME is set"
    );

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert_eq!(
        out.status.code(),
        Some(0),
        "SIGINT drains → exit 0; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!socket.exists(), "a clean shutdown unlinks the socket");
}

#[test]
fn a_headless_daemon_fans_narration_and_tagged_child_output_to_afkd_top() {
    // ADR-0063 + ADR-0059 (as amended by ADR-0068): a running daemon fans afkd's own
    // NARRATION lines out over the control socket as `log` frames, and — the ADR-0068
    // amendment — now ALSO fans the verbatim child firehose, each line tagged with its trace
    // `node`, so `afkd top` can show a run-tree leaf's own output. The ADR-0059 PRIMARY
    // decision is preserved: the child line still stays out of the daemon's own stdout (the
    // journal). A service echoes a marker line on an interval; a client attaches
    // (Hello → Welcome → Snapshot) and reads until it sees BOTH the narration frame and the
    // node-tagged child frame. Drives the real binary, so the whole install_log_broadcast +
    // tap_log_broadcast + BroadcastLogSink wiring (record AND child branches) is *observed*.
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    let dir = dir_with_config(&main_package(
        &[],
        r#"import "core"; import "core:interval"
a :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    $ echo LOG-ON-THE-WIRE
  }
}
"#,
    ));
    let child = spawn_headless(dir.path(), &[]);

    let socket = socket_path(dir.path());
    let bound = wait_for(&socket, Duration::from_secs(10));
    assert!(bound, "the daemon binds the control socket");

    let stream = UnixStream::connect(&socket).expect("attach to the control socket");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    writer
        .write_all(b"{\"afkd\":\"hello\",\"proto\":1}\n")
        .unwrap();
    writer.flush().unwrap();

    // Drive past the Welcome and the seed Snapshot so we are fully attached.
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
        "a seed snapshot follows the welcome: {snapshot}"
    );

    // The interval service runs; its `[RUN] run_cmd: echo …` NARRATION crosses the wire as
    // a `log` frame (the tap on the record branch), and the verbatim child stdout —
    // `[echo] LOG-ON-THE-WIRE` — now ALSO crosses it as a `log` frame carrying a `node` tag
    // (ADR-0068, the tap on the file-only child branch).
    let mut saw_narration = false;
    let mut saw_tagged_child = false;
    for _ in 0..400 {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        if !(line.contains(r#""type":"log""#) && line.contains(r#""service":"a""#)) {
            continue;
        }
        if line.contains(r#""stream":"stderr""#) && line.contains("run_cmd: echo LOG-ON-THE-WIRE") {
            saw_narration = true;
        }
        // The child firehose now fans out — as a stdout-stream frame carrying its node id.
        if line.contains(r#""stream":"stdout""#)
            && line.contains("[echo] LOG-ON-THE-WIRE")
            && line.contains(r#""node":"#)
        {
            saw_tagged_child = true;
        }
        if saw_narration && saw_tagged_child {
            break;
        }
    }

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert!(
        saw_narration,
        "a narration log line fans out to the attached client; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        saw_tagged_child,
        "the child firehose now fans out to afkd top tagged with its node (ADR-0068); stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The preserved ADR-0059 PRIMARY guarantee: the child line still stays OUT of the
    // daemon's own stdout (the journal) — only the narration reaches it there.
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("[echo] LOG-ON-THE-WIRE"),
        "the child firehose stays off the daemon's own stdout/journal (ADR-0059); stdout=\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "SIGINT drains → exit 0; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn daemon_log_records_start_and_exit() {
    // ADR-0065: a running daemon keeps its own transcript at `~/.local/state/afkd/daemon.log`. It
    // names the daemon at start (version) and — above all — records the exit with a reason
    // and an exit code on a clean drain. Drives the real binary, so the whole `run_headless`
    // daemon-log wiring is *observed*.
    let dir = dir_with_config(&main_package(&[], &guarded_service("a")));
    let child = spawn_headless(dir.path(), &[]);
    let ran = wait_for(&dir.path().join("a.marker"), Duration::from_secs(10));
    assert!(ran, "service `a` must run before we drain");

    signal_child(&child, libc::SIGTERM);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert_eq!(out.status.code(), Some(0), "SIGTERM drains → exit 0");

    let log = std::fs::read_to_string(daemon_log(dir.path())).expect("the daemon log exists");
    assert!(
        log.contains("started: version="),
        "the log names the daemon at start: {log}"
    );
    // Daemon-level service lifecycle lands too: service `a` arms at boot.
    assert!(
        log.contains("service a: armed"),
        "the daemon log records service arming: {log}"
    );
    assert!(
        log.contains("exited: reason=graceful code=0"),
        "the exit is recorded with a reason and code: {log}"
    );

    // ADR-0065 (amended): the same records are teed to stdout, where systemd captures them
    // into the journal — today this returned zero. Both the startup records and, above all,
    // the exit reach stdout byte-identically to the file.
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("started: version="),
        "the daemon's start record reaches stdout (→ journal): {stdout}"
    );
    assert!(
        stdout.contains("service a: armed"),
        "the daemon's arming record reaches stdout: {stdout}"
    );
    assert!(
        stdout.contains("exited: reason=graceful code=0"),
        "the exit reason reaches stdout — the criterion this change exists for: {stdout}"
    );
}

#[test]
fn a_manual_service_names_its_trigger_manual_in_the_plan_line() {
    // The startup plan line names each service's trigger the way the language spells it: a
    // `service(manual)` reads `manual trigger`, never the old internal kind `none`, beside an
    // interval service whose line names its own kind. A manual service never runs on its own,
    // so its arming record is the barrier before the drain.
    let hello = r#"hello :: service(manual) {
  work_dir "/tmp"

  on_run(run: core.Run) {
    $ echo hello
  }
}
"#;
    let dir = dir_with_config(&main_package(
        &[],
        &format!("{hello}\n{}", guarded_service("a")),
    ));
    let child = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for_daemon_log(dir.path(), "service hello: armed", 1),
        "service `hello` must arm before we drain"
    );
    signal_child(&child, libc::SIGTERM);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert_eq!(out.status.code(), Some(0), "SIGTERM drains → exit 0");

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout
            .lines()
            .any(|l| l == "hello - manual trigger, in /tmp"),
        "the plan line names the manual trigger `manual`: {stdout}"
    );
    assert!(
        stdout
            .lines()
            .any(|l| l.starts_with("a - interval trigger, in ")),
        "the interval service's plan line names its own kind: {stdout}"
    );
    assert!(
        !stdout.contains("none trigger"),
        "no plan line names the engine's old internal kind: {stdout}"
    );
}

#[test]
fn daemon_records_and_operator_diagnostics_stay_on_disjoint_streams() {
    // ADR-0065 (amended): daemon *records* tee to stdout (→ journal), operator *diagnostics*
    // stay `eprintln!` on stderr. Neither stream carries the other's text, so no diagnostic
    // is doubled onto the journal via the record tee.
    let dir = dir_with_config(&main_package(&[], &guarded_service("a")));
    let child = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&dir.path().join("a.marker"), Duration::from_secs(10)),
        "service `a` must run before we drain"
    );
    signal_child(&child, libc::SIGTERM);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert_eq!(out.status.code(), Some(0), "SIGTERM drains → exit 0");

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    // The record rides stdout, not stderr.
    assert!(
        stdout.contains("started: version="),
        "the start record is on stdout: {stdout}"
    );
    assert!(
        !stderr.contains("started: version="),
        "the record is not also on stderr: {stderr}"
    );
    // The operator diagnostic rides stderr, not stdout — so it is not doubled onto the journal.
    assert!(
        stderr.contains("afkd: supervising"),
        "the operator diagnostic is on stderr: {stderr}"
    );
    assert!(
        !stdout.contains("afkd: supervising"),
        "the operator diagnostic is not doubled onto stdout/journal: {stdout}"
    );
}

#[test]
fn daemon_log_rotates_on_each_start() {
    // ADR-0065: each start rotates the current `daemon.log` to `daemon.log.old` and begins
    // a fresh one, so the current life and the one before it are always on disk. Run→stop
    // twice against the same home and prove `.old` holds the first life (its exit) while
    // `daemon.log` holds the second.
    let dir = dir_with_config(&main_package(&[], &guarded_service("a")));

    // First life: run, run, drain.
    let child = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&dir.path().join("a.marker"), Duration::from_secs(10)),
        "the first life must run"
    );
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert_eq!(out.status.code(), Some(0));
    // Remove the marker so the second life's run is observable too.
    std::fs::remove_file(dir.path().join("a.marker")).unwrap();

    // Second life: its start rotates the first life aside.
    let child = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&dir.path().join("a.marker"), Duration::from_secs(10)),
        "the second life must run"
    );
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert_eq!(out.status.code(), Some(0));

    let old = std::fs::read_to_string(state_dir(dir.path()).join("daemon.log.old"))
        .expect("the rotated previous log exists");
    assert!(
        old.contains("exited: reason=graceful code=0"),
        "the rotated `.old` holds the first life (its exit): {old}"
    );
    let current = std::fs::read_to_string(daemon_log(dir.path())).expect("the current log exists");
    assert!(
        current.contains("started: version="),
        "the fresh `daemon.log` is the second life: {current}"
    );
}

#[test]
fn daemon_log_honors_json_format() {
    // ADR-0065: `--log-format=json` governs `daemon.log` too, not just the service stdout
    // stream — so a Loki shipper reads the same structured records in the file. Every
    // non-empty line is a JSON object tagged `service:"afkd"`.
    let dir = dir_with_config(&main_package(&[], &guarded_service("a")));
    let child = spawn_headless(dir.path(), &["--log-format=json"]);
    let ran = wait_for(&dir.path().join("a.marker"), Duration::from_secs(10));
    assert!(ran, "service `a` must run before we drain");
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert_eq!(out.status.code(), Some(0), "SIGINT drains → exit 0");

    let log = std::fs::read_to_string(daemon_log(dir.path())).expect("the daemon log exists");
    let lines: Vec<&str> = log.lines().filter(|l| !l.is_empty()).collect();
    assert!(!lines.is_empty(), "the json daemon log is non-empty: {log}");
    for line in &lines {
        assert!(
            line.starts_with('{')
                && line.contains(r#""ts":""#)
                && line.contains(r#""service":"afkd""#),
            "every daemon-log line is an afkd JSON record: {line}"
        );
    }
    // The exit record is present in JSON form too.
    assert!(
        lines
            .iter()
            .any(|l| l.contains(r#""message":"exited: reason=graceful code=0""#)),
        "the exit is recorded as a JSON record: {log}"
    );

    // ADR-0065 (amended): the same JSON records are teed to stdout, where a Loki shipper /
    // the journal reads them — the exit record included, matching the file's json form.
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(r#""service":"afkd""#)
            && stdout.contains(r#""message":"exited: reason=graceful code=0""#),
        "the json exit record reaches stdout (→ journal): {stdout}"
    );
}

#[test]
fn a_daemon_quit_call_drains_and_exits_zero() {
    // `daemon.quit()` (ADR-0049) on the headless path drains the supervisor and exits 0 —
    // the same clean-shutdown path a `systemctl stop` takes; the process manager
    // (`Restart=always`) owns the re-launch. No signal is needed: the call itself ends the
    // run.
    let dir = dir_with_config(&main_package(
        &[],
        r#"import "core"; import "core:daemon"; import "core:interval"
r :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    if sh("test ! -f ran.marker").ok {
      $ touch ran.marker
      daemon.quit()
    }
  }
}
"#,
    ));
    let child = spawn_headless(dir.path(), &[]);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert_eq!(
        out.status.code(),
        Some(0),
        "daemon.quit() drains then exits 0; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

// --- the harness no longer leaks daemons: the `Daemon` guard reaps on Drop --------
//
// Every other test in this suite exercises it implicitly — `spawn_headless` hands
// back a `Daemon`, so a panicking assertion anywhere already reaps its daemon on
// unwind.

#[test]
fn a_panicking_test_reaps_its_daemon_no_orphan() {
    // The criterion that matters. A test that spawns a daemon and then PANICS must
    // still leave no orphan, because `Daemon`'s `Drop` runs on unwind — and a *failing*
    // test is precisely the one that leaked before this guard existed. Spawn inside a
    // `catch_unwind`, record the pid, wait for a run (the daemon is truly up), then panic
    // so the guard drops mid-unwind, and afterwards assert the pid is gone.
    let dir = dir_with_config(&main_package(&[], &guarded_service("a")));
    let pid_slot: Mutex<Option<u32>> = Mutex::new(None);

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let child = spawn_headless(dir.path(), &[]);
        *pid_slot.lock().unwrap() = Some(child.id());
        assert!(
            wait_for(&dir.path().join("a.marker"), Duration::from_secs(10)),
            "the daemon must run before we panic"
        );
        panic!("deliberate panic — exercises the guard's Drop on unwind");
        // `child` (a `Daemon`) drops here during unwind → kill + reap.
    }));
    assert!(result.is_err(), "the closure panicked as intended");

    let pid = pid_slot.lock().unwrap().expect("daemon pid recorded") as i32;
    // The guard reaped it (a `wait`, not just a `kill`), so the pid is fully gone —
    // `kill(pid, 0)` → ESRCH — within a short budget.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while pid_present(pid) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !pid_present(pid),
        "the panicking test's daemon (pid {pid}) outlived the unwind — the guard did not reap it"
    );
}

#[test]
fn dropping_the_guard_takes_the_daemons_children_with_it() {
    // A killed daemon takes its own children down too. A guarded run records the
    // shell's pid then `exec`s a long `sleep` that ignores the stop token, so it holds the
    // graceful drain open and forces the guard's SECOND interrupt (→ `kill_all` over the
    // child's own process group). We spawn, capture that grandchild pid, then DROP the
    // guard (no manual signals) and assert the grandchild is gone.
    let dir = dir_with_config(&main_package(
        &[],
        r#"import "core"; import "core:interval"
worker :: service(interval) {
  every 200ms

  on_run(run: core.Run) {
    if sh("test ! -f started.marker").ok {
      $ touch started.marker
      $ echo $$ > child.pid; exec sleep 300
    }
  }
}
"#,
    ));
    let child = spawn_headless(dir.path(), &[]);
    let pidfile = dir.path().join("child.pid");
    assert!(
        wait_for(&pidfile, Duration::from_secs(10)),
        "the in-flight child never recorded its pid"
    );
    let grandchild: i32 = read_trimmed(dir.path(), "child.pid")
        .parse()
        .expect("child.pid is a number");
    assert!(
        proc_live(grandchild),
        "the grandchild should be alive before the drop"
    );

    // Drop the guard: its `Drop` escalates 1st→2nd SIGINT, driving the daemon's forced
    // `kill_all` down through the child's process group.
    drop(child);

    // The grandchild is reparented to init and reaped there, so poll `/proc` for gone
    // (missing or `Z`) rather than `kill(pid, 0)` (a lingering zombie still answers that).
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while proc_live(grandchild) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !proc_live(grandchild),
        "dropping the guard must tear down the daemon's in-flight child (pid {grandchild})"
    );
}
