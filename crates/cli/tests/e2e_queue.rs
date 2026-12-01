//! End-to-end **queue verb** tests (ADR-0079 §2e): `afkd queue [NAME] [CAPACITY]` driven as a
//! real process against a real daemon over a real socket and a real TCP bind.
//!
//! The sibling of `e2e_control.rs`, and it shares that suite's observables: the process's own
//! stdout/stderr, its exit code, the daemon's transcript (`<state dir>/daemon.log`, ADR-0065 —
//! which records every control it is handed *before* it acts, so the log is also how "no
//! command was sent at all" is proved), and — the one this verb adds — **markers on disk**,
//! since a lane's capacity is only meaningful through the runs it admits. The reads answer off
//! the daemon's lane table, so a lane only `with queue(…)` blocks reach is listed and read, and
//! the table the `Queues` band seeds from counts a block's hold and wait — read here off a raw
//! attach's snapshot and its live `meta.lanes` broadcast.
//!
//! ## What is not driven here
//!
//! A daemon that sends no lane table (a build predating the snapshot's `lanes`) cannot be
//! spawned from this tree: there is one binary, and it sends the table unconditionally. That
//! skew is exercised where absence is actually interpreted — `queueclient`'s own reads, over a
//! snapshot omitting the key.

use std::time::Duration;

use crate::common::*;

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
        "import \"ops\"; import \"afkd\"; import \"svc:manual\"\n\nholder :: service(manual) {{\n  queue ops.heavy\n\n  \
         on_run proc(run: afkd.Run) {{\n{body}  }}\n}}\n"
    )
}

