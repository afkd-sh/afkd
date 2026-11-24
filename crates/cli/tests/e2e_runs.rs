//!
//! It also pins how a run that panics lists: failed, with its trace and `run.log`, through a
//! debug-only test seam.
//!
//! The sibling of `e2e_status.rs` — same two-home prologue, same `daemon_with` /
//! `free_loopback_port` / `wait_for_log` barriers, no PTY: `runs` has no terminal, so the
//! observables are the process's own stdout/stderr and its exit code.
//!
//! ## Why the pair is scraped rather than written down
//!
//! The command's whole promise is that the `SERVICE` and `RUN` cells it prints concatenate into
//! the `<service>/<run>` argument `afkd trace` takes. A test that hand-wrote that pair would
//! prove nothing about the *printer* — so every trace case below reads the two cells back out
//! of the rendered row and feeds exactly those bytes to a real `afkd trace`. A renderer that
//! elided a cell, re-spelled a segment, or reordered the columns fails there.
//!
//! ## Why the fixture runs exactly once, then stops
//!
//! The listing must not grow between the barrier and the assertion, and a repeating trigger
//! cannot give that: every run mints another run dir. So the fixture arms an `every 1h`
//! interval (which settles idle and never runs on its own) and is run **once** by
//! `afkd run`, which freezes the corpus at exactly one run across the read.
//!
//! The one exception is the same-second case: its fixture fails every run on purpose and is
//! run in pairs, round after round, until one pair falls in one wall-clock second. Each run
//! is awaited in `status.json` before the next starts, so the corpus is still frozen across
//! every read.

use std::time::Duration;

use crate::common::*;

/// A generous bounded budget for every on-disk / process wait, matching `e2e_status.rs`: a
/// never-satisfied predicate fails loudly well before the test binary's own timeout.
const BUDGET: Duration = Duration::from_secs(10);

/// The service the fixtures run — **qualified**, as the daemon really knows one, so the name
/// survives the argv, the wire and the listing in one piece.
const SVC: &str = "lunchbox.develop";

/// Its on-disk segment: the spelling the `SERVICE` column prints, since `name_segment` is not
/// reversible and the listing has no config to decode against. A v2 identity is already
/// `pkg.name`, so the two spell alike; the tests still read the column through this name.
const SEGMENT: &str = "lunchbox.develop";

/// The one command the run executes, and so the label its persisted tree carries — the
/// needle that proves a traced run is *this* run rather than any tree at all.
const RUN_CMD: &str = "sleep 0.05";

/// The command the failing fixture's run executes: it exits 1, and its label is the needle
/// that proves a traced run is one of that fixture's.
const FAIL_CMD: &str = "test -e lunchbox-missing";

/// Starts a daemon on a fresh home holding the tree `main` + `packages` ([`dir_with_tree`]), and
/// waits for its control socket.
fn daemon_with(main: &str, packages: &[(&str, &str)]) -> (tempfile::TempDir, Daemon) {
    daemon_with_env(main, packages, &[])
}

/// Like [`daemon_with`], with each `(name, value)` of `env` set on the daemon.
fn daemon_with_env(
    main: &str,
    packages: &[(&str, &str)],
    env: &[(&str, &str)],
) -> (tempfile::TempDir, Daemon) {
    let dir = dir_with_tree(main, packages);
    let daemon = spawn_headless_with_env(dir.path(), &[], env);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );
    (dir, daemon)
}

/// Runs one `afkd` invocation from `dir` and returns `(exit code, stdout, stderr)`. Each
/// invocation is its own process — that *is* the surface under test.
fn afkd(dir: &std::path::Path, args: &[&str]) -> (Option<i32>, String, String) {
    let out = run_subcommand_args_with_env(dir, args, &[]);
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).trim_end().to_owned(),
        String::from_utf8_lossy(&out.stderr).trim_end().to_owned(),
    )
}

/// The daemon's transcript so far.
fn log(dir: &std::path::Path) -> String {
    std::fs::read_to_string(daemon_log(dir)).unwrap_or_default()
}

