//! End-to-end **queue verb** tests (ADR-0079 §2e): `afkd queue [NAME] [CAPACITY]` driven as a
//! real process against a real daemon over a real socket and a real TCP bind.
//!
//! The sibling of `e2e_control.rs`, and it shares that suite's observables: the process's own
//! stdout/stderr, its exit code, the daemon's transcript (`<state dir>/daemon.log`, ADR-0065 —
//! which records every control it is handed *before* it acts, so the log is also how "no
//! command was sent at all" is proved), and — the one this verb adds — **markers on disk**,
//! since a lane's capacity is only meaningful through the runs it admits.
//!
//! ## What is not driven here
//!
//! A daemon that reports no capacity at all (a build predating the wire's
//! `ServiceState::queue_capacity`) cannot be spawned from this tree: there is one binary,
//! and it stamps the field unconditionally. That skew is exercised where absence is actually
//! interpreted — `queueclient`'s own fold, over a snapshot omitting the key.

mod common;

use std::time::Duration;

use common::*;

/// A generous bounded budget for every on-disk / process wait, matching `e2e_control.rs`: a
/// never-satisfied predicate fails loudly well before the test binary's own timeout.
const BUDGET: Duration = Duration::from_secs(10);

/// The lane every fixture names — **qualified**, as a real config spells a shared one: `heavy`
/// in the `ops` package, so the name survives the argv, the wire and the daemon log in one
/// piece.
const LANE: &str = "ops.heavy";

/// The `ops` package declaring [`LANE`] at `capacity` — the file the runtime-read test reads back.
fn ops(capacity: u32) -> String {
    format!("heavy :: queue {{\n  capacity {capacity}\n}}\n")
}

/// The `lun` package's member `holder` on [`LANE`], a manual service whose `on_run` is `body`
/// (already indented for the slot) — the shared lane's first member, named across a package
/// boundary as the operator writes it.
fn holder(body: &str) -> String {
    format!(
        "import \"ops\"; import \"core\"; import \"core:manual\"\n\nholder :: service(manual) {{\n  queue ops.heavy\n\n  \
         on_run(run: core.Run) {{\n{body}  }}\n}}\n"
    )
}

/// The fixture most cases share: [`LANE`] at capacity 1, with `lun.holder` on it running `$ true`.
fn one_holder() -> [(&'static str, String); 2] {
    [("lun", holder("    $ true\n")), ("ops", ops(1))]
}

/// Start a daemon on a fresh home holding `main` and `packages` ([`dir_with_tree`]), and wait
/// for its control socket.
fn daemon_with(main: &str, packages: &[(&str, String)]) -> (tempfile::TempDir, Daemon) {
    let dir = tree(main, packages);
    let daemon = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );
    (dir, daemon)
}

/// [`dir_with_tree`] over owned package bodies.
fn tree(main: &str, packages: &[(&str, String)]) -> tempfile::TempDir {
    let packages: Vec<(&str, &str)> = packages
        .iter()
        .map(|(pkg, body)| (*pkg, body.as_str()))
        .collect();
    dir_with_tree(main, &packages)
}

/// A daemon whose stderr is **streamed**, for the case whose fixture is wedged by construction
/// (a run that cannot finish): its teardown has to force the quit, and the second interrupt is
/// gated on the daemon's own drain notice so the two arrive as distinct events.
fn wedged_daemon_with(packages: &[(&str, String)]) -> (tempfile::TempDir, StreamingDaemon) {
    let dir = tree("", packages);
    let daemon = spawn_headless_streaming(dir.path(), &[]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );
    (dir, daemon)
}

/// Run one `afkd` invocation against the daemon in `dir` and return `(exit code, stdout,
/// stderr)`. Each invocation is its own process — that *is* the surface under test.
fn afkd(dir: &std::path::Path, args: &[&str]) -> (Option<i32>, String, String) {
    let out = run_subcommand_args(dir, args);
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).trim_end().to_string(),
        String::from_utf8_lossy(&out.stderr).trim_end().to_string(),
    )
}

/// The daemon's transcript so far.
fn log(dir: &std::path::Path) -> String {
    std::fs::read_to_string(daemon_log(dir)).unwrap_or_default()
}

/// Poll the daemon's transcript until `needle` appears, up to [`BUDGET`] — the daemon-side
/// barrier `e2e_control.rs` uses, so a case never races the daemon's own progress.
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

/// Drain the daemon and assert it exited cleanly — the teardown every case ends with, so a
/// verb that wedged the daemon is caught here rather than leaking into the next test.
fn drain(daemon: Daemon) {
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly after the queue verbs; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A free loopback port, taken by binding `:0` and releasing it (the `e2e_top.rs` idiom).
fn free_loopback_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
    let port = listener.local_addr().expect("local_addr").port();
    drop(listener);
    port
}

// --- A widen admits the waiting run, and the audit records it ---------------

