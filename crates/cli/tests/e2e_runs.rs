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

mod common;

use std::time::Duration;

use common::*;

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

/// Start a daemon on a fresh home holding the tree `main` + `packages` ([`dir_with_tree`]), and
/// wait for its control socket.
fn daemon_with(main: &str, packages: &[(&str, &str)]) -> (tempfile::TempDir, Daemon) {
    let dir = dir_with_tree(main, packages);
    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );
    (dir, daemon)
}

/// Run one `afkd` invocation from `dir` and return `(exit code, stdout, stderr)`. Each
/// invocation is its own process — that *is* the surface under test.
fn afkd(dir: &std::path::Path, args: &[&str]) -> (Option<i32>, String, String) {
    let out = run_subcommand_args_with_env(dir, args, &[]);
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).trim_end().to_string(),
        String::from_utf8_lossy(&out.stderr).trim_end().to_string(),
    )
}

/// The **last** stderr line of an invocation — the diagnostic itself. `runs` reads the
/// client's `top.afkd` defaults exactly as `status` and `top` do, but that read is quiet: this
/// fixture's `password nil` warning belongs to the config commands, so the diagnostic is the
/// only line today, and reading the last one keeps the assertion on the reason.
fn reason(stderr: &str) -> &str {
    stderr.lines().next_back().unwrap_or_default()
}

/// The daemon's transcript so far.
fn log(dir: &std::path::Path) -> String {
    std::fs::read_to_string(daemon_log(dir)).unwrap_or_default()
}

/// Poll the daemon's transcript until `needle` appears, up to [`BUDGET`].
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
                r#"import "core"; import "core:interval"
develop :: service(interval) {{
  every 1h

  on_run(run: core.Run) {{
    $ {RUN_CMD}
  }}
}}
"#
            ),
        )],
    )
}

/// Bring the fixture to its quiesced state: armed, ran exactly once, its run persisted. The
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

/// Drain the daemon and assert it exited cleanly — the teardown every case ends with.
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
    let service = cells.next().expect("the SERVICE cell").to_string();
    let run = cells.next().expect("the RUN cell").to_string();
    (service, run)
}

// --- List, narrow, refuse an unknown service ---------------------------------------

#[test]
fn runs_lists_narrows_and_refuses_an_unknown_service() {
    let port = free_loopback_port();
    let (dir, daemon) = one_run_daemon(port);
    run_service_once(dir.path());

    // Bare: every service with a corpus, under the documented header.
    let (code, out, err) = afkd(dir.path(), &["runs"]);
    assert_eq!(code, Some(0), "a corpus with a run exits 0; stderr=\n{err}");
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 2, "one header + one run; stdout=\n{out}");
    assert!(
        lines[0].starts_with("SERVICE") && lines[0].ends_with("OUTCOME"),
        "the column header: {:?}",
        lines[0]
    );
    for column in ["RUN", "WHEN", "TOOK", "OUTCOME"] {
        assert!(lines[0].contains(column), "{:?}", lines[0]);
    }
    // The `SERVICE` column is the on-disk segment, and the row reads as a finished, successful
    // run of a real run.
    assert!(lines[1].starts_with(SEGMENT), "{:?}", lines[1]);
    assert!(lines[1].contains(" ago"), "{:?}", lines[1]);
    assert!(lines[1].ends_with("ok"), "{:?}", lines[1]);

    // Narrowed, by the name the operator knows and by the segment the table printed: one query.
    let (code, narrowed, err) = afkd(dir.path(), &["runs", SVC]);
    assert_eq!(code, Some(0), "stderr=\n{err}");
    assert_eq!(narrowed.lines().count(), 2, "stdout=\n{narrowed}");
    assert_eq!(scrape_pair(&narrowed), scrape_pair(&out));
    let (code, by_segment, _) = afkd(dir.path(), &["runs", SEGMENT]);
    assert_eq!(code, Some(0));
    assert_eq!(scrape_pair(&by_segment), scrape_pair(&narrowed));

    // An unknown service is a reason on stderr and exit 1, never an empty table.
    let (code, out, err) = afkd(dir.path(), &["runs", "lunchbox.absent"]);
    assert_eq!(code, Some(1), "an unknown service exits 1; stdout=\n{out}");
    assert!(out.is_empty(), "nothing is printed to stdout: {out:?}");
    assert!(
        reason(&err).starts_with("afkd runs: no runs recorded for lunchbox.absent"),
        "the reason names the service as typed: {err:?}"
    );

    drain(daemon);
}