/// The fixture most cases share: [`LANE`] at capacity 1, with `lun.holder` on it running `$ true`.
fn one_holder() -> [(&'static str, String); 2] {
    [("lun", holder("    $ true\n")), ("ops", ops(1))]
}

/// Starts a daemon on a fresh home holding `main` and `packages` ([`dir_with_tree`]), and waits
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

/// Runs one `afkd` invocation against the daemon in `dir` and returns `(exit code, stdout,
/// stderr)`. Each invocation is its own process — that *is* the surface under test.
fn afkd(dir: &std::path::Path, args: &[&str]) -> (Option<i32>, String, String) {
    let out = run_subcommand_args(dir, args);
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

/// Polls the daemon's transcript until `needle` appears, up to [`BUDGET`] — the daemon-side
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

/// Drains the daemon and asserts it exited cleanly — the teardown every case ends with, so a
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

// --- a widen admits the waiting run, and the audit records it ---------------------------

/// The round trip an operator actually types. A lane of one with a run holding it and a
/// second run parked at its door; one `afkd queue ops.heavy 2` and the waiter runs.
///
/// Three properties, which only mean anything together: the verb prints the capacity the lane
/// **ended up at** and exits 0, the waiting run is admitted (a marker it could not otherwise
/// have written appears), and the daemon recorded the change with the lane and the number
/// (ADR-0065's `queue <lane> capacity <n>`), so a capacity set from a script is explicable the
/// next morning.
///
/// The sub-poll-slice half — that the waiter starts *at once* rather than sitting out a
/// stop poll — is the engine's own property and is measured there
/// (`queue.rs`'s `widening_a_lane_wakes_its_waiter_without_a_poll_slice`, against `STOP_POLL`).
/// Across a process boundary it is unmeasurable, so this proves the operator-visible half.
#[test]
fn queue_widen_admits_the_waiting_run_and_records_the_change() {
    let (dir, daemon) = daemon_with(
        r#"import "afkd"; import "svc:manual"
waiter :: service(manual) {
  queue ops.heavy

  on_run proc(run: afkd.Run) {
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

// --- a bad capacity refuses before anything dials -------------------------------------------

/// A capacity past the band's top, or not a whole number, is a usage refusal at exit **2**
/// naming the band, printed before a socket is touched. No daemon is needed to see that: this
/// home has none, so an invocation that dialled would exit 1 on the missing socket instead.
/// The bound is rebuilt from the constant the config layer and the daemon share, never typed
/// here, and `33` is the edge the widened band moved (`0` is a capacity, ADR-0079 §2h).
#[test]
fn a_bad_capacity_refuses_before_anything_dials() {
    let dir = tree("", &one_holder());
    let expected = format!(
        "afkd: queue capacity must be a whole number from 0 to {max}: \
         afkd queue NAME [0-{max}]",
        max = afkd_lang::MAX_QUEUE_CAPACITY
    );
    for capacity in ["33", "three", "2.5", ""] {
        let (code, out, err) = afkd(dir.path(), &["queue", LANE, capacity]);
        assert_eq!(
            code,
            Some(2),
            "`afkd queue {LANE} {capacity:?}` is a usage error; stdout=\n{out}\nstderr=\n{err}"
        );
        assert_eq!(err, expected, "`afkd queue {LANE} {capacity:?}`");
        assert!(out.is_empty(), "a refusal says nothing on stdout: {out}");
    }
}

// --- a password-gated endpoint ------------------------------------------------------------

/// The gated endpoint from a client home, answered on **stdin**. The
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

    // A client home, which runs no daemon of its own.
    let client = client_home();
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
    let stdout = String::from_utf8_lossy(&out.stdout).trim_end().to_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).trim_end().to_owned();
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

// --- The pause: `capacity 0` holds a lane ---------------------------------------------

/// A daemon **booted** on a lane declared `capacity 0` never grants the first run.
///
/// Pinned over the real boot path rather than by reading the
/// ordering: a real process, a real config, and a member whose
/// `interval` trigger comes due once a second, so a lane that granted even once would leave a
/// marker within the first period. The ordering it pins is `QueueRegistry::slot`'s mint-at-1
/// versus `apply_capacity`'s write of the declared capacity — both inside `build_first`,
/// which returns `Ready` only after the apply, and no service thread exists in that window.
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
                r#"import "ops"; import "afkd"; import "svc:interval"

media_ingest :: service(interval) {
  every       1s
  queue       ops.heavy
  description "媒体 — ingest"

  on_run proc(run: afkd.Run) {
    $ touch ran.marker
  }
}
"#
                .to_owned(),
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

// --- `with queue(…)`: a block on one place of a lane ----------------------------------------

/// The no-lane service whose run takes [`LANE`] for its one middle block, between markers. It
/// keeps only a failed run, the default, so its run in flight lives in the live base under
/// `TMPDIR`.
const BLOCKER: &str = r#"import "afkd"; import "svc:manual"
blocker :: service(manual) {
  on_run proc(run: afkd.Run) {
    $ touch before.marker
    with queue(ops.heavy) {
      $ touch "inside 重い.marker"
    }
    $ touch after.marker
  }
}
"#;

/// `afkd runs blocker`'s newest row, once `wanted` holds of it, up to [`BUDGET`]. `endpoint`
/// asks that daemon from `dir`, a client home of its own, where the row follows the daemon's
/// line and the header.
fn blocker_outcome(
    dir: &std::path::Path,
    endpoint: Option<&str>,
    wanted: impl Fn(&str) -> bool,
) -> String {
    let target = endpoint.map(|endpoint| format!("@{endpoint}"));
    let args: Vec<&str> = target
        .iter()
        .map(String::as_str)
        .chain(["runs", "blocker"])
        .collect();
    let deadline = std::time::Instant::now() + BUDGET;
    loop {
        let (_, out, _) = afkd(dir, &args);
        let row = out
            .lines()
            .nth(1 + usize::from(endpoint.is_some()))
            .unwrap_or_default()
            .to_owned();
        if wanted(&row) || std::time::Instant::now() >= deadline {
            return row;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// `afkd runs blocker`'s refusal once it lists no run, up to [`BUDGET`]: `(exit code, stdout,
/// stderr)` of the last try.
fn blocker_unlisted(
    dir: &std::path::Path,
    endpoint: Option<&str>,
) -> (Option<i32>, String, String) {
    let target = endpoint.map(|endpoint| format!("@{endpoint}"));
    let args: Vec<&str> = target
        .iter()
        .map(String::as_str)
        .chain(["runs", "blocker"])
        .collect();
    let deadline = std::time::Instant::now() + BUDGET;
    loop {
        let answer = afkd(dir, &args);
        if answer.0 == Some(1) || std::time::Instant::now() >= deadline {
            return answer;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// While a lane member holds the lane, the run's step before the block has run, the block's has
/// not, and every surface reads the run as waiting on the lane: the daemon's transcript, `afkd
/// runs`' OUTCOME on this host and asked of the daemon from a client home whose own `TMPDIR`
/// holds nothing, `afkd trace` of the run, `status.json` and the `afkd status` line. The run
/// keeps no dir of its own, so each read finds it in the live base. Released, the block runs
/// and so does the step after it, and the run ends clean, so it lists nowhere.
#[test]
fn a_with_queue_block_waits_on_the_lane_and_shows_it() {
    let port = free_loopback_port();
    let endpoint = format!("127.0.0.1:{port}");
    let (dir, daemon) = daemon_with(
        &format!("{BLOCKER}\ndaemon {{\n  listen   \"{endpoint}\"\n  password nil\n}}\n"),
        &[
            (
                "lun",
                holder(
                    "    $ touch held.marker\n    \
                     $ for _ in $(seq 200); do [ -f release.marker ] && break; sleep 0.05; done\n",
                ),
            ),
            ("ops", ops(1)),
        ],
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
    assert!(
        wait_for(&dir.path().join("held.marker"), BUDGET),
        "the holder never took the lane; log=\n{}",
        log(dir.path())
    );
    let (code, _, err) = afkd(dir.path(), &["run", "blocker"]);
    assert_eq!(
        code,
        Some(0),
        "the blocker's run was accepted; stderr=\n{err}"
    );
    assert!(wait_for(&dir.path().join("before.marker"), BUDGET));
    assert!(
        wait_for_log(dir.path(), &format!("service blocker: queued ({LANE})")),
        "the block never waited on the lane; log=\n{}",
        log(dir.path())
    );
    assert!(
        !dir.path().join("inside 重い.marker").exists(),
        "the block ran on a lane its holder still held"
    );

    let waiting = |row: &str| row.ends_with(&format!("waiting on {LANE}"));
    let row = blocker_outcome(dir.path(), None, waiting);
    assert!(
        waiting(&row),
        "`afkd runs` does not read the run as waiting: {row:?}"
    );
    let client = client_home();
    let remote = blocker_outcome(client.path(), Some(&endpoint), waiting);
    assert!(
        waiting(&remote),
        "`afkd @{endpoint} runs` does not read the run as waiting: {remote:?}"
    );
    let run = row
        .split_whitespace()
        .nth(1)
        .expect("the row's RUN column")
        .to_owned();
    assert_eq!(
        remote.split_whitespace().nth(1),
        Some(run.as_str()),
        "the two transports list another run: {row:?} vs {remote:?}"
    );
    assert!(
        temp_runs_root(dir.path())
            .join("blocker")
            .join(&run)
            .is_dir(),
        "the run in flight is not in the live base: {run}"
    );
    let (code, tree, err) = afkd(dir.path(), &["trace", &format!("blocker/{run}")]);
    assert_eq!(
        code,
        Some(0),
        "`afkd trace` of the live run; stderr=\n{err}"
    );
    // The run's root and the step that ran; the wait on the lane draws no line.
    for node in ["on_run", "touch before.marker"] {
        assert!(
            tree.contains(node),
            "the traced tree lacks {node:?}:\n{tree}"
        );
    }
    assert!(
        !tree.contains(LANE),
        "a queue wait draws no line in the traced tree:\n{tree}"
    );
    let status: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(state_dir(dir.path()).join("status.json")).unwrap(),
    )
    .unwrap();
    let entry = status["services"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "blocker")
        .expect("the blocker's status entry");
    assert_eq!(entry["state"], "queued", "{entry}");
    assert_eq!(entry["breadcrumb"], format!("queue {LANE}"), "{entry}");
    assert!(entry["run_started_ms"].as_u64().is_some(), "{entry}");
    let (code, out, err) = afkd(dir.path(), &["status"]);
    assert_eq!(code, Some(0), "stderr=\n{err}");
    let line = out
        .lines()
        .find(|l| l.contains("blocker"))
        .unwrap_or_else(|| panic!("no blocker line: {out}"));
    assert!(line.contains(&format!("[queue {LANE}]")), "{line}");

    std::fs::write(dir.path().join("release.marker"), "").unwrap();
    assert!(
        wait_for(&dir.path().join("after.marker"), BUDGET),
        "the released block never ran; log=\n{}",
        log(dir.path())
    );
    assert!(dir.path().join("inside 重い.marker").exists());
    for (home, endpoint) in [(dir.path(), None), (client.path(), Some(endpoint.as_str()))] {
        let (code, out, err) = blocker_unlisted(home, endpoint);
        assert_eq!(
            code,
            Some(1),
            "{endpoint:?}: the clean run still lists; stdout=\n{out}\nstderr=\n{err}"
        );
        assert!(
            !out.contains(&run),
            "{endpoint:?}: the clean run still lists:\n{out}"
        );
    }
    assert!(
        !temp_runs_root(dir.path()).join("blocker").exists(),
        "the clean run left its live dir behind"
    );
    assert!(
        !runs_root(dir.path()).join("blocker").exists(),
        "the clean run was kept"
    );

    drain(daemon);
}

/// A block on a paused lane waits though nobody holds the lane, and `afkd queue` lets it in:
/// the same capacity call `afkd.set_capacity` ends in.
#[test]
fn a_with_queue_block_on_a_paused_lane_waits_for_afkd_queue() {
    let (dir, daemon) = daemon_with(BLOCKER, &[("lun", holder("    $ true\n")), ("ops", ops(0))]);
    assert!(
        wait_for_log(dir.path(), "loaded:"),
        "the daemon never finished loading; log=\n{}",
        log(dir.path())
    );
    let (code, _, err) = afkd(dir.path(), &["run", "blocker"]);
    assert_eq!(
        code,
        Some(0),
        "the blocker's run was accepted; stderr=\n{err}"
    );
    assert!(
        wait_for_log(dir.path(), &format!("service blocker: queued ({LANE})")),
        "the block never waited on the paused lane; log=\n{}",
        log(dir.path())
    );
    std::thread::sleep(Duration::from_secs(1));
    assert!(
        !dir.path().join("inside 重い.marker").exists(),
        "the paused lane admitted the block"
    );

    let (code, out, err) = afkd(dir.path(), &["queue", LANE, "1"]);
    assert_eq!(code, Some(0), "the release exits 0; stderr=\n{err}");
    assert_eq!(out, format!("{LANE}: capacity 1"));
    assert!(
        wait_for(&dir.path().join("after.marker"), BUDGET),
        "the released lane never admitted the block; log=\n{}",
        log(dir.path())
    );
    assert!(dir.path().join("inside 重い.marker").exists());

    drain(daemon);
}

/// A service on the lane of one runs a `with queue` on that same lane, and `parallel` branches
/// inside it on the lane again: the run already holds the lane, so every block goes straight
/// through and the run ends instead of waiting on itself.
#[test]
fn a_with_queue_block_on_the_services_own_lane_takes_no_second_place() {
    let (dir, daemon) = daemon_with(
        "",
        &[
            (
                "lun",
                holder(
                    "    $ true\n    \
                     with queue(ops.heavy) {\n      \
                       parallel {\n        \
                         with queue(ops.heavy) {\n          $ touch a.marker\n        }\n        \
                         with queue(ops.heavy) {\n          $ touch \"b ✓.marker\"\n        }\n      \
                       }\n    \
                     }\n",
                ),
            ),
            ("ops", ops(1)),
        ],
    );
    assert!(
        wait_for_log(dir.path(), "loaded:"),
        "the daemon never finished loading; log=\n{}",
        log(dir.path())
    );
    let (code, _, err) = afkd(dir.path(), &["run", "lun.holder"]);
    assert_eq!(code, Some(0), "the run was accepted; stderr=\n{err}");
    assert!(
        wait_for(&dir.path().join("a.marker"), BUDGET)
            && wait_for(&dir.path().join("b ✓.marker"), BUDGET),
        "a block on the run's own lane waited on itself; log=\n{}",
        log(dir.path())
    );
    assert!(
        !log(dir.path()).contains("service lun.holder: queued"),
        "the run waited on its own lane; log=\n{}",
        log(dir.path())
    );

    drain(daemon);
}

/// The card's config: two lanes declared in the main package, `heavy` held by a member's run
/// and `gpu` reached by nothing but a `with queue(gpu)` block, and a run on no lane whose
/// block waits on `heavy`.
const TWO_LANES: &str = r#"import "afkd"; import "svc:manual"

heavy :: queue
gpu :: queue

holder :: service(manual) {
  queue heavy
  on_run proc(run: afkd.Run) {
    $ touch held.marker
    $ for _ in $(seq 200); do [ -f release.marker ] && break; sleep 0.05; done
  }
}

blocker :: service(manual) {
  on_run proc(run: afkd.Run) {
    $ true
    with queue(heavy) {
      $ touch "inside 重い.marker"
    }
    with queue(gpu) {
      $ touch after.marker
    }
  }
}
"#;

/// Reads one frame off a raw attach, as JSON.
fn next_frame(mut reader: impl std::io::BufRead) -> serde_json::Value {
    let mut line = String::new();
    assert!(
        reader.read_line(&mut line).expect("read a frame") > 0,
        "the daemon hung up"
    );
    serde_json::from_str(line.trim()).expect("a frame is one JSON line")
}

/// The lanes a frame carries, as `(name, capacity, held, waiting)`.
fn lanes_of(frame: &serde_json::Value) -> Vec<(String, u64, u64, u64)> {
    frame["lanes"]
        .as_array()
        .unwrap_or_else(|| panic!("no lanes on {frame}"))
        .iter()
        .map(|lane| {
            let count = |key: &str| lane[key].as_u64().expect("a count");
            (
                lane["name"].as_str().expect("a name").to_owned(),
                count("capacity"),
                count("held"),
                count("waiting"),
            )
        })
        .collect()
}

/// The lane readings come off the daemon's registry, not the services' `queue` settings: a
/// lane only a `with queue(…)` block reaches is listed and read, and a block waiting on a
/// lane is counted on it, in the attach snapshot the `Queues` band seeds from. Released, the
/// live `meta.lanes` broadcast brings every count back to zero.
#[test]
fn with_queue_lanes_are_listed_and_counted_while_a_block_waits() {
    use std::io::{BufReader, Write as _};

    let (dir, daemon) = daemon_with(TWO_LANES, &[]);
    assert!(
        wait_for_log(dir.path(), "loaded:"),
        "the daemon never finished loading; log=\n{}",
        log(dir.path())
    );
    let (code, _, err) = afkd(dir.path(), &["run", "holder"]);
    assert_eq!(
        code,
        Some(0),
        "the holder's run was accepted; stderr=\n{err}"
    );
    assert!(
        wait_for(&dir.path().join("held.marker"), BUDGET),
        "the holder never took the lane; log=\n{}",
        log(dir.path())
    );
    let (code, _, err) = afkd(dir.path(), &["run", "blocker"]);
    assert_eq!(
        code,
        Some(0),
        "the blocker's run was accepted; stderr=\n{err}"
    );
    assert!(
        wait_for_log(dir.path(), "service blocker: queued (heavy)"),
        "the block never waited on the lane; log=\n{}",
        log(dir.path())
    );

    let (code, out, err) = afkd(dir.path(), &["queue"]);
    assert_eq!(code, Some(0), "the listing exits 0; stderr=\n{err}");
    assert_eq!(out, "gpu    capacity 1\nheavy  capacity 1");
    let (code, out, err) = afkd(dir.path(), &["queue", "gpu"]);
    assert_eq!(
        code,
        Some(0),
        "a lane only a block reaches reads; stderr=\n{err}"
    );
    assert_eq!(out, "1");

    let stream = std::os::unix::net::UnixStream::connect(socket_path(dir.path()))
        .expect("connect to the daemon's control socket");
    stream
        .set_read_timeout(Some(BUDGET))
        .expect("bound the read");
    let mut writer = stream.try_clone().expect("clone the socket for writing");
    let mut reader = BufReader::new(stream);
    writeln!(writer, r#"{{"afkd":"hello","proto":1}}"#).expect("send the hello");
    assert_eq!(next_frame(&mut reader)["afkd"], "welcome");
    let snapshot = next_frame(&mut reader);
    assert_eq!(snapshot["meta"], "snapshot", "{snapshot}");
    assert_eq!(
        lanes_of(&snapshot),
        [("gpu".to_owned(), 1, 0, 0), ("heavy".to_owned(), 1, 1, 1)],
        "the snapshot does not count the block's wait"
    );
    assert!(!dir.path().join("inside 重い.marker").exists());

    std::fs::write(dir.path().join("release.marker"), "").unwrap();
    let deadline = std::time::Instant::now() + BUDGET;
    loop {
        assert!(
            std::time::Instant::now() < deadline,
            "no lanes broadcast read the released lanes; log=\n{}",
            log(dir.path())
        );
        let frame = next_frame(&mut reader);
        if frame["meta"] == "lanes"
            && lanes_of(&frame) == [("gpu".to_owned(), 1, 0, 0), ("heavy".to_owned(), 1, 0, 0)]
        {
            break;
        }
    }
    assert!(
        wait_for(&dir.path().join("after.marker"), BUDGET),
        "the released blocks never ran; log=\n{}",
        log(dir.path())
    );
    assert!(dir.path().join("inside 重い.marker").exists());
    drop(writer);

    drain(daemon);
}

// --- a script reads a lane's capacity as it is now --------------------------------------------

/// A manual service off the lane that reads [`LANE`]'s capacity, sets it from code, reads it,
/// restores the declared one and reads it again, then writes the three reads, each `-1` where
/// it came back an `Err`, to `capacity.marker`. The set and the restore name the lane in
/// another case, which finds it as `afkd queue` does.
const PROBE: &str = r#"import "afkd"; import "std:int"; import "svc:manual"

probe :: service(manual) {
  on_run proc(run: afkd.Run) {
    before := ok(afkd.get_capacity("ops.heavy")) ?? -1
    _ = afkd.set_capacity("OPS.Heavy", 3)
    during := ok(afkd.get_capacity("ops.heavy")) ?? -1
    _ = afkd.reset_capacity("Ops.HEAVY")
    after := ok(afkd.get_capacity("ops.heavy")) ?? -1
    $ echo #{int.to_str(before)} #{int.to_str(during)} #{int.to_str(after)} > capacity.marker
  }
}
"#;

/// Polls `capacity.marker` in `dir` until it reads `want`, up to [`BUDGET`]. The shell's
/// redirect makes the file before it writes the line, so its existence proves nothing.
fn wait_for_capacity(dir: &std::path::Path, want: &str) -> bool {
    let deadline = std::time::Instant::now() + BUDGET;
    loop {
        let read = std::fs::read_to_string(dir.join("capacity.marker")).unwrap_or_default();
        if read.trim_end() == want {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// `afkd.get_capacity` reads the lane the daemon runs on, through the real daemon: first the
/// declared capacity, the one a code `afkd.set_capacity` set and the declared one
/// `afkd.reset_capacity` put back; then, after `afkd queue ops.heavy 2`, the capacity the
/// CLI set.
#[test]
fn get_capacity_reads_the_declared_the_set_and_the_reset_capacity() {
    let (dir, daemon) = daemon_with(PROBE, &[("ops", ops(1))]);
    assert!(
        wait_for_log(dir.path(), "loaded:"),
        "the daemon never finished loading; log=\n{}",
        log(dir.path())
    );

    let (code, _, err) = afkd(dir.path(), &["run", "probe"]);
    assert_eq!(
        code,
        Some(0),
        "the probe's run was accepted; stderr=\n{err}"
    );
    assert!(
        wait_for_capacity(dir.path(), "1 3 1"),
        "the probe did not read 1, 3 and 1; marker={:?} log=\n{}",
        std::fs::read_to_string(dir.path().join("capacity.marker")),
        log(dir.path())
    );

    std::fs::remove_file(dir.path().join("capacity.marker")).unwrap();
    let (code, out, err) = afkd(dir.path(), &["queue", LANE, "2"]);
    assert_eq!(code, Some(0), "the set exits 0; stderr=\n{err}");
    assert_eq!(out, format!("{LANE}: capacity 2"));
    let (code, _, err) = afkd(dir.path(), &["run", "probe"]);
    assert_eq!(
        code,
        Some(0),
        "the probe's run was accepted; stderr=\n{err}"
    );
    assert!(
        wait_for_capacity(dir.path(), "2 3 1"),
        "the probe did not read the CLI's 2 first; marker={:?} log=\n{}",
        std::fs::read_to_string(dir.path().join("capacity.marker")),
        log(dir.path())
    );

    drain(daemon);
}

// --- `with unqueue(…)`: a block that gives its place back --------------------------------------

/// Polls `afkd status` until the line of `service` holds `needle`, up to [`BUDGET`].
fn wait_for_status(dir: &std::path::Path, service: &str, needle: &str) -> bool {
    let deadline = std::time::Instant::now() + BUDGET;
    loop {
        let (_, out, _) = afkd(dir, &["status"]);
        if out
            .lines()
            .any(|line| line.contains(service) && line.contains(needle))
        {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The lane `agents`, of one place, with a service `first` on it that gives its place back for a
/// sleep of two seconds, and a service `second` on it that runs while it sleeps.
const SERVICE_LANE: &str = r#"import "afkd"; import "svc:manual"

agents :: queue { capacity 1 }

first :: service(manual) {
  queue agents
  on_run proc(run: afkd.Run) {
    $ touch first_in.marker
    with unqueue(agents) {
      $ touch inside.marker
      $ sleep 2
    }
    $ if [ -f second_done.marker ]; then touch ordered.marker; fi
    $ touch first_done.marker
  }
}

second :: service(manual) {
  queue agents
  on_run proc(run: afkd.Run) {
    $ touch second.marker
    $ touch second_done.marker
  }
}
"#;

/// The card's first case: a run on the lane of one gives its service's place back for a block
/// that sleeps, and another service's run on the lane starts and ends in that sleep, before the
/// first goes on. Its marker is written only if the second's was there when the block ended.
#[test]
fn an_unqueue_gives_a_services_place_to_the_next_run_on_the_lane() {
    let (dir, daemon) = daemon_with(SERVICE_LANE, &[]);
    assert!(
        wait_for_log(dir.path(), "loaded:"),
        "the daemon never finished loading; log=\n{}",
        log(dir.path())
    );
    let (code, _, err) = afkd(dir.path(), &["run", "first"]);
    assert_eq!(code, Some(0), "the first run was accepted; stderr=\n{err}");
    assert!(
        wait_for(&dir.path().join("inside.marker"), BUDGET),
        "the first run never entered its block; log=\n{}",
        log(dir.path())
    );
    let (code, _, err) = afkd(dir.path(), &["run", "second"]);
    assert_eq!(code, Some(0), "the second run was accepted; stderr=\n{err}");
    assert!(
        wait_for(&dir.path().join("first_done.marker"), BUDGET),
        "the first run never went on; log=\n{}",
        log(dir.path())
    );
    assert!(
        dir.path().join("second_done.marker").exists(),
        "the second run did not run on the place the first gave back"
    );
    assert!(
        dir.path().join("ordered.marker").exists(),
        "the second run had not ended before the first went on; log=\n{}",
        log(dir.path())
    );

    drain(daemon);
}

/// The lane `gpu`, of one place, taken by a block of `taker`, a run on no lane, which gives that
/// place back for a sleep, and a service `other` on `gpu` that runs while it sleeps.
const BLOCK_LANE: &str = r#"import "afkd"; import "svc:manual"

gpu :: queue { capacity 1 }

taker :: service(manual) {
  on_run proc(run: afkd.Run) {
    $ touch before.marker
    with queue(gpu) {
      $ touch held.marker
      with unqueue(gpu) {
        $ touch inside.marker
        $ sleep 2
      }
      $ if [ -f other_done.marker ]; then touch ordered.marker; fi
    }
    $ touch taker_done.marker
  }
}

other :: service(manual) {
  queue gpu
  on_run proc(run: afkd.Run) {
    $ touch other.marker
    $ touch other_done.marker
  }
}
"#;

/// The same for a place a `with queue(gpu)` block took, in a run on no lane of its own.
#[test]
fn an_unqueue_gives_a_blocks_place_to_a_run_of_a_service_on_the_lane() {
    let (dir, daemon) = daemon_with(BLOCK_LANE, &[]);
    assert!(
        wait_for_log(dir.path(), "loaded:"),
        "the daemon never finished loading; log=\n{}",
        log(dir.path())
    );
    let (code, _, err) = afkd(dir.path(), &["run", "taker"]);
    assert_eq!(
        code,
        Some(0),
        "the taker's run was accepted; stderr=\n{err}"
    );
    assert!(
        wait_for(&dir.path().join("inside.marker"), BUDGET),
        "the taker never entered its unqueue block; log=\n{}",
        log(dir.path())
    );
    let (code, _, err) = afkd(dir.path(), &["run", "other"]);
    assert_eq!(code, Some(0), "the other run was accepted; stderr=\n{err}");
    assert!(
        wait_for(&dir.path().join("taker_done.marker"), BUDGET),
        "the taker never went on; log=\n{}",
        log(dir.path())
    );
    assert!(
        dir.path().join("other_done.marker").exists(),
        "the other run did not run on the place the block gave back"
    );
    assert!(
        dir.path().join("ordered.marker").exists(),
        "the other run had not ended before the taker went on; log=\n{}",
        log(dir.path())
    );

    drain(daemon);
}

/// A run on `agents` in a `with queue(gpu)` block that gives both places back, `agents` outside
/// and `gpu` inside it, and two lane-mates that hold each lane until a marker lets them go.
const NESTED_LANES: &str = r#"import "afkd"; import "svc:manual"

agents :: queue { capacity 1 }
gpu :: queue { capacity 1 }

nester :: service(manual) {
  queue agents
  on_run proc(run: afkd.Run) {
    with queue(gpu) {
      with unqueue(agents) {
        with unqueue(gpu) {
          $ touch inside.marker
          $ for _ in $(seq 200); do [ -f work.marker ] && break; sleep 0.05; done
        }
        $ touch middle.marker
      }
      $ touch back.marker
    }
    $ touch done.marker
  }
}

gpu_mate :: service(manual) {
  queue gpu
  on_run proc(run: afkd.Run) {
    $ touch gpu_mate.marker
    $ for _ in $(seq 200); do [ -f gpu_release.marker ] && break; sleep 0.05; done
  }
}

agents_mate :: service(manual) {
  queue agents
  on_run proc(run: afkd.Run) {
    $ touch agents_mate.marker
    $ for _ in $(seq 200); do [ -f agents_release.marker ] && break; sleep 0.05; done
  }
}
"#;

/// Two places given back by nested blocks are taken back as each block ends, innermost first.
/// Lane-mates hold both lanes while the run's inner block ends: it queues on `gpu`, and on
/// `agents` only once it holds `gpu` again, which a retake in the other order would not show.
#[test]
fn nested_unqueues_take_their_places_back_innermost_first() {
    let (dir, daemon) = daemon_with(NESTED_LANES, &[]);
    assert!(
        wait_for_log(dir.path(), "loaded:"),
        "the daemon never finished loading; log=\n{}",
        log(dir.path())
    );
    let (code, _, err) = afkd(dir.path(), &["run", "nester"]);
    assert_eq!(
        code,
        Some(0),
        "the nester's run was accepted; stderr=\n{err}"
    );
    assert!(
        wait_for(&dir.path().join("inside.marker"), BUDGET),
        "the nester never entered its blocks; log=\n{}",
        log(dir.path())
    );
    // Both lanes are free, so each lane-mate takes the place the run gave back.
    for mate in ["gpu_mate", "agents_mate"] {
        let (code, _, err) = afkd(dir.path(), &["run", mate]);
        assert_eq!(code, Some(0), "{mate}'s run was accepted; stderr=\n{err}");
        assert!(
            wait_for(&dir.path().join(format!("{mate}.marker")), BUDGET),
            "{mate} never took its lane; log=\n{}",
            log(dir.path())
        );
    }

    // The inner block ends: the run queues on `gpu` first, and has gone on nowhere.
    std::fs::write(dir.path().join("work.marker"), "").unwrap();
    assert!(
        wait_for_status(dir.path(), "nester", "[queue gpu]"),
        "the run did not queue on the inner lane first; log=\n{}",
        log(dir.path())
    );
    assert!(!dir.path().join("middle.marker").exists());

    // `gpu` freed, the run holds it, goes on to the end of the outer block and queues on
    // `agents` for its place there.
    std::fs::write(dir.path().join("gpu_release.marker"), "").unwrap();
    assert!(
        wait_for(&dir.path().join("middle.marker"), BUDGET),
        "the run never took `gpu` again; log=\n{}",
        log(dir.path())
    );
    assert!(
        wait_for_status(dir.path(), "nester", "[queue agents]"),
        "the run did not queue on the outer lane next; log=\n{}",
        log(dir.path())
    );
    assert!(!dir.path().join("back.marker").exists());

    std::fs::write(dir.path().join("agents_release.marker"), "").unwrap();
    assert!(
        wait_for(&dir.path().join("done.marker"), BUDGET),
        "the run never took `agents` again; log=\n{}",
        log(dir.path())
    );
    assert!(dir.path().join("back.marker").exists());

    drain(daemon);
}