/// The round trip an operator actually types. A lane of one with a run holding it and a
/// second run parked at its door; one `afkd queue ops.heavy 2` and the waiter runs.
///
/// Three properties, which only mean anything together: the verb prints the capacity the lane
/// **ended up at** and exits 0, the waiting run is admitted (a marker it could not otherwise
/// have written appears), and the daemon recorded the change with the lane and the number
/// (ADR-0065's `queue <lane> capacity <n>`), so a capacity set from a script is explicable the
/// next morning.
///
/// Across a process boundary it is unmeasurable, so this proves the operator-visible half.
#[test]
fn queue_widen_admits_the_waiting_run_and_records_the_change() {
    let (dir, daemon) = daemon_with(
        r#"import "core"; import "core:manual"
waiter :: service(manual) {
  queue ops.heavy

  on_run(run: core.Run) {
    $ touch admitted.marker
  }
}
"#,
        &[("lun", holder("    $ sleep 6\n")), ("ops", ops(1))],
    );
    assert!(
        wait_for_log(dir.path(), "loaded:"),
        "the daemon never finished loading; log=\n{}",
        log(dir.path())
    );

    let (code, _, err) = afkd(dir.path(), &["run", "lun.holder"]);
    assert_eq!(
        code,
        Some(0),
        "the holder's run was accepted; stderr=\n{err}"
    );
    let (code, _, err) = afkd(dir.path(), &["run", "waiter"]);
    assert_eq!(
        code,
        Some(0),
        "the waiter's run was accepted; stderr=\n{err}"
    );
    // The waiter really is parked at the lane's door — the daemon says so itself, and until it
    // does, a marker appearing below would prove nothing about the widen.
    assert!(
        wait_for_log(dir.path(), &format!("service waiter: queued ({LANE})")),
        "the waiter never queued behind the holder; log=\n{}",
        log(dir.path())
    );
    assert!(
        !dir.path().join("admitted.marker").exists(),
        "the lane of one admitted the second run before it was widened"
    );

    let (code, out, err) = afkd(dir.path(), &["queue", LANE, "2"]);
    assert_eq!(code, Some(0), "a widen exits 0; stderr=\n{err}");
    assert_eq!(
        out,
        format!("{LANE}: capacity 2"),
        "the line names the lane and the capacity the lane ended up at"
    );
    assert_eq!(err, "", "a successful set says nothing on stderr");
    assert!(
        wait_for(&dir.path().join("admitted.marker"), BUDGET),
        "the widened lane never admitted the waiting run; log=\n{}",
        log(dir.path())
    );

    // The control audit carries the lane and the new capacity. The client number is
    // deliberately not matched — the two `afkd run` invocations above each attached, so this
    // client is not `#0`; the record's tail is the fact.
    assert!(
        log(dir.path()).contains(&format!(": queue {LANE} capacity 2")),
        "the daemon did not record the capacity it was handed; log=\n{}",
        log(dir.path())
    );

    drain(daemon);
}

// --- A narrow interrupts nothing, and admits nobody new ----------------------------

/// The other direction, and the one with a promise to keep: narrowing a lane three runs are
/// holding must not cut any of them.
///
/// The assertions are facts on disk and in the transcript rather than durations: all three
/// holders write their end marker (so none was interrupted, and none crashed), a fourth run
/// sent *after* the narrow queues rather than starting, and only once the lane has drained
/// does it start.
///
/// The "admits nobody new" half is a negative assertion, so it is guarded: the same fixture is
/// first proved to admit **three at once** at the declared capacity, which is the only reason the
/// fourth's wait is attributable to the narrow.
#[test]
fn queue_narrow_lets_the_holders_finish_and_admits_nobody_new() {
    let holding = |name: &str| {
        format!(
            "{name} :: service(manual) {{\n  queue ops.heavy\n\n  on_run(run: core.Run) {{\n    \
             $ touch {name}.start\n    $ sleep 3\n    $ touch {name}.end\n  }}\n}}\n"
        )
    };
    let (dir, daemon) = daemon_with(
        &format!(
            "import \"core\"; import \"core:manual\"\n{}\n{}\n{}\ndelta :: service(manual) {{\n  queue ops.heavy\n\n  \
             on_run(run: core.Run) {{\n    $ touch delta.start\n  }}\n}}\n",
            holding("alpha"),
            holding("beta"),
            holding("gamma"),
        ),
        &[("ops", ops(3))],
    );
    assert!(
        wait_for_log(dir.path(), "loaded:"),
        "the daemon never finished loading; log=\n{}",
        log(dir.path())
    );

    for service in ["alpha", "beta", "gamma"] {
        let (code, _, err) = afkd(dir.path(), &["run", service]);
        assert_eq!(
            code,
            Some(0),
            "`{service}`'s run was accepted; stderr=\n{err}"
        );
    }
    // The guard for the negative assertion below: at the declared capacity this lane really does
    // hold three runs at once, so `delta`'s wait afterwards is the narrow's doing.
    for service in ["alpha", "beta", "gamma"] {
        assert!(
            wait_for(&dir.path().join(format!("{service}.start")), BUDGET),
            "the lane of three never admitted `{service}`; log=\n{}",
            log(dir.path())
        );
    }

    let (code, out, err) = afkd(dir.path(), &["queue", LANE, "1"]);
    assert_eq!(code, Some(0), "a narrow exits 0; stderr=\n{err}");
    assert_eq!(out, format!("{LANE}: capacity 1"));

    let (code, _, err) = afkd(dir.path(), &["run", "delta"]);
    assert_eq!(code, Some(0), "delta's run was accepted; stderr=\n{err}");
    assert!(
        wait_for_log(dir.path(), &format!("service delta: queued ({LANE})")),
        "the narrowed lane admitted a fourth run while three still held it; log=\n{}",
        log(dir.path())
    );
    assert!(
        !dir.path().join("delta.start").exists(),
        "the narrowed lane started a new run before draining"
    );

    // Not one of the three was cut: each ran to its own end.
    for service in ["alpha", "beta", "gamma"] {
        assert!(
            wait_for(&dir.path().join(format!("{service}.end")), BUDGET),
            "the narrow interrupted `{service}`; log=\n{}",
            log(dir.path())
        );
    }
    // …and only then is the fourth admitted.
    assert!(
        wait_for(&dir.path().join("delta.start"), BUDGET),
        "the drained lane never admitted the waiting run; log=\n{}",
        log(dir.path())
    );
    assert!(
        !log(dir.path()).contains("crashed"),
        "a narrow must fault nothing; log=\n{}",
        log(dir.path())
    );

    drain(daemon);
}

// --- The read forms -----------------------------------------------------------