/// One corpus, every spelling: a name's identity ignores case, so `afkd runs` and
/// `afkd trace` reach the very same run dir whether the operand is the qualified name (which is
/// also the on-disk segment), shouted, or title-cased. Driven against a real daemon's real corpus,
/// because the point is that the *writer* and the *readers* fold identically — a reader that
/// folded differently would list nothing and be indistinguishable from an empty corpus.
#[test]
fn runs_and_trace_reach_one_corpus_from_every_spelling() {
    let port = free_loopback_port();
    let (dir, daemon) = one_run_daemon(port);
    run_service_once(dir.path());

    let (_, canonical, err) = afkd(dir.path(), &["runs", SVC]);
    assert_eq!(canonical.lines().count(), 2, "stderr=\n{err}");
    let (service, run) = scrape_pair(&canonical);
    // The printed cell is the lowercase on-disk segment, by design (the encoding is not
    // reversible, so the table cannot spell the authored name).
    assert_eq!(service, SEGMENT);

    for spelling in [SVC.to_uppercase(), "Lunchbox.Develop".to_string()] {
        let (code, out, err) = afkd(dir.path(), &["runs", &spelling]);
        assert_eq!(code, Some(0), "`{spelling}` did not list; stderr=\n{err}");
        assert_eq!(
            scrape_pair(&out),
            (service.clone(), run.clone()),
            "`{spelling}` reached a different corpus"
        );

        // …and the same spelling is a `trace` argument for the very same run.
        let (code, tree, err) = afkd(dir.path(), &["trace", &format!("{spelling}/{run}")]);
        assert_eq!(code, Some(0), "`{spelling}/{run}`; stderr=\n{err}");
        assert!(
            tree.contains(RUN_CMD),
            "`{spelling}` traced a different run; tree=\n{tree}"
        );
    }

    // A name that folds to nothing is still a reason, quoting what was typed.
    let (code, out, err) = afkd(dir.path(), &["runs", "LUNCHBOX.ABSENT"]);
    assert_eq!(code, Some(1), "stdout=\n{out}");
    assert!(
        reason(&err).starts_with("afkd runs: no runs recorded for LUNCHBOX.ABSENT"),
        "the reason names the service as typed: {err:?}"
    );

    drain(daemon);
}

// --- A service whose dirs recorded no run lists nothing ----------------------------

#[test]
fn a_service_whose_dirs_recorded_no_run_lists_nothing() {
    let port = free_loopback_port();
    let (dir, daemon) = one_run_daemon(port);
    run_service_once(dir.path());

    // Two dirs a real corpus grows that are **not** runs, planted beside the real run: the
    // `on_start`/`on_stop` lifecycle dir a reload of a sandboxed service persists (a lone `sandbox`
    // open/close), and the trace-less arming dir a service mints before it has run anything.
    // Both are stamped after the real run, so a reader that capped before filtering would list
    // this service as empty.
    let corpus = runs_root(dir.path()).join("lunchbox.lifecycle");
    let wrapper = corpus.join("260905-110000-reload");
    std::fs::create_dir_all(&wrapper).expect("mkdir the lifecycle run");
    std::fs::write(
        wrapper.join("trace.jsonl"),
        "{\"ev\":\"opened\",\"id\":1,\"parent\":null,\"kind\":\"sandbox\",\
         \"label\":\"lunchbox.sandbox\",\"detail\":\"\",\"at\":\"260905 11:00:00.000\"}\n\
         {\"ev\":\"closed\",\"id\":1,\"status\":\"ok\",\"elapsed_ms\":4}\n",
    )
    .expect("write the lifecycle trace");
    let arming = corpus.join("260905-110500-armed");
    std::fs::create_dir_all(&arming).expect("mkdir the arming run");
    std::fs::write(arming.join("run.log"), "260905 11:05:00.000 [x] armed\n").expect("write log");

    // The all-services listing is unchanged: the runless service is **absent**, not present
    // with zero rows.
    let (code, out, err) = afkd(dir.path(), &["runs"]);
    assert_eq!(code, Some(0), "stderr=\n{err}");
    assert_eq!(out.lines().count(), 2, "stdout=\n{out}");
    assert!(
        !out.contains("lunchbox.lifecycle"),
        "a runless service was listed:\n{out}"
    );

    // Named, it is a reason of its own — distinct from "no such service", because the
    // difference matters: the dirs are there and none of them is a run.
    let (code, out, err) = afkd(dir.path(), &["runs", "lunchbox.lifecycle"]);
    assert_eq!(code, Some(1), "stdout=\n{out}");
    assert!(out.is_empty(), "{out:?}");
    assert_eq!(
        reason(&err),
        "afkd runs: lunchbox.lifecycle has run dirs, but none recorded a run",
        "{err:?}"
    );

    drain(daemon);
}