/// Polls the daemon's transcript until `needle` appears, up to [`BUDGET`].
fn wait_for_log(dir: &std::path::Path, needle: &str) -> bool {
    let deadline = std::time::Instant::now() + BUDGET;
    loop {
        if log(dir).contains(needle) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Polls the daemon's `status.json` until `needle` appears, up to [`BUDGET`].
fn wait_for_status(dir: &std::path::Path, needle: &str) -> bool {
    let path = state_dir(dir).join("status.json");
    let deadline = std::time::Instant::now() + BUDGET;
    loop {
        if std::fs::read_to_string(&path)
            .unwrap_or_default()
            .contains(needle)
        {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A free loopback port, taken by binding `:0` and releasing it (the `e2e_top.rs` idiom).
fn free_loopback_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
    let port = listener.local_addr().expect("local_addr").port();
    drop(listener);
    port
}

/// The one-run fixture: a TCP endpoint in `main`, and one autostart service `develop` in the
/// `lunchbox` package on an hour-long interval (so it arms, settles idle and never runs by
/// itself). The literal `password nil` is the endpoint's explicit auth opt-out (ADR-0060
/// §6): without it a TCP `listen` is fail-closed and never binds at all.
fn one_run_daemon(port: u16) -> (tempfile::TempDir, Daemon) {
    daemon_with(
        &format!(
            "daemon {{
  listen   \"127.0.0.1:{port}\"\n  password nil\n}}\n"
        ),
        &[(
            "lunchbox",
            &format!(
                r#"import "afkd"; import "svc:interval"
develop :: service(interval) {{
  every     1h
  keep_runs always

  on_run proc(run: afkd.Run) {{
    $ {RUN_CMD}
  }}
}}
"#
            ),
        )],
    )
}

/// The failing fixture: [`one_run_daemon`]'s endpoint and hour-long interval, but every run
/// fails, and its runs are kept only then (`keep_runs on_fail`, the default, written out): a
/// run's live dir is minted under the ephemeral root and a failed one moved onto the run
/// corpus at run end.
fn failing_daemon(port: u16) -> (tempfile::TempDir, Daemon) {
    daemon_with(
        &format!(
            "daemon {{
  listen   \"127.0.0.1:{port}\"\n  password nil\n}}\n"
        ),
        &[(
            "lunchbox",
            &format!(
                r#"import "afkd"; import "svc:interval"
develop :: service(interval) {{
  every     1h
  keep_runs on_fail

  on_run proc(run: afkd.Run) {{
    $ {FAIL_CMD}
  }}
}}
"#
            ),
        )],
    )
}

/// Brings the fixture to its quiesced state: armed, ran exactly once, its run persisted. The
/// prologue of every case below.
fn run_service_once(dir: &std::path::Path) {
    assert!(
        wait_for_log(dir, &format!("service {SVC}: armed")),
        "the service never armed; log=\n{}",
        log(dir)
    );
    let (code, out, err) = afkd(dir, &["run", SVC]);
    assert_eq!(code, Some(0), "the run was declined; stdout={out}\n{err}");
    // The barrier is the listing itself: poll the very command under test until the run it must
    // list is on disk **and settled**. Exit 0 alone is too early — a run that has not ended yet
    // lists as `unfinished`, which is correct behaviour and a moving target for the assertions
    // below.
    let deadline = std::time::Instant::now() + BUDGET;
    loop {
        let (code, out, _) = afkd(dir, &["runs", SVC]);
        if code == Some(0)
            && out
                .lines()
                .next_back()
                .is_some_and(|row| row.ends_with("ok"))
        {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the run never settled in the run corpus; listing=\n{out}\nlog=\n{}",
            log(dir)
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Drains the daemon and asserts it exited cleanly — the teardown every case ends with.
fn drain(daemon: Daemon) {
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly after the run listings; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The `(service, run)` cells of the first row naming `SEGMENT`, read back out of the rendered
/// table — the scrape that makes the trace cases non-vacuous. The header is skipped by name,
/// not by index, so an added endpoint line does not shift it.
fn scrape_pair(stdout: &str) -> (String, String) {
    let row = stdout
        .lines()
        .find(|line| line.split_whitespace().next() == Some(SEGMENT))
        .unwrap_or_else(|| panic!("no row names {SEGMENT}; stdout=\n{stdout}"));
    let mut cells = row.split_whitespace();
    let service = cells.next().expect("the SERVICE cell").to_owned();
    let run = cells.next().expect("the RUN cell").to_owned();
    (service, run)
}

/// The `(service, run)` cells of every row naming `SEGMENT`, in listing order.
fn scrape_pairs(stdout: &str) -> Vec<(String, String)> {
    stdout
        .lines()
        .filter(|line| line.split_whitespace().next() == Some(SEGMENT))
        .map(scrape_pair)
        .collect()
}

// --- the printed pair is a `trace` argument, on both transports ---------------------------

#[test]
fn a_listed_pair_is_a_trace_argument() {
    let port = free_loopback_port();
    let (dir, daemon) = one_run_daemon(port);
    run_service_once(dir.path());

    let (_, out, _) = afkd(dir.path(), &["runs", SVC]);
    let (service, run) = scrape_pair(&out);
    let pair = format!("{service}/{run}");

    // Exactly the bytes the table printed, handed to a real `afkd trace`.
    let (code, tree, err) = afkd(dir.path(), &["trace", &pair]);
    assert_eq!(
        code,
        Some(0),
        "the listed pair `{pair}` did not resolve; stderr=\n{err}"
    );
    assert!(
        tree.contains(RUN_CMD),
        "the traced run is not the listed one; tree=\n{tree}"
    );

    drain(daemon);
}

#[test]
fn a_closed_stdout_ends_the_listing_and_the_tree_quietly() {
    let port = free_loopback_port();
    let (dir, daemon) = one_run_daemon(port);
    run_service_once(dir.path());
    let (_, out, _) = afkd(dir.path(), &["runs", SVC]);
    let (service, run) = scrape_pair(&out);
    let pair = format!("{service}/{run}");

    for args in [&["runs", SVC][..], &["trace", pair.as_str()]] {
        let closed = run_with_stdout(dir.path(), args, b"", closed_stdout());
        let err = String::from_utf8_lossy(&closed.stderr);
        assert_eq!(
            closed.status.code(),
            Some(0),
            "afkd {args:?} on a closed stdout:\n{err}"
        );
        assert_eq!(err, "", "afkd {args:?} says nothing about a closed stdout");
    }

    drain(daemon);
}

#[test]
fn a_remotely_listed_pair_is_a_trace_argument() {
    let port = free_loopback_port();
    let (dir, daemon) = one_run_daemon(port);
    run_service_once(dir.path());

    // A second home: no daemon, no corpus of its own — so every cell below can only have
    // crossed the wire.
    let client = client_home();
    let endpoint = format!("127.0.0.1:{port}");
    let (code, out, err) = afkd(client.path(), &[&format!("@{endpoint}"), "runs", SVC]);
    assert_eq!(code, Some(0), "a reachable daemon exits 0; stderr=\n{err}");
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(
        lines.len(),
        3,
        "one endpoint line + header + one run; stdout=\n{out}"
    );
    assert_eq!(
        lines[0],
        format!("afkd@{endpoint}: 1 run across 1 service"),
        "the endpoint line names the daemon that answered"
    );
    assert!(lines[1].starts_with("SERVICE"), "{:?}", lines[1]);

    // The target is position-free, so this is the same invocation written the other way.
    let (code, reordered, _) = afkd(client.path(), &["runs", &format!("@{endpoint}"), SVC]);
    assert_eq!(code, Some(0));
    assert_eq!(scrape_pair(&reordered), scrape_pair(&out));

    // The remote leg: the pair that crossed the socket is a `trace` argument on the host
    // whose disk the run is on. (`trace` itself is offline and local — ADR-0079 §2b's non-goal
    // — so the listing is what travels, not the tree.)
    let (service, run) = scrape_pair(&out);
    let pair = format!("{service}/{run}");
    let (code, tree, err) = afkd(dir.path(), &["trace", &pair]);
    assert_eq!(
        code,
        Some(0),
        "the remotely listed pair `{pair}` did not resolve; stderr=\n{err}"
    );
    assert!(
        tree.contains(RUN_CMD),
        "the traced run is not the listed one; tree=\n{tree}"
    );

    // The remote listing names the same run the daemon's own host lists.
    let (_, local, _) = afkd(dir.path(), &["runs", SVC]);
    assert_eq!(scrape_pair(&local), (service, run));

    drain(daemon);
}

// --- runs in one second are listed and traced apart ----------------------------------------

/// Two failed runs in one second each keep a run dir of their own. The first run's live dir
/// is gone from temp by the time the second mints its name, so a name probed only there is
/// free again, and the second run's kept copy would land in the first's dir: the listing
/// would show one failed run where `status.json` counts two. Real time cannot be pinned in
/// the daemon, so each round starts just past a second boundary and the rounds go on until
/// one pair shares a second; a round that straddles one still checks the listing.
#[test]
fn two_failed_runs_in_one_second_are_listed_and_traced_apart() {
    let port = free_loopback_port();
    let (home, daemon) = failing_daemon(port);
    let dir = home.path();
    assert!(
        wait_for_log(dir, &format!("service {SVC}: armed")),
        "the service never armed; log=\n{}",
        log(dir)
    );

    let mut same_second = false;
    for round in 1..=5 {
        let past = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_millis();
        std::thread::sleep(Duration::from_millis(u64::from(1020 - past)));
        for failures in [2 * round - 1, 2 * round] {
            let (code, out, err) = afkd(dir, &["run", SVC]);
            assert_eq!(code, Some(0), "the run was declined; stdout={out}\n{err}");
            assert!(
                wait_for_status(dir, &format!(r#""failures": {failures},"#)),
                "run {failures} never failed; log=\n{}",
                log(dir)
            );
        }

        let (code, out, err) = afkd(dir, &["runs", SVC]);
        assert_eq!(code, Some(0), "the listing failed; stderr=\n{err}");
        let pairs = scrape_pairs(&out);
        let failed = out
            .lines()
            .filter(|line| line.split_whitespace().next() == Some(SEGMENT))
            .filter(|line| line.ends_with("failed"))
            .count();
        assert_eq!(
            (pairs.len(), failed),
            (2 * round, 2 * round),
            "every failed run is listed, and as failed; listing=\n{out}\nstatus=\n{}",
            std::fs::read_to_string(state_dir(dir).join("status.json")).unwrap_or_default()
        );
        for (service, run) in &pairs {
            let pair = format!("{service}/{run}");
            let (code, tree, err) = afkd(dir, &["trace", &pair]);
            assert_eq!(
                code,
                Some(0),
                "the listed pair `{pair}` did not resolve; stderr=\n{err}"
            );
            assert!(
                tree.contains(FAIL_CMD),
                "the traced run is not the listed one; tree=\n{tree}"
            );
        }
        let mut listed: Vec<&str> = pairs.iter().map(|(_, run)| run.as_str()).collect();
        listed.sort_unstable();
        let mut kept: Vec<String> = std::fs::read_dir(runs_root(dir).join(SEGMENT))
            .expect("the run corpus holds the service's kept runs")
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        kept.sort_unstable();
        assert_eq!(
            kept, listed,
            "each listed run id names the dir it was kept in"
        );

        // `<yymmdd>-<hhmmss>` and its `-<ms>` fallback: the two runs shared a second.
        same_second = listed
            .iter()
            .any(|a| listed.iter().any(|b| b.starts_with(&format!("{a}-"))));
        if same_second {
            break;
        }
    }
    assert!(
        same_second,
        "no round put two runs in one second; listing=\n{}",
        afkd(dir, &["runs", SVC]).1
    );

    drain(daemon);
}

// --- a run that panics is a failed run --------------------------------------------------

/// A run that panics, through `AFKD_TEST_PANIC_RUN` (a debug build's seam, so `cargo test
/// --release` has no way to make one), is a failed run: listed `failed`, its trace closed and
/// its `run.log` naming the panic, counted under `fail`, and the service keeps polling, so a
/// second run panics too and `on_stop` runs only on the drain. Uncaught, the run was never
/// reported and its dir held only an empty `run.log`, so `afkd runs` could not list it.
#[cfg(debug_assertions)]
#[test]
fn a_panicking_run_lists_failed_with_its_trace_and_run_log() {
    let reason = format!("panicked: a test panic in a run of {SVC}");
    let (dir, daemon) = daemon_with_env(
        "",
        &[(
            "lunchbox",
            r#"import "afkd"; import "svc:interval"
develop :: service(interval) {
  every 1h

  on_start proc() {
    $ touch started
  }

  on_run proc(run: afkd.Run) {
    $ echo never reached
  }

  on_stop proc() {
    $ touch cleaned-up
  }
}
"#,
        )],
        &[("AFKD_TEST_PANIC_RUN", SVC)],
    );
    let home = dir.path();
    // Armed: the seam spared `on_start`, whose panic would have crashed the service.
    assert!(
        wait_for_log(home, &format!("service {SVC}: armed")),
        "the service never armed; log=\n{}",
        log(home)
    );

    // Polls the listing until it holds `count` runs, all `failed`.
    let failed_runs = |count: usize| {
        let deadline = std::time::Instant::now() + BUDGET;
        loop {
            let (code, out, _) = afkd(home, &["runs", SVC]);
            let rows: Vec<&str> = out
                .lines()
                .filter(|line| line.split_whitespace().next() == Some(SEGMENT))
                .collect();
            if code == Some(0)
                && rows.len() == count
                && rows.iter().all(|row| row.ends_with("failed"))
            {
                return out;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the listing never held {count} failed runs; listing=\n{out}\nlog=\n{}",
                log(home)
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    // Polls `status.json` until the service has folded `failures` failed runs, and returns
    // its entry.
    let folded = |failures: u64| {
        let path = state_dir(home).join("status.json");
        let deadline = std::time::Instant::now() + BUDGET;
        loop {
            let json = std::fs::read_to_string(&path).unwrap_or_default();
            let service = serde_json::from_str::<serde_json::Value>(&json)
                .ok()
                .and_then(|doc| {
                    doc["services"]
                        .as_array()?
                        .iter()
                        .find(|s| s["name"] == SVC)
                        .cloned()
                });
            if let Some(service) = service.filter(|s| s["failures"] == failures) {
                return service;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the failed run never folded into the snapshot; status.json=\n{json}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };

    let (code, out, err) = afkd(home, &["run", SVC]);
    assert_eq!(code, Some(0), "the run was declined; stdout={out}\n{err}");
    let listing = failed_runs(1);
    let (service, run) = scrape_pair(&listing);

    let run_dir = runs_root(home).join(&service).join(&run);
    let trace = std::fs::read_to_string(run_dir.join("trace.jsonl"))
        .unwrap_or_else(|e| panic!("the failed run kept no trace at {}: {e}", run_dir.display()));
    let lines: Vec<&str> = trace.lines().collect();
    // The run is rooted at the slot it runs, and the panic is the run's own failure, said
    // once in the trace: it opened no step, so it holds no node.
    assert_eq!(lines[0], r#"{"ev":"began","root":"on_run"}"#, "{trace}");
    assert!(
        lines[lines.len() - 1].starts_with(r#"{"ev":"ended","outcome":"failed""#),
        "the trace closes failed: {trace}"
    );
    let failed: Vec<&&str> = lines
        .iter()
        .filter(|line| line.starts_with(r#"{"ev":"failed""#))
        .collect();
    assert_eq!(
        failed,
        [&format!(r#"{{"ev":"failed","id":null,"error":"{reason}"}}"#).as_str()],
        "{trace}"
    );
    assert!(!trace.contains(r#""ev":"opened""#), "{trace}");
    let run_log = std::fs::read_to_string(run_dir.join("run.log")).expect("the run's run.log");
    // The tree of the run: its root line, and the panic one level under it.
    assert!(
        run_log
            .lines()
            .any(|line| line.ends_with(&format!("[{SVC}] on_run")))
            && run_log
                .lines()
                .any(|line| line.ends_with(&format!("[{SVC}]   ✗ on_run failed: {reason}"))),
        "run.log names the panic: {run_log}"
    );
    assert!(
        !trace.contains("never reached") && !run_log.contains("never reached"),
        "the run panicked before its body; trace=\n{trace}\nrun.log=\n{run_log}"
    );

    // The listed pair is a `trace` argument. The run took no step, so its tree is its root
    // and its panic one level under it: the lines of `run.log`, without stamp and label.
    let (code, tree, err) = afkd(home, &["trace", &format!("{service}/{run}")]);
    assert_eq!(
        code,
        Some(0),
        "the failed run did not trace; stderr=\n{err}"
    );
    assert_eq!(tree, format!("on_run\n  ✗ on_run failed: {reason}"));

    // Counted under `fail`, with the panic as its last error.
    let entry = folded(1);
    assert_eq!(entry["runs"], 0, "{entry}");
    assert_eq!(entry["last_error"], reason.as_str(), "{entry}");
    assert_eq!(entry["last_run"]["outcome"], "failed", "{entry}");
    let (code, status, err) = afkd(home, &["status"]);
    assert_eq!(code, Some(0), "status failed; stderr=\n{err}");
    let line = status
        .lines()
        .find(|line| line.contains(SVC))
        .unwrap_or_else(|| panic!("no status line names {SVC}; stdout=\n{status}"));
    assert!(
        line.contains("runs 0") && line.contains("fail 1"),
        "the panic counts under fail: {line:?}"
    );
    assert!(
        !line.contains("crashed"),
        "the service is not crashed: {line:?}"
    );

    // The service keeps polling: a second run is admitted and fails the same way, and
    // `on_stop` has not run, as it would have after a crash. It starts in a later second, so
    // its run id is a natural `<yymmdd>-<hhmmss>` name of its own.
    std::thread::sleep(Duration::from_millis(1100));
    let (code, out, err) = afkd(home, &["run", SVC]);
    assert_eq!(
        code,
        Some(0),
        "the second run was declined; stdout={out}\n{err}"
    );
    failed_runs(2);
    assert_eq!(folded(2)["runs"], 0);
    assert!(
        !home.join("cleaned-up").exists(),
        "on_stop ran before the drain, so the service went down"
    );

    drain(daemon);
    assert!(home.join("started").exists(), "on_start ran");
    assert!(home.join("cleaned-up").exists(), "on_stop ran on the drain");
}

// --- a run names itself as `afkd trace` takes it ---------------------------------------------

/// The file each run of [`named_runs_daemon`] adds its line to, in the daemon's work dir.
const WRITTEN: &str = "written";

/// Two services, `develop` and `staging`, of one copy each in the `lunchbox` package on
/// [`one_run_daemon`]'s hour-long interval, every run kept, each run adding to [`WRITTEN`] the line
/// its `run` names it by: its machine, service, copy and id.
fn named_runs_daemon() -> (tempfile::TempDir, Daemon) {
    let service = |name: &str| {
        format!(
            r##"{name} :: service(interval) {{
  every     1h
  instances n(1)
  keep_runs always

  on_run proc(run: afkd.Run) {{
    line := "#{{run.machine}} #{{run.service}} #{{run.instance}} #{{run.id}}\n"
    match fs.append_file("{WRITTEN}", line) {{
      .Ok(_) => {{ }}
      .Err(err) => fail(err.message)
    }}
    $ {RUN_CMD}
  }}
}}
"##
        )
    };
    daemon_with(
        "",
        &[(
            "lunchbox",
            &format!(
                "import \"afkd\"; import \"std:fs\"; import \"svc:interval\"\n{}\n{}",
                service("develop"),
                service("staging")
            ),
        )],
    )
}

/// Each of two services writes `run.machine`, `run.service`, `run.instance` and `run.id` from
/// `on_run`, and the service and id it wrote are the `afkd trace` argument that finds the run.
#[test]
fn a_runs_machine_service_instance_and_id_name_it_to_afkd_trace() {
    let (dir, daemon) = named_runs_daemon();
    let home = dir.path();
    let copies = ["lunchbox.develop", "lunchbox.staging"].map(str::to_owned);
    for copy in &copies {
        assert!(
            wait_for_log(home, &format!("service {copy}: armed")),
            "{copy} never armed; log=\n{}",
            log(home)
        );
    }
    for copy in &copies {
        let (code, out, err) = afkd(home, &["run", copy]);
        assert_eq!(code, Some(0), "the run was declined; stdout={out}\n{err}");
        // Settled: the run is listed ok, so its line is written and its trace closed.
        let deadline = std::time::Instant::now() + BUDGET;
        loop {
            let (code, out, _) = afkd(home, &["runs", copy]);
            if code == Some(0) && out.lines().any(|row| row.ends_with("ok")) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the run of {copy} never settled; listing=\n{out}\nlog=\n{}",
                log(home)
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    let written = std::fs::read_to_string(home.join(WRITTEN)).expect("the runs wrote their lines");
    let hostname = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .expect("read the kernel's hostname")
        .trim()
        .to_owned();
    let lines: Vec<&str> = written.lines().collect();
    assert_eq!(lines.len(), 2, "one line per run; written=\n{written}");
    for (line, copy) in lines.iter().zip(&copies) {
        let fields: Vec<&str> = line.split(' ').collect();
        let [machine, service, instance, id] = fields[..] else {
            panic!("a line is four words: {line:?}");
        };
        // A machine that has joined no organization is its hostname.
        assert_eq!(machine, hostname, "{line:?}");
        assert_eq!(service, copy, "{line:?}");
        assert_eq!(instance, "0", "{line:?}");

        // The written words, handed to a real `afkd trace`.
        let pair = format!("{service}/{id}");
        let (code, tree, err) = afkd(home, &["trace", &pair]);
        assert_eq!(
            code,
            Some(0),
            "the written pair `{pair}` did not resolve; stderr=\n{err}"
        );
        assert!(
            tree.contains(RUN_CMD),
            "the traced run is not the one that wrote `{line}`; tree=\n{tree}"
        );
    }

    drain(daemon);
}

// --- a run's `instance` is its copy's string -------------------------------------------------

/// `accounts`, an `each(["a", "a", "b"])`, and `pool`, an `n(2)`, on a machine of their own: each
/// run appends what `run.service`, `run.instance` and `$AFKD_INSTANCE` read to `read`, then holds
/// until the file `release` exists, so the pool grows to its two copies and every copy stays busy.
#[test]
fn each_copies_read_their_string_and_pool_copies_their_index() {
    let dir = dir_with_config(
        r#"import "afkd"; import "svc:interval"

accounts :: service(interval) {
  every     200ms
  instances each(["a", "a", "b"])

  on_run proc(run: afkd.Run) {
    $ sh -c 'echo $0 $1 $AFKD_INSTANCE >> read; while [ ! -f release ]; do sleep 0.05; done' #{run.service} #{run.instance}
  }
}

pool :: service(interval) {
  every     200ms
  instances n(2)

  on_run proc(run: afkd.Run) {
    $ sh -c 'echo $0 $1 $AFKD_INSTANCE >> read; while [ ! -f release ]; do sleep 0.05; done' #{run.service} #{run.instance}
  }
}
"#,
    );
    let home = dir.path();
    let daemon = spawn_headless(home, &[]);
    assert!(
        wait_for(&socket_path(home), BUDGET),
        "the daemon never bound its control socket"
    );

    // Three copies of `accounts` and the pool's two each write a line, and no copy writes a
    // second while it holds.
    let read = |home: &std::path::Path| -> Vec<String> {
        std::fs::read_to_string(home.join("read"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    };
    let deadline = std::time::Instant::now() + BUDGET;
    while read(home).len() < 5 {
        assert!(
            std::time::Instant::now() < deadline,
            "the copies never all ran; read=\n{:?}\nlog=\n{}",
            read(home),
            log(home)
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut seen = read(home);
    seen.sort();
    assert_eq!(
        seen,
        [
            "accounts.0 a a",
            "accounts.1 a a",
            "accounts.2 b b",
            "pool.0 0 0",
            "pool.1 1 1"
        ],
        "log=\n{}",
        log(home)
    );

    std::fs::write(home.join("release"), "").expect("release the copies");
    drain(daemon);
}