/// The read is off the **runtime** lane, not the config file. Proved by moving the lane and
/// reading it back while the file on disk still declares the old capacity — which is the whole
/// difference between this verb and `grep capacity ops/ops.afkd`.
///
/// The bare read prints the number **alone**: it is what `$(afkd queue ops.heavy)` captures,
/// so a decoration here would break every arithmetic caller.
#[test]
fn queue_read_prints_the_bare_number_off_the_runtime_lane() {
    let (dir, daemon) = daemon_with("", &one_holder());
    assert!(
        wait_for_log(dir.path(), "loaded:"),
        "the daemon never finished loading; log=\n{}",
        log(dir.path())
    );

    let (code, out, err) = afkd(dir.path(), &["queue", LANE]);
    assert_eq!(
        code,
        Some(0),
        "a read of a known lane exits 0; stderr=\n{err}"
    );
    assert_eq!(out, "1", "the read prints the number and nothing else");

    let (code, out, err) = afkd(dir.path(), &["queue", LANE, "3"]);
    assert_eq!(code, Some(0), "stderr=\n{err}");
    assert_eq!(out, format!("{LANE}: capacity 3"));

    let (code, out, _) = afkd(dir.path(), &["queue", LANE]);
    assert_eq!(code, Some(0));
    assert_eq!(out, "3", "the read did not follow the lane");
    // …while the file the daemon was started from still says 1, which is what makes the read
    // above a runtime read rather than a config read.
    let on_disk = std::fs::read_to_string(config_dir(dir.path()).join("ops").join("ops.afkd"))
        .expect("read the lane's package");
    assert!(
        on_disk.contains("capacity 1"),
        "the config was rewritten — the verb must touch no file; config=\n{on_disk}"
    );

    drain(daemon);
}

/// A lane name is a name, so the operand's case is cosmetic: `afkd queue OPS.HEAVY` reads
/// lane `ops.heavy`'s capacity and `afkd queue Ops.Heavy 3` sets it — both answering under the
/// **daemon's** spelling, since the client canonicalizes the operand onto the snapshot before
/// it writes a frame and the daemon's own lane registry stays byte-exact.
///
/// Driven end to end rather than at the seam, because the whole point is that the frame the
/// client mints lands on a registry that never folds: the daemon's own `queue … capacity`
/// record is asserted to name the declared spelling.
#[test]
fn queue_reads_and_sets_across_the_operands_case() {
    let (dir, daemon) = daemon_with("", &one_holder());
    assert!(
        wait_for_log(dir.path(), "loaded:"),
        "the daemon never finished loading; log=\n{}",
        log(dir.path())
    );

    // The read, shouted: still the bare number a script captures.
    let (code, out, err) = afkd(dir.path(), &["queue", "OPS.HEAVY"]);
    assert_eq!(code, Some(0), "a cased read exits 0; stderr=\n{err}");
    assert_eq!(out, "1", "the read prints the number and nothing else");

    // The set, mixed-case: the answer names the lane as the daemon spells it.
    let (code, out, err) = afkd(dir.path(), &["queue", "Ops.Heavy", "3"]);
    assert_eq!(code, Some(0), "a cased set exits 0; stderr=\n{err}");
    assert_eq!(out, format!("{LANE}: capacity 3"));
    assert!(
        wait_for_log(dir.path(), &format!("queue {LANE} capacity 3")),
        "the daemon recorded the change under its own spelling; log=\n{}",
        log(dir.path())
    );

    // …and the lane really moved, read back through the byte-exact spelling.
    let (code, out, _) = afkd(dir.path(), &["queue", LANE]);
    assert_eq!(code, Some(0));
    assert_eq!(out, "3");

    // A lane that folds to nothing is still a refusal, quoting what was typed.
    let (code, _, err) = afkd(dir.path(), &["queue", "OPS.LIGHT"]);
    assert_eq!(code, Some(1), "an unknown lane fails; stderr=\n{err}");
    assert!(
        err.contains("OPS.LIGHT"),
        "the refusal names the lane as typed; stderr=\n{err}"
    );

    drain(daemon);
}

/// The bare listing: every lane the daemon's services name, once each, sorted, with its
/// current capacity — and no header, so it is as readable to `awk` as to a person. Two lanes and
/// three services here, one lane shared by two of them, so the deduplication is exercised
/// rather than assumed.
#[test]
fn queue_lists_every_lane_once_sorted_with_its_capacity() {
    let (dir, daemon) = daemon_with(
        r#"import "core"; import "core:manual"
build :: queue {
}

waiter :: service(manual) {
  queue ops.heavy

  on_run(run: core.Run) {
    $ true
  }
}

packer :: service(manual) {
  queue build

  on_run(run: core.Run) {
    $ true
  }
}
"#,
        &[("lun", holder("    $ true\n")), ("ops", ops(2))],
    );
    assert!(
        wait_for_log(dir.path(), "loaded:"),
        "the daemon never finished loading; log=\n{}",
        log(dir.path())
    );

    let (code, out, err) = afkd(dir.path(), &["queue"]);
    assert_eq!(code, Some(0), "a listable daemon exits 0; stderr=\n{err}");
    assert_eq!(
        out.lines().collect::<Vec<_>>(),
        // The `capacity` word is production text the listing still prints.
        vec!["build      capacity 1", "ops.heavy  capacity 2"],
        "one aligned row per lane, sorted, no header"
    );

    drain(daemon);
}