// --- The printed pair is a `trace` argument, on both transports ----------------------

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
fn a_remotely_listed_pair_is_a_trace_argument() {
    let port = free_loopback_port();
    let (dir, daemon) = one_run_daemon(port);
    run_service_once(dir.path());

    // A second home: no daemon, no corpus of its own — so every cell below can only have
    // crossed the wire.
    let client = client_home(None);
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

    // The pair that crossed the socket is a `trace` argument on the host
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

// --- Nothing to list is a reason, never an empty table -------------------------------

#[test]
fn a_home_with_no_run_corpus_answers_a_reason() {
    // No daemon has ever run here, so the state dir holds no `runs/` at all. The command says
    // so, naming the path it looked at, and exits 1 with nothing on stdout — the one shape it
    // refuses to print is a header with no rows under it.
    let dir = dir_with_config(NEUTRAL);
    let (code, out, err) = afkd(dir.path(), &["runs"]);
    assert_eq!(code, Some(1), "stdout=\n{out}");
    assert!(out.is_empty(), "no table is printed: {out:?}");
    assert_eq!(
        reason(&err),
        format!(
            "afkd runs: no run corpus at {}",
            runs_root(dir.path()).display()
        ),
        "{err:?}"
    );

    // And a daemon that cannot be reached is a statement about the invocation, not an empty
    // listing: the port is free, so nothing is listening on it.
    let endpoint = format!("127.0.0.1:{}", free_loopback_port());
    let (code, out, err) = afkd(dir.path(), &[&format!("@{endpoint}"), "runs"]);
    assert_eq!(code, Some(1), "stdout=\n{out}");
    assert!(out.is_empty(), "{out:?}");
    assert!(
        reason(&err).starts_with("afkd runs: "),
        "the diagnostic is prefixed by the verb: {err:?}"
    );
    assert!(err.contains(&endpoint), "it names the daemon: {err:?}");
}

// --- a run ended by `fail(…)` is on its record ----------------------------

/// The card's two services, verbatim: `plain` steps, then `fail`s; `nested` `fail`s inside an
/// `if` before its first step.
const FAILING: &str = r#"import "core"
import "core:manual"

plain :: service(manual) {
  on_run(run: core.Run) {
    $ echo before
    fail("boom")
  }
}

nested :: service(manual) {
  on_run(run: core.Run) {
    x := "a"
    if x != "" {
      fail("boom in if")
    }
    $ echo not reached
  }
}
"#;

/// Poll `afkd runs <service>` until its last row has settled to `outcome` (`ok`, `failed`),
/// up to [`BUDGET`]: the listing, and the last row.
fn wait_for_run(dir: &std::path::Path, service: &str, outcome: &str) -> (String, String) {
    let deadline = std::time::Instant::now() + BUDGET;
    loop {
        let (code, out, err) = afkd(dir, &["runs", service]);
        let last = out.lines().next_back().unwrap_or_default().to_string();
        if code == Some(0) && last.ends_with(outcome) {
            return (out, last);
        }
        assert!(
            std::time::Instant::now() < deadline,
            "{service}'s run never listed {outcome}; listing=\n{out}\nstderr=\n{err}\nlog=\n{}",
            log(dir)
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The one line of `text` that names `service`'s `[fail]` and ends in `: <reason>`. The
/// service prefix is padded to the widest name, so the two tags are matched apart.
fn fail_line<'t>(text: &'t str, service: &str, reason: &str) -> Option<&'t str> {
    text.lines().find(|line| {
        line.contains(&format!("[{service}] "))
            && line.contains(" [fail] ")
            && line.contains("daemon.afkd:")
            && line.trim_end().ends_with(&format!(": {reason}"))
    })
}

#[test]
fn a_run_ended_by_fail_lists_failed_traces_and_names_its_reason() {
    let (dir, daemon) = daemon_with(FAILING, &[]);
    for service in ["plain", "nested"] {
        assert!(
            wait_for_log(dir.path(), &format!("service {service}: armed")),
            "{service} never armed; log=\n{}",
            log(dir.path())
        );
        let (code, out, err) = afkd(dir.path(), &["run", service]);
        assert_eq!(code, Some(0), "the run was declined; stdout={out}\n{err}");
    }

    // A run whose one step went well and that then failed lists failed, not ok.
    let (_, plain) = wait_for_run(dir.path(), "plain", "failed");
    assert!(plain.starts_with("plain "), "{plain}");

    // A run that failed before any step is a run: listed failed, and traced.
    let (listing, nested) = wait_for_run(dir.path(), "nested", "failed");
    assert_eq!(
        listing.lines().count(),
        2,
        "one header + one run:\n{listing}"
    );
    let mut cells = nested.split_whitespace();
    let (service, run) = (cells.next().unwrap(), cells.next().unwrap());
    assert_eq!(service, "nested", "{nested}");
    let (code, tree, err) = afkd(dir.path(), &["trace", &format!("{service}/{run}")]);
    assert_eq!(
        code,
        Some(0),
        "`afkd trace {service}/{run}`; stderr=\n{err}"
    );
    assert!(
        tree.contains("boom in if"),
        "the tree names the fault:\n{tree}"
    );
    assert!(!tree.contains("not reached"), "{tree}");

    for (service, reason) in [("plain", "boom"), ("nested", "boom in if")] {
        let root = runs_root(dir.path()).join(service);
        let logs: Vec<String> = std::fs::read_dir(&root)
            .unwrap_or_else(|e| panic!("{}: {e}", root.display()))
            .filter_map(|entry| std::fs::read_to_string(entry.ok()?.path().join("run.log")).ok())
            .collect();
        assert!(
            logs.iter()
                .any(|log| fail_line(log, service, reason).is_some()),
            "no {service} run.log names `{reason}`: {logs:?}"
        );
    }

    // In text mode a service's narration is the daemon's stderr. The runs
    // have settled, so their lines are written before the drain.
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly; stderr=\n{stderr}"
    );
    for (service, reason) in [("plain", "boom"), ("nested", "boom in if")] {
        assert!(
            fail_line(&stderr, service, reason).is_some(),
            "the console never named {service}'s `{reason}`; stderr=\n{stderr}"
        );
    }
}

// --- a run bounded by `time.since` ends on its own ------------------------

/// The card's service: a hundred rounds of 200ms would take 20s, but the loop breaks once
/// `time.since(start)` passes a second, so the run ends after five or so rounds. It stamps
/// its start first, which the daemon writes in its own zone.
const TIMED: &str = r#"import "core"
import "core:manual"
import "core:time"

timed :: service(manual) {
  on_run(run: core.Run) {
    start := time.now()
    $ echo began #{start}
    for _ in 0..<100 {
      if time.since(start) > 1s {
        break
      }
      $ echo round
      time.sleep(200ms)
    }
  }
}
"#;

#[test]
fn a_run_bounded_by_time_since_ends_on_its_own() {
    let dir = dir_with_tree(TIMED, &[]);
    // A POSIX rule pins the daemon's zone without a tz database: India, +05:30.
    let daemon = spawn_headless_with_env(dir.path(), &[], &[("TZ", "IST-5:30")]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );
    assert!(
        wait_for_log(dir.path(), "service timed: armed"),
        "timed never armed; log=\n{}",
        log(dir.path())
    );
    let (code, out, err) = afkd(dir.path(), &["run", "timed"]);
    assert_eq!(code, Some(0), "the run was declined; stdout={out}\n{err}");
    let (listing, _) = wait_for_run(dir.path(), "timed", "ok");
    assert_eq!(
        listing.lines().count(),
        2,
        "one header + one run:\n{listing}"
    );

    let root = runs_root(dir.path()).join("timed");
    let logs: Vec<String> = std::fs::read_dir(&root)
        .unwrap_or_else(|e| panic!("{}: {e}", root.display()))
        .filter_map(|entry| std::fs::read_to_string(entry.ok()?.path().join("run.log")).ok())
        .collect();
    let [run_log] = logs.as_slice() else {
        panic!("one run.log under {}: {logs:?}", root.display())
    };
    // The command's own output, not its `[RUN]`/`[OK]` narration.
    let rounds = run_log
        .lines()
        .filter(|line| line.ends_with("] round"))
        .count();
    assert!(
        (5..=7).contains(&rounds),
        "{rounds} rounds, not 5 to 7:\n{run_log}"
    );
    let began = run_log
        .lines()
        .find_map(|line| line.split_once("] began ").map(|(_, at)| at))
        .unwrap_or_else(|| panic!("no began line:\n{run_log}"));
    assert_eq!(began.len(), 25, "RFC 3339 with whole seconds: {began}");
    assert_eq!(began.as_bytes()[10], b'T', "{began}");
    assert!(began.ends_with("+05:30"), "in the daemon's zone: {began}");
    drain(daemon);
}

// --- a run loops over ids read out of JSON -------------------------------

/// The card's service: `sh` prints an API's answer, `json.strings` reads its ids, and the
/// loop runs one `$` line per id.
const CATALOG: &str = r#"import "core"
import "core:json"
import "core:manual"

catalog :: service(manual) {
  on_run(run: core.Run) {
    page := sh("printf '%s' '{\"items\":[{\"id\":\"a\"},{\"id\":\"b\"},{\"id\":\"c\"}]}'")
    if !page.ok { fail("catalog: #{page.error}") }
    ids, err := json.strings(page.stdout, "items[].id")
    if err != nil { fail("catalog: #{err.message}") }
    for id in ids {
      $ echo #{id}
    }
  }
}
"#;

#[test]
fn a_run_loops_over_ids_read_out_of_json() {
    let (dir, daemon) = daemon_with(CATALOG, &[]);
    assert!(
        wait_for_log(dir.path(), "service catalog: armed"),
        "catalog never armed; log=\n{}",
        log(dir.path())
    );
    let (code, out, err) = afkd(dir.path(), &["run", "catalog"]);
    assert_eq!(code, Some(0), "the run was declined; stdout={out}\n{err}");
    wait_for_run(dir.path(), "catalog", "ok");
    // A run listed ok has ended, so its run.log is whole; the drain is the teardown.
    drain(daemon);

    let logs = run_logs(dir.path(), "catalog");
    let [run_log] = logs.as_slice() else {
        panic!("one run.log: {logs:?}")
    };
    let run_log = std::fs::read_to_string(run_log).unwrap();
    // `sh`'s captured `printf` output streams too, on a line of its own though it ends
    // with no newline, and the `[OK]` record after it starts the next line.
    let printed: Vec<&str> = run_log
        .lines()
        .filter_map(|line| {
            line.split_once(" [catalog] [printf] ")
                .map(|(_, text)| text)
        })
        .collect();
    assert_eq!(
        printed,
        [r#"{"items":[{"id":"a"},{"id":"b"},{"id":"c"}]}"#],
        "run.log=\n{run_log}"
    );
    assert_one_stamped_record(&run_log, " [catalog] [OK] sh: printf ");
    // The output of each `$ echo`, in order.
    let echoed: Vec<&str> = run_log
        .lines()
        .filter_map(|line| line.split_once(" [catalog] [echo] ").map(|(_, text)| text))
        .collect();
    assert_eq!(echoed, ["a", "b", "c"], "run.log=\n{run_log}");
}

/// Exactly one `run_log` line holds `needle`, and what comes before it is one
/// `yymmdd hh:mm:ss.sss` stamp: the record did not run on from the line before.
fn assert_one_stamped_record(run_log: &str, needle: &str) {
    let heads: Vec<&str> = run_log
        .lines()
        .filter_map(|line| line.split_once(needle).map(|(head, _)| head))
        .collect();
    let [head] = heads.as_slice() else {
        panic!("one `{needle}` line, not {}:\n{run_log}", heads.len())
    };
    let b = head.as_bytes();
    assert!(
        b.len() == 19
            && b.iter().enumerate().all(|(i, c)| match i {
                6 => *c == b' ',
                9 | 12 => *c == b':',
                15 => *c == b'.',
                _ => c.is_ascii_digit(),
            }),
        "`{needle}` opens its own line after one stamp, not `{head}`:\n{run_log}"
    );
}

// --- a run lists unfinished until it ends --------------------------------

/// Two unsandboxed services whose body is a `$` line, a wait on the FIFO at `gate`, then a
/// second top-level step: `stepped` runs another `$` line, `faulted` ends in `fail(…)`. The
/// wait is `fs.read_file`, which opens no trace node, so while it blocks every root on disk
/// is closed — the window `afkd runs` used to read as an ended run — held open until the
/// test writes the FIFO.
fn gated(gate: &std::path::Path) -> String {
    let gate = gate.display();
    format!(
        r#"import "core"
import "core:fs"
import "core:manual"

stepped :: service(manual) {{
  on_run(run: core.Run) {{
    $ echo 'one — 部署 🚀'
    _, err := fs.read_file("{gate}/stepped.fifo")
    if err != nil {{ fail("stepped: #{{err.message}}") }}
    $ echo two
  }}
}}

faulted :: service(manual) {{
  on_run(run: core.Run) {{
    $ echo 'one — 部署 🚀'
    _, err := fs.read_file("{gate}/faulted.fifo")
    if err != nil {{ fail("faulted: #{{err.message}}") }}
    fail("boom after a step — 失敗")
  }}
}}
"#
    )
}

/// Make the FIFO at `path`, the gate a [`gated`] run waits on.
fn make_fifo(path: &std::path::Path) {
    use std::os::unix::ffi::OsStrExt;
    let cpath = std::ffi::CString::new(path.as_os_str().as_bytes()).expect("fifo path");
    // SAFETY: `mkfifo` with a NUL-terminated path the CString owns.
    assert_eq!(
        unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) },
        0,
        "mkfifo {}",
        path.display()
    );
}

