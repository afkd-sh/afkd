//! End-to-end **large snapshot** test: the CLI verbs against a daemon whose attach snapshot is
//! over the wire's 64 KiB line cap.
//!
//! The snapshot is the whole service list, one entry per service, so a daemon of a few hundred
//! services sends more than [`MAX_LINE`] in the one line. So the one-shot verbs dial as
//! one-shot clients, which the daemon sends no snapshot, and the daemon resolves their operand
//! itself, so a verb never reads a line the cap would refuse; only `afkd top`, which paints the
//! whole list, reads the snapshot, and reads it uncapped.
//!
//! The fixture is the one `e2e_queue.rs` builds, a lane `ops.heavy` with a manual `lun.holder` on
//! it, and a `big` package of manual services whose long, unicode descriptions are what make
//! the snapshot large.

use std::io::{BufRead, BufReader, Write};
use std::time::Duration;

use crate::common::*;

/// A generous bounded budget for every on-disk / process wait.
const BUDGET: Duration = Duration::from_secs(10);

/// The wire's line cap, which the snapshot must exceed: `afkd_wire::proto::MAX_LINE`.
const MAX_LINE: usize = 64 * 1024;

/// How many manual services the `big` package declares.
const SERVICES: usize = 160;

/// One description: long, wide and not ASCII, so a byte count and a char count disagree.
const DESCRIPTION: &str = "媒体のバックアップを毎晩実行する長い説明 — ünïcode 🛠️ ";

/// How many times [`DESCRIPTION`] repeats in one service's description: 170 characters, under
/// the 200 a description may have.
const DESCRIPTION_REPEATS: usize = 5;

/// The `ops` package declaring the lane `ops.heavy` at capacity 1.
const OPS: &str = "heavy :: queue {\n  capacity 1\n}\n";

/// The `lun` package's member `holder`, a manual service on `ops.heavy` whose run ends at once.
const HOLDER: &str = "import \"ops\"; import \"afkd\"; import \"svc:manual\"\n\n\
                      holder :: service(manual) {\n  queue ops.heavy\n\n  \
                      on_run proc(run: afkd.Run) {\n    $ true\n  }\n}\n";

/// The `big` package: [`SERVICES`] manual services `s000`, `s001`, … each with a long unicode
/// `description`.
fn big_package() -> String {
    let description = DESCRIPTION.repeat(DESCRIPTION_REPEATS);
    let services: Vec<String> = (0..SERVICES)
        .map(|n| {
            format!(
                "\ns{n:03} :: service(manual) {{\n  description \"{description}\"\n\n  \
                 on_run proc(run: afkd.Run) {{\n    $ true\n  }}\n}}\n"
            )
        })
        .collect();
    format!(
        "import \"afkd\"; import \"svc:manual\"\n{}",
        services.concat()
    )
}

/// Runs one `afkd` invocation against the daemon in `dir` and returns `(exit code, stdout,
/// stderr)`.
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

/// Drains the daemon and asserts it exited cleanly.
fn drain(daemon: Daemon) {
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly after the verbs; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The verbs and the dashboard work against a daemon whose snapshot is over the line cap: a
/// manual service runs, an unknown name is refused by name, a service stops, the lane table
/// lists, and `afkd top` paints the board from the whole list.
#[test]
fn the_verbs_and_top_work_against_a_snapshot_over_the_line_cap() {
    let big = big_package();
    let dir = dir_with_tree("", &[("big", big.as_str()), ("lun", HOLDER), ("ops", OPS)]);
    let daemon = spawn_headless(dir.path(), &[]);
    if !wait_for(&socket_path(dir.path()), BUDGET) {
        let out = wait_or_kill(daemon, Duration::from_secs(1));
        panic!(
            "the daemon never bound its control socket; stderr=\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert!(
        wait_for_log(dir.path(), "loaded:"),
        "the daemon never finished loading; log=\n{}",
        log(dir.path())
    );

    // The premise: the attach snapshot, read over a raw socket, is one line over the cap.
    let stream = std::os::unix::net::UnixStream::connect(socket_path(dir.path()))
        .expect("connect to the daemon's control socket");
    stream
        .set_read_timeout(Some(BUDGET))
        .expect("bound the read");
    let mut writer = stream.try_clone().expect("clone the socket for writing");
    let mut reader = BufReader::new(stream);
    writeln!(writer, r#"{{"afkd":"hello","proto":1}}"#).expect("send the hello");
    let mut welcome = String::new();
    reader.read_line(&mut welcome).expect("read the welcome");
    assert!(welcome.contains("welcome"), "{welcome}");
    let mut snapshot = String::new();
    reader.read_line(&mut snapshot).expect("read the snapshot");
    assert!(
        snapshot.len() > MAX_LINE,
        "the fixture's snapshot is {} bytes, not over the {MAX_LINE}-byte cap",
        snapshot.len()
    );
    drop((writer, reader));

    let (code, out, err) = afkd(dir.path(), &["run", "lun.holder"]);
    assert_eq!(code, Some(0), "run exits 0; stderr=\n{err}");
    assert!(out.contains("run started"), "run says it started: {out}");

    let (code, out, err) = afkd(dir.path(), &["stop", "big.nope"]);
    assert_eq!(code, Some(1), "an unknown name exits 1; stdout=\n{out}");
    assert!(
        err.contains("no service named big.nope"),
        "the refusal names the service: {err}"
    );
    assert!(
        !log(dir.path()).contains("big.nope"),
        "an unknown name is no control the daemon audits; log=\n{}",
        log(dir.path())
    );
    let (code, _, err) = afkd(dir.path(), &["stop", "lun.holder"]);
    assert_eq!(code, Some(0), "stop exits 0; stderr=\n{err}");

    let (code, out, err) = afkd(dir.path(), &["queue"]);
    assert_eq!(code, Some(0), "queue exits 0; stderr=\n{err}");
    assert!(
        out.contains("ops.heavy  capacity 1"),
        "the lane table lists the lane: {out}"
    );

    // `top` shows the whole list, so it reads the snapshot, whatever its size.
    let tui = spawn_captured(dir.path(), &["top"]);
    assert!(
        tui.wait_until(BUDGET, |s| s.contains("Service") && s.contains("big.s000")),
        "the board never painted a fixture service; last screen:\n{}",
        tui.screen()
    );
    drop(tui);

    drain(daemon);
}