/// A daemon whose services name no lane at all: exit 1 with a reason on stderr and **nothing**
/// on stdout, rather than a header with no rows under it. `afkd runs`'s rule, one layer down —
/// an empty table would let `afkd queue | wc -l` read "this daemon has no lanes" as "I failed
/// to see its lanes".
#[test]
fn queue_on_a_daemon_with_no_lanes_exits_one_with_a_reason() {
    let (dir, daemon) = daemon_with(
        "",
        &[(
            "lunchbox",
            "import \"core\"; import \"core:interval\"\ndevelop :: service(interval) {\n  every 1h\n\n  on_run(run: core.Run) {\n    $ true\n  }\n}\n"
                .to_string(),
        )],
    );
    assert!(
        wait_for_log(dir.path(), "loaded:"),
        "the daemon never finished loading; log=\n{}",
        log(dir.path())
    );

    let (code, out, err) = afkd(dir.path(), &["queue"]);
    assert_eq!(
        code,
        Some(1),
        "a lane-less daemon is a failure; stdout=\n{out}"
    );
    assert_eq!(out, "", "no table at all is printed");
    assert_eq!(
        err,
        format!(
            "afkd queue: the daemon at {} has no queues",
            socket_path(dir.path()).display()
        ),
        "the reason names the endpoint it asked"
    );

    // The named-lane read has its own reason, naming the lane as typed.
    let (code, _, err) = afkd(dir.path(), &["queue", LANE]);
    assert_eq!(code, Some(1));
    assert_eq!(
        err,
        format!(
            "afkd queue: no service on the daemon at {} is on queue {LANE}",
            socket_path(dir.path()).display()
        )
    );

    drain(daemon);
}

// --- A bad capacity refuses before anything dials --------------------------------------

/// `0`, `99` and `three` are all usage refusals at exit **2**, printed before a socket is
/// touched. Driven against a **live** daemon, which is what makes "before anything dials"
/// assertable at all: the daemon records every attach, so the transcript's attach count must
/// not grow across the three.
///
/// Non-vacuous by construction — a successful `afkd queue` immediately before is asserted to
/// have written one such record, so the count being unchanged means something.
#[test]
fn a_bad_capacity_refuses_before_anything_dials() {
    let (dir, daemon) = daemon_with("", &one_holder());
    assert!(
        wait_for_log(dir.path(), "loaded:"),
        "the daemon never finished loading; log=\n{}",
        log(dir.path())
    );

    let attaches = |dir: &std::path::Path| log(dir).matches(": attached").count();
    let before = attaches(dir.path());
    let (code, _, err) = afkd(dir.path(), &["queue", LANE, "2"]);
    assert_eq!(code, Some(0), "stderr=\n{err}");
    let baseline = attaches(dir.path());
    assert!(
        baseline > before,
        "a real invocation did not attach, so the absence below proves nothing; log=\n{}",
        log(dir.path())
    );

    // The bound is rebuilt from the constant the config layer and the daemon share, never
    // typed here — a hard-coded `32` would pass against a CLI refusing by the old number.
    let expected = format!(
        "afkd: queue capacity must be a whole number from 0 to {max}: \
         afkd queue NAME [0-{max}]",
        max = afkd_app::afkd_lang::MAX_QUEUE_CAPACITY
    );
    // `0` is **not** in this list: it is a capacity now (ADR-0079 §2h), and its exit-0 arm is
    // driven below, after the attach count has been read. `33` — one past the band's top — is,
    // because it is the edge the widened band actually moved.
    for capacity in ["33", "99", "three", "2.5", "1e1", ""] {
        let (code, out, err) = afkd(dir.path(), &["queue", LANE, capacity]);
        assert_eq!(
            code,
            Some(2),
            "`afkd queue {LANE} {capacity:?}` is a usage error; stdout=\n{out}\nstderr=\n{err}"
        );
        assert_eq!(err, expected, "`afkd queue {LANE} {capacity:?}`");
        assert!(out.is_empty(), "a refusal says nothing on stdout: {out}");
    }
    // A **negative** capacity never reaches that refusal: `-1` is a leading-dash token, so the
    // parser (ADR-0003, a pure classifier) reads it as an unrecognized switch and refuses it
    // by its own line. Still a usage error at exit 2 and still before anything dials, which is
    // what matters here — asserted with the sentence it actually prints rather than the one
    // the capacity parser owns.
    let (code, out, err) = afkd(dir.path(), &["queue", LANE, "-1"]);
    assert_eq!(
        code,
        Some(2),
        "`afkd queue {LANE} -1` is a usage error; stdout=\n{out}\nstderr=\n{err}"
    );
    assert_eq!(err, "afkd: refusing unrecognized input: -1");
    assert!(out.is_empty(), "a refusal says nothing on stdout: {out}");

    assert_eq!(
        attaches(dir.path()),
        baseline,
        "a refused capacity still dialled the daemon; log=\n{}",
        log(dir.path())
    );

    // …and the capacity that left that list is a real invocation: `afkd queue LANE 0` parses,
    // dials, and prints the capacity the lane **ended up at** — read back off the lane, which is
    // the daemon's own answer rather than the request echoed back (`docs/cli.md`). Nothing
    // floors a slot any more, so that answer is `0`: the lane is **paused**, and the verb is
    // honest about what it holds rather than about what was asked for.
    let (code, out, err) = afkd(dir.path(), &["queue", LANE, "0"]);
    assert_eq!(code, Some(0), "`afkd queue {LANE} 0` dials; stderr=\n{err}");
    assert_eq!(out.trim_end(), format!("{LANE}: capacity 0"));
    assert!(
        attaches(dir.path()) > baseline,
        "`afkd queue {LANE} 0` never dialled at all; log=\n{}",
        log(dir.path())
    );

    drain(daemon);
}

// --- An unknown lane is refused, and creates nothing --------------------------------