/// Release a run blocked reading the FIFO at `path`: write it once its reader is there, and
/// close it. The open is non-blocking, so a run that never reads fails the test, not wedges it.
fn open_gate(path: &std::path::Path) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let deadline = std::time::Instant::now() + BUDGET;
    loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
        {
            Ok(mut fifo) => {
                fifo.write_all(b"go\n").expect("write the gate");
                return;
            }
            Err(e) if e.raw_os_error() == Some(libc::ENXIO) => assert!(
                std::time::Instant::now() < deadline,
                "nothing ever read {}",
                path.display()
            ),
            Err(e) => panic!("open {}: {e}", path.display()),
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Start `service`'s run and hold it between its two top-level steps: return once its first
/// step's root has closed in `trace.jsonl`, while the run waits on its gate.
fn run_to_the_gate(dir: &std::path::Path, service: &str) {
    let (code, out, err) = afkd(dir, &["run", service]);
    assert_eq!(code, Some(0), "the run was declined; stdout={out}\n{err}");
    let deadline = std::time::Instant::now() + BUDGET;
    while !run_traces(dir, service).iter().any(|trace| {
        std::fs::read_to_string(trace).is_ok_and(|body| body.contains("\"ev\":\"closed\""))
    }) {
        assert!(
            std::time::Instant::now() < deadline,
            "{service}'s first step never closed; log=\n{}",
            log(dir)
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The run row's TOOK cell: second to last, since WHEN is two words (`1s ago`).
fn took(row: &str) -> &str {
    let cells: Vec<&str> = row.split_whitespace().collect();
    cells[cells.len() - 2]
}

/// While `service`'s run waits between its steps, `afkd runs` lists it `unfinished`, with
/// no TOOK, every time it is asked.
fn assert_lists_unfinished(dir: &std::path::Path, service: &str) {
    for _ in 0..5 {
        let (code, out, err) = afkd(dir, &["runs", service]);
        assert_eq!(code, Some(0), "stdout={out}\n{err}");
        let row = out.lines().next_back().unwrap_or_default();
        assert!(
            row.starts_with(service) && row.ends_with(" unfinished"),
            "a run between two steps is not over:\n{out}"
        );
        assert_eq!(took(row), "-", "{out}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_multi_step_run_lists_unfinished_until_it_ends() {
    let gates = tempfile::tempdir().expect("tempdir");
    let (dir, daemon) = daemon_with(&gated(gates.path()), &[]);
    for service in ["stepped", "faulted"] {
        make_fifo(&gates.path().join(format!("{service}.fifo")));
        assert!(
            wait_for_log(dir.path(), &format!("service {service}: armed")),
            "{service} never armed; log=\n{}",
            log(dir.path())
        );
    }

    let started = std::time::Instant::now();
    run_to_the_gate(dir.path(), "stepped");
    assert_lists_unfinished(dir.path(), "stepped");
    // Hold the gate past a second, so a TOOK of the first step alone (milliseconds) and one
    // of the whole body read apart.
    std::thread::sleep(Duration::from_millis(1200).saturating_sub(started.elapsed()));
    open_gate(&gates.path().join("stepped.fifo"));
    let (listing, row) = wait_for_run(dir.path(), "stepped", "ok");
    let whole = took(&row);
    assert!(
        whole.ends_with('s') && !whole.ends_with("ms"),
        "TOOK is the whole body, not its first step:\n{listing}"
    );
    // A run listed ok has ended, so its log is whole without a drain.
    let logs = run_logs(dir.path(), "stepped");
    let [run_log] = logs.as_slice() else {
        panic!("one run.log: {logs:?}")
    };
    let run_log = std::fs::read_to_string(run_log).unwrap();
    let echoed: Vec<&str> = run_log
        .lines()
        .filter_map(|line| line.split_once(" [stepped] [echo] ").map(|(_, text)| text))
        .collect();
    assert_eq!(echoed, ["one — 部署 🚀", "two"], "run.log=\n{run_log}");

    run_to_the_gate(dir.path(), "faulted");
    assert_lists_unfinished(dir.path(), "faulted");
    open_gate(&gates.path().join("faulted.fifo"));
    let (listing, row) = wait_for_run(dir.path(), "faulted", "failed");
    assert_ne!(took(&row), "-", "{listing}");
    drain(daemon);
}

// --- a command's last line without a newline ----------------------------

/// A value-form `sh` and a `$` line, each printing a line with no newline, then a `$`
/// line that does end its own.
const TAIL: &str = r#"import "core"
import "core:manual"

tail :: service(manual) {
  on_run(run: core.Run) {
    out := sh("printf '%s' 'x 日本 ✓'")
    if out.stdout != "x 日本 ✓" { fail("tail: stdout changed: [#{out.stdout}]") }
    $ printf '%s' 'y'
    $ echo after
  }
}
"#;

#[test]
fn unterminated_output_ends_its_run_log_record() {
    let (dir, daemon) = daemon_with(TAIL, &[]);
    assert!(
        wait_for_log(dir.path(), "service tail: armed"),
        "tail never armed; log=\n{}",
        log(dir.path())
    );
    let (code, out, err) = afkd(dir.path(), &["run", "tail"]);
    assert_eq!(code, Some(0), "the run was declined; stdout={out}\n{err}");
    // An ok run is also the capture check: `sh`'s stdout gained no newline.
    wait_for_run(dir.path(), "tail", "ok");
    drain(daemon);

    let logs = run_logs(dir.path(), "tail");
    let [run_log] = logs.as_slice() else {
        panic!("one run.log: {logs:?}")
    };
    let run_log = std::fs::read_to_string(run_log).unwrap();
    let printed: Vec<&str> = run_log
        .lines()
        .filter_map(|line| line.split_once(" [tail] [printf] ").map(|(_, text)| text))
        .collect();
    assert_eq!(printed, ["x 日本 ✓", "y"], "run.log=\n{run_log}");
    for needle in [
        " [tail] [printf] x 日本 ✓",
        " [tail] [OK] sh: printf ",
        " [tail] [printf] y",
        " [tail] [OK] run_cmd: printf ",
        " [tail] [echo] after",
    ] {
        assert_one_stamped_record(&run_log, needle);
    }
}