/// A mistyped lane exits 1 carrying the **daemon's own** text — and that text is the proof
/// that nothing was minted. The daemon's refusal arm is reachable only through the
/// non-minting registry lookup (`QueueRegistry::existing`, pinned in `queue.rs` by
/// `existing_finds_a_minted_lane_and_never_conjures_one`); a daemon that had minted the lane
/// would have answered a capacity and exited 0 instead.
///
/// The follow-up listing is a **smoke check only**, and is labelled as such deliberately: the
/// read forms fold the per-service snapshot, so a lane no service names is invisible to them
/// whether or not it was minted. That assertion cannot tell the two apart and must not be read
/// as if it could.
#[test]
fn queue_of_an_unknown_lane_is_refused_and_mints_no_lane() {
    let (dir, daemon) = daemon_with("", &one_holder());
    assert!(
        wait_for_log(dir.path(), "loaded:"),
        "the daemon never finished loading; log=\n{}",
        log(dir.path())
    );

    let (code, out, err) = afkd(dir.path(), &["queue", "nosuchlane", "2"]);
    assert_eq!(
        code,
        Some(1),
        "an unknown lane is a failure; stdout=\n{out}"
    );
    assert_eq!(out, "", "a refusal says nothing on stdout");
    assert_eq!(
        err, "afkd queue: Queue nosuchlane does not exist",
        "the daemon's own refusal text, prefixed as a statement about the invocation"
    );

    // Smoke check (see the doc above): the listing still shows only the declared lane.
    let (code, out, _) = afkd(dir.path(), &["queue"]);
    assert_eq!(code, Some(0));
    assert!(!out.contains("nosuchlane"), "listing=\n{out}");
    assert!(out.contains(LANE), "listing=\n{out}");

    drain(daemon);
}

// --- The target, and a password-gated endpoint --------------------------------------

/// The selector is position-free on this verb too, and `queue` is the first command with a
/// second positional for it to be threaded around. Both orders are driven against **one**
/// gated TCP daemon and the two `(code, stdout, stderr)` triples compared to each other,
/// rather than to two hand-written expectations.
///
/// The client runs from a *second* home carrying only a `top.afkd` password — the two-home TCP
/// pattern — so the password can only have come from config and the client's own state
/// directory holds no daemon at all.
#[test]
fn a_queues_target_reads_the_same_either_side_of_the_verb() {
    let port = free_loopback_port();
    let (dir, daemon) = daemon_with(
        &format!("daemon {{\n  listen   \"127.0.0.1:{port}\"\n  password \"s3cret\"\n}}\n"),
        &one_holder(),
    );
    assert!(
        wait_for_log(dir.path(), "tcp endpoint bound"),
        "the daemon never bound its TCP endpoint; log=\n{}",
        log(dir.path())
    );

    let client = client_home(Some("s3cret"));
    let target = format!("@127.0.0.1:{port}");
    // An absolute set is idempotent, so the two invocations are comparable: whichever order
    // the three arguments are typed in, the lane ends up at 2 and says so.
    let before = afkd(client.path(), &[&target, "queue", LANE, "2"]);
    let after = afkd(client.path(), &["queue", LANE, "2", &target]);
    assert_eq!(
        before, after,
        "`afkd @host queue lane n` and `afkd queue lane n @host` are not the same invocation"
    );
    assert_eq!(before.0, Some(0), "stderr=\n{}", before.2);
    assert_eq!(before.1, format!("{LANE}: capacity 2"));
    assert!(
        !before.1.contains("Password") && !before.2.contains("Password"),
        "a stored password must never prompt; {before:?}"
    );

    drain(daemon);
}

/// The gated endpoint from a home with **no** stored password, answered on **stdin**. The
/// daemon challenges, `prompt_password` falls back to an echoing read off a pipe, and the
/// redial carries the answer — so the challenge → prompt → redial path is driven with a real
/// password, not merely refused.
///
/// The prompt goes to stderr, so stdout stays exactly the one line a `$(…)` capture wants; the
/// daemon's own transcript is what proves the set crossed the gate. Reaped under a bounded
/// wait, so a redial that parks fails loudly instead of hanging the suite — and the stdin
/// handle is dropped before the wait, so the child cannot block on a second read.
#[test]
fn queue_over_a_gated_endpoint_reads_a_piped_password() {
    let port = free_loopback_port();
    let (dir, daemon) = daemon_with(
        &format!("daemon {{\n  listen   \"127.0.0.1:{port}\"\n  password \"s3cret\"\n}}\n"),
        &one_holder(),
    );
    assert!(
        wait_for_log(dir.path(), "tcp endpoint bound"),
        "the daemon never bound its TCP endpoint; log=\n{}",
        log(dir.path())
    );

    // A client home with no `top.afkd` password at all.
    let client = client_home(None);
    let endpoint = format!("127.0.0.1:{port}");
    let mut cmd = std::process::Command::new(bin_path());
    clear_layout_env(&mut cmd)
        .current_dir(client.path())
        .env("HOME", client.path())
        .args([&format!("@{endpoint}"), "queue", LANE, "2"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().expect("spawn afkd queue");
    {
        use std::io::Write as _;
        let mut stdin = child.stdin.take().expect("the child's stdin is piped");
        stdin.write_all(b"s3cret\n").expect("write the password");
    }
    let out = wait_or_kill(Daemon::new(child), BUDGET);
    let stdout = String::from_utf8_lossy(&out.stdout).trim_end().to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).trim_end().to_string();
    assert_eq!(
        out.status.code(),
        Some(0),
        "a piped password must work; stdout=\n{stdout}\nstderr=\n{stderr}"
    );
    assert_eq!(
        stdout,
        format!("{LANE}: capacity 2"),
        "the prompt must not land on stdout — a `$(…)` capture has to stay clean"
    );
    assert_eq!(
        stderr.matches("Password:").count(),
        1,
        "the endpoint is prompted for exactly once; stderr=\n{stderr}"
    );
    // The remote daemon really did it — read off its own transcript, not the client's word.
    assert!(
        wait_for_log(dir.path(), &format!(": queue {LANE} capacity 2")),
        "the set never crossed the gate; log=\n{}",
        log(dir.path())
    );

    drain(daemon);
}

/// The same endpoint from a home with no stored password and **no stdin**. The prompt reads
/// EOF (an empty answer), and the verb exits 1 naming the endpoint and the config key to set —
/// rather than redialling with an empty password and reporting the daemon's generic reject,
/// and rather than hanging on a terminal that is not there. The bounded reap proves the latter.
#[test]
fn queue_over_a_gated_endpoint_with_no_password_exits_one_naming_it() {
    let port = free_loopback_port();
    let (dir, daemon) = daemon_with(
        &format!("daemon {{\n  listen   \"127.0.0.1:{port}\"\n  password \"s3cret\"\n}}\n"),
        &one_holder(),
    );
    assert!(
        wait_for_log(dir.path(), "tcp endpoint bound"),
        "the daemon never bound its TCP endpoint; log=\n{}",
        log(dir.path())
    );

    let client = client_home(None);
    let endpoint = format!("127.0.0.1:{port}");
    let mut cmd = std::process::Command::new(bin_path());
    clear_layout_env(&mut cmd)
        .current_dir(client.path())
        .env("HOME", client.path())
        .args([&format!("@{endpoint}"), "queue", LANE, "2"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let out = wait_or_kill(Daemon::new(cmd.spawn().expect("spawn afkd queue")), BUDGET);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "a gated endpoint with no password fails; stderr=\n{err}"
    );
    assert!(
        // The key hint is production text, still spelled the v1 way.
        err.contains(&endpoint) && err.contains("top { password }"),
        "the refusal names the endpoint and the key to set; stderr=\n{err}"
    );
    // The daemon was never handed the command — the challenge came first.
    assert!(
        !log(dir.path()).contains("control from client"),
        "log=\n{}",
        log(dir.path())
    );

    drain(daemon);
}

// --- A draining daemon, and an unreachable one --------------------------------------

/// A **draining** daemon still takes the set (ADR-0026's 2026-10-07 amendment): a quit stops
/// services band by band, and a lane whose services' band has not been reached still runs
/// work — brownout narrows `shared.develop` mid-quit — so the capacity moves, at exit 0.
///
/// The moved half is a real read-back rather than an inference: with the daemon still
/// draining, a second `afkd queue <lane>` reads the new capacity off the **live** registry the
/// snapshot's capacities are stamped from, while `attach` itself works mid-drain.
///
/// The escalation is open-coded: the first interrupt has to land before the command is sent.
#[test]
fn queue_at_a_draining_daemon_is_served_and_moves_the_lane() {
    let (dir, daemon) = wedged_daemon_with(&[("lun", holder("    $ sleep 45\n")), ("ops", ops(1))]);
    assert!(
        wait_for_log(dir.path(), "loaded:"),
        "the daemon never finished loading; log=\n{}",
        log(dir.path())
    );
    // Wedge it: a run that cannot finish, so the first interrupt starts a drain that parks.
    let (code, _, err) = afkd(dir.path(), &["run", "lun.holder"]);
    assert_eq!(code, Some(0), "the run was accepted; stderr=\n{err}");
    let (code, out, err) = afkd(dir.path(), &["queue", LANE]);
    assert_eq!(code, Some(0), "stderr=\n{err}");
    assert_eq!(out, "1", "the lane starts at its declared capacity");

    daemon.signal(libc::SIGINT);
    assert!(
        daemon.wait_for_stderr_line(DRAIN_NOTICE, BUDGET),
        "the interrupt never began the drain"
    );

    let (code, out, err) = afkd(dir.path(), &["queue", LANE, "3"]);
    assert_eq!(
        code,
        Some(0),
        "a set mid-quit is served; stdout=\n{out}\nstderr=\n{err}"
    );
    assert_eq!(out, format!("{LANE}: capacity 3"));

    // …and the lane really moved, read back off the still-draining daemon.
    let (code, out, err) = afkd(dir.path(), &["queue", LANE]);
    assert_eq!(code, Some(0), "a read works mid-drain; stderr=\n{err}");
    assert_eq!(out, "3", "the served set moved the lane");

    daemon.signal(libc::SIGINT);
    assert_eq!(
        daemon.reap(BUDGET).status.code(),
        Some(130),
        "the forced quit exits 130"
    );
}

/// With nothing listening, the verb refuses with the same line `afkd top` prints — the same
/// `AttachError::unreachable`, naming the **address** for a TCP target. The address is a bare
/// IPv6 out of RFC 3849's documentation prefix for the reason `e2e_top.rs` states: it is never
/// routed, needs no resolver, and cannot meet a real daemon (a `0.0.0.0:8788` listener on this
/// host answers on every local address, `127.x` included).
#[test]
fn a_queue_at_an_unreachable_target_names_the_tcp_address() {
    let dir = tree("", &one_holder());

    for args in [
        vec!["@2001:db8::1", "queue"],
        vec!["@2001:db8::1", "queue", LANE],
        vec!["@2001:db8::1", "queue", LANE, "2"],
    ] {
        let (code, out, err) = afkd(dir.path(), &args);
        assert_eq!(
            code,
            Some(1),
            "`afkd {}` at an unreachable target; stdout=\n{out}",
            args.join(" ")
        );
        assert!(
            err.starts_with("afkd queue: ")
                && err.contains("no afkd daemon reachable at [2001:db8::1]:8788")
                && err.contains("`daemon { listen }`"),
            "the target reaches the dial with its default port, and a TCP miss points at the \
             daemon's endpoint; stderr=\n{err}"
        );
        assert!(
            !err.contains("refusing unrecognized input"),
            "the selector is accepted on this verb; stderr=\n{err}"
        );
    }

    // The local end of the same refusal names the socket path it resolved.
    let (code, _, err) = afkd(dir.path(), &["queue", LANE]);
    assert_eq!(code, Some(1));
    assert!(
        err.contains("no afkd daemon reachable")
            && err.contains(&socket_path(dir.path()).display().to_string()),
        "stderr=\n{err}"
    );
}

// --- The grammar at the real binary -----------------------------------------

/// The two grammar refusals, at the binary rather than at the parser: a run-only flag behind
/// the command word refuses by the canonical flag name, and a third positional is the ordinary
/// surplus refusal. Neither reaches a daemon — there is none here — so a refusal that fell
/// through to the attach would exit 1 and be caught.
///
/// Plus ADR-0029's escape hatch, extended to the eighth reserved word: only the **bare** word
/// is the verb, so a config file named `queue` is still runnable as `./queue` — proved by the
/// fault the run raises when it loads that file, which names the file rather than a lane.
#[test]
fn queue_refuses_the_run_only_flags_and_keeps_the_escape_hatch() {
    let dir = tree("", &one_holder());

    for flag in ["--log-format", "--managed"] {
        let args: Vec<&str> = if flag == "--log-format" {
            vec!["queue", "--log-format", "json"]
        } else {
            vec!["queue", "--managed"]
        };
        let (code, out, err) = afkd(dir.path(), &args);
        assert_eq!(code, Some(2), "`afkd {}`; stdout=\n{out}", args.join(" "));
        assert_eq!(err, format!("afkd: refusing unrecognized input: {flag}"));
    }

    let (code, _, err) = afkd(dir.path(), &["queue", LANE, "2", "extra"]);
    assert_eq!(
        code,
        Some(2),
        "a third positional is a usage error; stderr=\n{err}"
    );
    assert_eq!(
        err, "afkd: refusing unrecognized input: extra",
        "the surplus is named, with no `→` hint (that belongs to `top`'s retired positional)"
    );

    // The escape hatch: a config file literally named `queue`, run by path. It is deliberately
    // malformed — in no language at all — so the run refuses by *loading it*, which is the
    // proof that the word was read as a path and not as the verb (the verb would have dialled
    // a daemon instead).
    let hatch = dir_with_named_config("queue", "this is not valid afkd config\n");
    let (code, out, err) = afkd(hatch.path(), &["./queue"]);
    assert_eq!(
        code,
        Some(1),
        "the file is loaded and faults; stderr=\n{err}"
    );
    assert!(
        out.contains("queue") && out.contains("invalid"),
        "the findings card names the file that was loaded; stdout=\n{out}"
    );
    assert!(
        !err.contains("afkd queue: "),
        "`./queue` reached the verb instead of the loader; stderr=\n{err}"
    );
}

// --- The pause: `capacity 0` holds a lane ---------------------------------------------

/// A daemon **booted** on a lane declared `capacity 0` never grants the first run.
///
/// The ordering it pins is `QueueRegistry::slot`'s mint-at-1 versus `apply_capacity`'s write
/// of the declared capacity — both inside `build_first`, which returns `Ready` only after the
/// apply, and no service thread exists in that window.
///
/// **The negative assertion is guarded, and by the sharpest guard available:** after the
/// absence window the *same live daemon* is unpaused with `afkd queue ops.heavy 1`, and the
/// marker must then appear. Same process, same config, same trigger — the only thing that
/// changed is the lane — so the earlier absence is attributable to the pause and to nothing
/// else. A second daemon booted at capacity 1 would prove less.
///
/// It also shows the pause's honest depth: the member's trigger came due many times over the
/// window, but a service is one thread with a single coalescing pending slot, so the release
/// admits **one** run per member rather than one per missed beat.
#[test]
fn a_daemon_booted_on_a_paused_lane_never_grants_the_first_run() {
    let (dir, daemon) = daemon_with(
        "",
        &[
            (
                "lun",
                r#"import "ops"; import "core"; import "core:interval"

media_ingest :: service(interval) {
  every       1s
  queue       ops.heavy
  description "媒体 — ingest"

  on_run(run: core.Run) {
    $ touch ran.marker
  }
}
"#
                .to_string(),
            ),
            ("ops", ops(0)),
        ],
    );
    assert!(
        wait_for_log(dir.path(), "loaded:"),
        "the daemon never finished loading; log=\n{}",
        log(dir.path())
    );
    // The lane really is paused in the running daemon, read back off the slot rather than off
    // the file — so what follows is about the runtime lane, not about the declaration.
    let (code, out, err) = afkd(dir.path(), &["queue", LANE]);
    assert_eq!(code, Some(0), "the read exits 0; stderr=\n{err}");
    assert_eq!(out, "0", "the booted lane reports the declared pause");

    // The first run comes due within a second and parks. Its wait is the daemon's own word,
    // and until it is on the transcript an absent marker would prove nothing.
    assert!(
        wait_for_log(
            dir.path(),
            &format!("service lun.media_ingest: queued ({LANE})")
        ),
        "the member never came due at all; log=\n{}",
        log(dir.path())
    );
    // Several more trigger periods pass with the lane paused.
    std::thread::sleep(Duration::from_secs(3));
    assert!(
        !dir.path().join("ran.marker").exists(),
        "the paused lane granted a run; log=\n{}",
        log(dir.path())
    );

    // The guard: unpause the SAME daemon and the run lands.
    let (code, out, err) = afkd(dir.path(), &["queue", LANE, "1"]);
    assert_eq!(code, Some(0), "the release exits 0; stderr=\n{err}");
    assert_eq!(out, format!("{LANE}: capacity 1"));
    assert!(
        wait_for(&dir.path().join("ran.marker"), BUDGET),
        "the released lane never granted the run it was holding; log=\n{}",
        log(dir.path())
    );

    drain(daemon);
}

/// Quitting while a lane is paused **drains** — every waiter abandons on the stop token,
/// and no run is logged for a wait that never ran.
///
/// The shape that would hang if a paused lane's waiters could not be cut: two members parked
/// at the door of a lane that can never open, and a `SIGINT` that has to get past both. The
/// daemon's own clean exit is the "drains" claim (`drain` asserts it), and the absent markers
/// plus the absent `run_cmd` narration — in the transcript and in any run log — are the "no
/// run ran" claim.
///
/// Guarded like its sibling: both members are proved to be **in the line** first, so a fixture
/// whose runs never came due could not pass as a working pause.
#[test]
fn a_paused_lane_drains_on_quit_and_logs_no_run_for_the_wait() {
    let (dir, daemon) = daemon_with(
        "",
        &[
            (
                "lun",
                r#"import "ops"; import "core"; import "core:manual"

media_ingest :: service(manual) {
  queue       ops.heavy
  description "媒体 — ingest"

  on_run(run: core.Run) {
    $ touch ingest.marker
  }
}

sidecar :: service(manual) {
  queue ops.heavy

  on_run(run: core.Run) {
    $ touch sidecar.marker
  }
}
"#
                .to_string(),
            ),
            ("ops", ops(0)),
        ],
    );
    assert!(
        wait_for_log(dir.path(), "loaded:"),
        "the daemon never finished loading; log=\n{}",
        log(dir.path())
    );

    for service in ["lun.media_ingest", "lun.sidecar"] {
        let (code, _, err) = afkd(dir.path(), &["run", service]);
        assert_eq!(
            code,
            Some(0),
            "`{service}`'s run was accepted; stderr=\n{err}"
        );
        assert!(
            wait_for_log(dir.path(), &format!("service {service}: queued ({LANE})")),
            "`{service}` never parked at the paused lane; log=\n{}",
            log(dir.path())
        );
    }

    // The drain: `SIGINT`, and the daemon exits 0 rather than hanging on two cut waits.
    drain(daemon);

    for marker in ["ingest.marker", "sidecar.marker"] {
        assert!(
            !dir.path().join(marker).exists(),
            "a wait that never ran left `{marker}` behind; log=\n{}",
            log(dir.path())
        );
    }
    let transcript = log(dir.path());
    assert!(
        !transcript.contains("run_cmd: touch"),
        "a run body ran for a wait the pause never granted; log=\n{transcript}"
    );
    // The narration of a `$` line lives in the run's own `run.log`, so that is where a body
    // that ran would show.
    for service in ["lun.media_ingest", "lun.sidecar"] {
        for run_log in run_logs(dir.path(), service) {
            let body = std::fs::read_to_string(&run_log).unwrap_or_default();
            assert!(
                !body.contains("run_cmd: touch"),
                "a run body ran for a wait the pause never granted; {run_log:?}:\n{body}"
            );
        }
    }
    assert!(
        !transcript.contains("crashed"),
        "a cut wait faulted its service; log=\n{transcript}"
    );
}

// --- `daemon.reset_capacity`: code puts the declared capacity back --------------------------

/// A run that widens its lane from code and then resets it leaves the lane at the **declared**
/// capacity, on a running daemon: the reset finds the lane the config declares (it used to answer
/// `no queue ops.heavy is declared` for every lane, since the daemon's runner was never handed
/// the declared queues), narrates the same `afkd_queue` line and node `set_capacity` does, and
/// the daemon applies it.
///
/// The declared capacity is read back three ways, because each is a different surface: the
/// daemon's own control record, `afkd queue` off the live lane, and the run's `run.log` and
/// `trace.jsonl`. The widen to 4 comes first in every one of them, so a reset that silently
/// did nothing would read `4`.
#[test]
fn a_body_reset_restores_the_declared_capacity_on_a_running_daemon() {
    let (dir, daemon) = daemon_with(
        r#"resetter :: service(manual) {
  queue ops.heavy

  on_run(run: core.Run) {
    _ = daemon.set_capacity(ops.heavy, 4)
    r := daemon.reset_capacity(ops.heavy)
    if r != nil {
      fail(r.message)
    }
  }
}
"#,
        &[("ops", ops(2))],
    );
    assert!(
        wait_for_log(dir.path(), "loaded:"),
        "the daemon never finished loading; log=\n{}",
        log(dir.path())
    );

    let (code, _, err) = afkd(dir.path(), &["run", "resetter"]);
    assert_eq!(code, Some(0), "the run was accepted; stderr=\n{err}");
    let widened = format!("control from service resetter: queue {LANE} capacity 4");
    let reset = format!("control from service resetter: queue {LANE} capacity 2");
    assert!(
        wait_for_log(dir.path(), &reset),
        "the daemon never applied the reset; log=\n{}",
        log(dir.path())
    );
    let transcript = log(dir.path());
    assert!(
        transcript.find(&widened) < transcript.find(&reset),
        "the widen is recorded before the reset; log=\n{transcript}"
    );

    let (code, out, err) = afkd(dir.path(), &["queue", LANE]);
    assert_eq!(code, Some(0), "stderr=\n{err}");
    assert_eq!(out, "2", "the lane is back at its declared capacity");

    // The run's own record. Polled: the run's files close a moment after the daemon applies
    // the reset it reported.
    let narrated = |capacity: u32| format!("[OK] afkd_queue {LANE} (capacity {capacity})");
    let deadline = std::time::Instant::now() + BUDGET;
    let run_log = loop {
        let found = run_logs(dir.path(), "resetter")
            .into_iter()
            .map(|p| std::fs::read_to_string(p).unwrap_or_default())
            .find(|body| body.contains(&narrated(2)));
        if let Some(body) = found {
            break body;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no run.log narrates the reset; log=\n{}",
            log(dir.path())
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(
        run_log.find(&narrated(4)) < run_log.find(&narrated(2)),
        "the run narrates the widen, then the reset; run.log=\n{run_log}"
    );
    assert!(
        !run_log.contains("[ERR]") && !run_log.contains("[fail]"),
        "the reset faulted the run; run.log=\n{run_log}"
    );
    let traces: Vec<String> = run_traces(dir.path(), "resetter")
        .into_iter()
        .map(|p| std::fs::read_to_string(p).unwrap_or_default())
        .collect();
    assert!(
        traces.iter().any(|trace| trace.lines().any(|l| {
            l.contains(&format!("\"label\":\"afkd_queue {LANE}\""))
                && l.contains("\"detail\":\"capacity 2\"")
        })),
        "the reset opened no `afkd_queue` node; traces=\n{traces:?}"
    );

    drain(daemon);
}
