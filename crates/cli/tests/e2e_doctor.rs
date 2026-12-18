//! End-to-end **`afk @host doctor`** tests (ADR-0014, ADR-0079 §2f): the readiness pass
//! driven as a real process against a real daemon over a real TCP bind.
//!
//! The sibling of `e2e_status.rs` / `e2e_runs.rs` — same two-home prologue, same `daemon_with`
//! / `free_loopback_port` / `wait_for_log` barriers, no PTY: `doctor` has no terminal, so the
//! observables are the process's own stdout/stderr and its exit code.
//!
//! ## Why the fixture writes its own tools
//!
//! The parity test is a **byte** comparison between two real process outputs, so every row in them
//! has to be deterministic. Whatever `claude` or `python3` a developer's host happens to carry
//! would print its own version string into the reason column, so the fixture writes stubs that
//! answer their `--version`-class probes with fixed lines and puts *only that directory* on `PATH`
//! — which also makes the not-ready arm exact: an empty bin dir means the binaries are absent, not
//! merely a different build.
//!
//! The third row is a **skill** probe against `@afkd/telegram/telegram`, which resolves out
//! of a plugin the fixture installs in the daemon's home. The local and remote passes both
//! read that one home, so its `found at` path is the same bytes in both. Three rows of unequal
//! label width, one carrying a `→` target and two not, is what puts the renderer's aligned
//! columns on the comparison rather than a single trivial line.

use std::time::Duration;

use crate::common::*;

/// A generous bounded budget for every on-disk / process wait, matching `e2e_status.rs`: a
/// never-satisfied predicate fails loudly well before the test binary's own timeout.
const BUDGET: Duration = Duration::from_secs(10);

/// The endpoint password every gated fixture shares. A **real** one, not the literal
/// `password nil` opt-out: an unauthenticated endpoint refuses the query outright (the
/// readiness pass is the one served query that spawns processes).
const PASSWORD: &str = "s3cret";

/// The `lunchbox` package both arms of the parity case check — one `claude` agent, which
/// declares the `claude` executable, carrying a skill from an installed plugin, which in turn
/// declares that skill's own host tool. Realistic rather than minimal: three probes across two
/// kinds means the compared bytes carry the renderer's aligned label/target/detail columns —
/// rows of unequal label width, one with a `→` target and two without — rather than one
/// trivial line.
const LUNCHBOX: &str = r#"import "afkd"; import "svc:interval"
poster :: agent(claude) {
  model  "opus"
  skills "@afkd/telegram/telegram"
}

develop :: service(interval) {
  every 1h
  jail  unconfined

  on_run proc(run: afkd.Run) {
    _ = ask poster("post it")
  }
}
"#;

/// A free loopback port, taken by binding `:0` and releasing it (the `e2e_top.rs` idiom).
fn free_loopback_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
    let port = listener.local_addr().expect("local_addr").port();
    drop(listener);
    port
}

/// The entry's `daemon { }` block binding the TCP endpoint on `port` behind `password`
/// (`nil` or a quoted secret).
fn daemon_block(port: u16, password: &str) -> String {
    format!("daemon {{\n  listen   \"127.0.0.1:{port}\"\n  password {password}\n}}\n")
}

/// [`LUNCHBOX`] behind a password-gated TCP `listen` on `port` — the daemon side's `main`.
fn daemon_config(port: u16) -> String {
    daemon_block(port, &format!("\"{PASSWORD}\""))
}

/// A fresh home holding `main` and the [`LUNCHBOX`] package, with the stand-in
/// `@afkd/telegram` its agent's skill comes from installed.
fn lunchbox_home(main: &str) -> tempfile::TempDir {
    let dir = dir_with_tree(main, &[("lunchbox", LUNCHBOX)]);
    plant_telegram_plugin(dir.path());
    dir
}

/// Starts a daemon on a [`lunchbox_home`] holding `main` with `PATH` pinned to `bin`, and
/// waits for its control socket **and** its TCP endpoint.
fn daemon_with(main: &str, bin: &std::path::Path) -> (tempfile::TempDir, Daemon) {
    let dir = lunchbox_home(main);
    let daemon = spawn_headless_with_env(dir.path(), &[], &[("PATH", &bin.display().to_string())]);
    assert!(
        wait_for(&socket_path(dir.path()), BUDGET),
        "the daemon never bound its control socket"
    );
    assert!(
        wait_for_log(dir.path(), "tcp endpoint bound"),
        "the daemon never bound its TCP endpoint; log=\n{}",
        log(dir.path())
    );
    (dir, daemon)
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

/// Runs one `afkd` invocation from `dir` with `PATH` pinned to `bin`, returning
/// `(exit code, stdout, stderr)`. Each invocation is its own process — that *is* the surface
/// under test. stdout is kept **verbatim** (no trim): the parity test compares bytes.
fn afkd(
    dir: &std::path::Path,
    bin: &std::path::Path,
    args: &[&str],
) -> (Option<i32>, String, String) {
    let out = run_subcommand_args_with_env(dir, args, &[("PATH", &bin.display().to_string())]);
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// [`afkd`] from a client home, answering a gated daemon's password prompt with [`PASSWORD`]
/// on stdin. The prompt leads the remote verb's stderr, so it is checked and stripped here.
fn afkd_piped(
    dir: &std::path::Path,
    bin: &std::path::Path,
    args: &[&str],
) -> (Option<i32>, String, String) {
    let out = run_with_stdin_with_env(
        dir,
        args,
        &[("PATH", &bin.display().to_string())],
        format!("{PASSWORD}\n").as_bytes(),
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stderr = stderr
        .strip_prefix("Password: \n")
        .unwrap_or_else(|| panic!("the remote verb prompts once, first; stderr=\n{stderr}"));
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr.to_owned(),
    )
}

/// Reaps the daemon on a first interrupt and asserts it drained cleanly.
fn drain(daemon: Daemon) {
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly after the readiness passes; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A bin dir holding an executable stub for each tool [`LUNCHBOX`] declares — the agent's
/// `claude` and its skill's `python3` — each answering its `--version`-class probe with
/// a **fixed** line. Written rather than inherited so the reason column is deterministic across
/// hosts and identical across the two arms: whatever `claude` or `python3` a developer's box
/// carries would otherwise print its own version into the bytes the parity test compares.
fn stub_bin_dir() -> tempfile::TempDir {
    let dir = tempfile::TempDir::new().expect("tempdir for the stub tools");
    for (program, version) in [
        ("claude", "afkd-stub-claude 0.0.0"),
        ("python3", "Python 0.0.0"),
    ] {
        let path = dir.path().join(program);
        write_executable(&path, format!("#!/bin/sh\necho '{version}'\nexit 0\n"));
    }
    dir
}

/// The `memory` row of a report, which is **not** the same on the two transports: it answers
/// for the process running the pass, and only the daemon can make the run scopes a ceiling
/// needs. The daemon reads its own host, a unit's cgroup or none, so what it says depends on
/// where the test runs; a local pass can only say that it is not the daemon.
fn memory_row(report: &str) -> &str {
    report
        .lines()
        .find(|line| line.split_whitespace().nth(1) == Some("memory"))
        .unwrap_or_else(|| panic!("no `memory` row; stdout=\n{report}"))
}

/// A report without its `memory` row, which is what the two transports have to agree on
/// byte for byte.
fn without_memory_row(report: &str) -> String {
    report
        .lines()
        .filter(|line| line.split_whitespace().nth(1) != Some("memory"))
        .flat_map(|line| [line, "\n"])
        .collect()
}

/// The two transports' `memory` rows, each as it must read: the local pass is not the daemon
/// and says so, and the daemon's own row says what its runs are capped at or why they are not.
fn assert_memory_rows(arm: &str, local: &str, remote: &str) {
    // The label column is padded to the widest label of the report, so the rows are read
    // word by word.
    let words = |row: &str| row.split_whitespace().collect::<Vec<_>>().join(" ");
    assert_eq!(
        words(memory_row(local)),
        "✓ memory runs are not capped: only the daemon gives each run a scope of its own",
        "[{arm}] a local pass cannot tell what the daemon can do"
    );
    let remote = words(memory_row(remote));
    assert!(
        remote.starts_with("✓ memory each run capped at ")
            || remote.starts_with("✓ memory runs are not capped: "),
        "[{arm}] the daemon's own memory row: {remote}"
    );
    assert!(
        !remote.contains("only the daemon gives each run a scope of its own"),
        "[{arm}] the remote row is the daemon's, not a local pass's: {remote}"
    );
}

/// An empty bin dir — the not-ready arm, where `claude` resolves nowhere at all.
fn empty_bin_dir() -> tempfile::TempDir {
    tempfile::TempDir::new().expect("tempdir for an empty PATH")
}

// --- the remote report is the local one, over both verdicts ------------------------------

/// The whole feature in one comparison, run twice: `afk doctor` on the daemon's own home and
/// `afk @127.0.0.1:<port> doctor` from a **second** home print byte-identical stdout, bar the
/// `memory` row, and exit on the same code — once with the stub on `PATH` (both ready, 0) and
/// once with an empty bin dir (both not ready, 3). The `memory` row is the one that answers for
/// the process running the pass: the local one says it is not the daemon, the remote one is the
/// daemon's own.
///
/// The client home holds no copy of the daemon's config, and the client reads none: it answers
/// the daemon's challenge with the password piped on its stdin, so nothing it prints can have
/// come off a local file. Comparing two
/// **real process outputs** rather than either against a literal is what makes the assertion
/// about parity rather than about the wording.
#[test]
fn a_remote_doctor_matches_a_local_doctor_of_the_same_config() {
    for (arm, ready) in [("stubbed", true), ("empty", false)] {
        let bin: tempfile::TempDir = if ready {
            stub_bin_dir()
        } else {
            empty_bin_dir()
        };
        let port = free_loopback_port();
        let (dir, daemon) = daemon_with(&daemon_config(port), bin.path());

        // The local pass: the daemon's own home, the daemon's own config, the daemon's own
        // PATH — the same host, so every row is answering the same question.
        let (local_code, local_out, local_err) = afkd(dir.path(), bin.path(), &["doctor"]);
        // …and the remote one, from a home that holds nothing of the daemon's.
        let client = client_home();
        let (remote_code, remote_out, remote_err) = afkd_piped(
            client.path(),
            bin.path(),
            &[&format!("@127.0.0.1:{port}"), "doctor"],
        );

        assert_eq!(
            without_memory_row(&remote_out),
            without_memory_row(&local_out),
            "[{arm}] the remote report is not byte-identical to the local one, \
             bar its memory row;\nlocal stderr=\n{local_err}\nremote stderr=\n{remote_err}"
        );
        assert_memory_rows(arm, &local_out, &remote_out);
        assert_eq!(
            remote_code, local_code,
            "[{arm}] the two transports disagree on the verdict; stdout=\n{remote_out}"
        );
        assert_eq!(
            remote_code,
            Some(if ready { 0 } else { 3 }),
            "[{arm}] the verdict gate is the local one, unchanged; stdout=\n{remote_out}"
        );

        // Non-vacuous: the comparison is over a report with real rows in it, across both
        // probe kinds and both target shapes, and the verdict really moved between the arms.
        for row in ["claude", "skill", "telegram", "memory"] {
            assert!(
                remote_out.contains(row),
                "[{arm}] the report is missing the `{row}` row; stdout=\n{remote_out}"
            );
        }
        assert!(
            remote_out.contains(if ready { "✓ ready" } else { "✗ not ready" }),
            "[{arm}] the readiness line does not match the verdict; stdout=\n{remote_out}"
        );

        drain(daemon);
    }
}

/// A jail with a memory ceiling, judged by a local pass, which is never the daemon that makes
/// the run scopes and so cannot tell whether the host's daemon could make them: the row is
/// indeterminate and the gate fails, pointing at `afk @host doctor`,
/// whether or not this host has a confinement backend, since the ceiling is judged first.
/// The `memory` row says the runs are not capped, and is never what fails. Local only: the
/// fixture's `PATH` holds its stubs alone, where a daemon finds no `bwrap` and refuses a
/// config applying a jail, and the remote half of the memory row is in the parity case
/// above.
#[test]
fn doctor_flags_a_memory_sandbox_it_cannot_vouch_for() {
    let bin = stub_bin_dir();
    let main = r#"import "afkd"; import "svc:manual"

tight :: jail {
  network   []
  read_only "/usr", "/etc"
  memory    "64M"
  swap      "16M"
}

hog :: service(manual) {
  jail tight
  on_run proc(run: afkd.Run) {
    $ echo "膨張 — swelling"; head -c 300M /dev/zero | tail > /dev/null
  }
}
"#;
    let dir = lunchbox_home(main);
    let (code, out, err) = afkd(dir.path(), bin.path(), &["doctor"]);
    assert_eq!(code, Some(3), "stdout=\n{out}\nstderr=\n{err}");
    let row = |label: &str| {
        out.lines()
            .find(|line| line.split_whitespace().nth(1) == Some(label))
            .unwrap_or_else(|| panic!("no `{label}` row; stdout=\n{out}"))
            .to_owned()
    };
    let jail = row("jail");
    for fragment in [
        "tight",
        "sets a memory ceiling",
        "only the daemon",
        "`afk @host doctor`",
    ] {
        assert!(jail.contains(fragment), "{fragment}: {jail}");
    }
    assert!(!jail.starts_with('✓'), "{jail}");
    assert_eq!(
        row("memory"),
        "✓ memory   runs are not capped: only the daemon gives each run a scope of its own"
    );
    assert!(
        out.contains("could not be determined"),
        "worded apart from a not-ready row; stdout=\n{out}"
    );
}

/// A service placed by a machine's name, `on({"*": n(1)})`, is one the daemon of a machine not
/// joined to afkd.sh runs none of, since it has no name in an organization: `afk doctor` says so
/// in a not-ready row of its own, naming the service, and exits 3 on a host that is otherwise
/// provisioned. The home holds no `cloud.json`.
#[test]
fn doctor_reports_a_service_of_on_on_a_daemon_that_is_not_joined() {
    let bin = stub_bin_dir();
    let main = r#"import "afkd"; import "svc:manual"

pacer :: service(manual) {
  instances on({ "*": n(1) })
  on_run proc(run: afkd.Run) {
    $ echo "歩調 — pace"
  }
}
"#;
    let dir = lunchbox_home(main);
    let (code, out, err) = afkd(dir.path(), bin.path(), &["doctor"]);
    assert_eq!(code, Some(3), "stdout=\n{out}\nstderr=\n{err}");
    let row = out
        .lines()
        .find(|line| line.split_whitespace().nth(1) == Some("instances"))
        .unwrap_or_else(|| panic!("no `instances` row; stdout=\n{out}"));
    assert!(row.starts_with('✗'), "{row}");
    for fragment in [
        "pacer",
        "on places copies by the machine's name on afkd.sh, and this daemon is not joined, \
         so it runs none of them",
    ] {
        assert!(row.contains(fragment), "{fragment}: {row}");
    }
    assert!(
        out.contains("✗ not ready") && out.contains("instances/pacer"),
        "the summary names the failing row; stdout=\n{out}"
    );
}

/// A config nested to the parser's bound passes the same over the wire: the daemon's doctor
/// pass runs on a thread that gets the stack a load needs, so the tree a local `doctor`
/// loads on its main thread does not overflow it.
#[test]
fn a_remote_doctor_of_a_config_nested_to_the_bound_matches_the_local_one() {
    let bin = stub_bin_dir();
    let port = free_loopback_port();
    let depth = 255;
    let main = format!(
        "{}\nDEEP :: {}\"媒体 ✓\"{}\n",
        daemon_config(port),
        "(".repeat(depth),
        ")".repeat(depth)
    );
    let (dir, daemon) = daemon_with(&main, bin.path());
    let client = client_home();

    let (local_code, local_out, local_err) = afkd(dir.path(), bin.path(), &["doctor"]);
    let (remote_code, remote_out, remote_err) = afkd_piped(
        client.path(),
        bin.path(),
        &[&format!("@127.0.0.1:{port}"), "doctor"],
    );
    assert_eq!(
        (remote_code, without_memory_row(&remote_out)),
        (local_code, without_memory_row(&local_out)),
        "the remote report is the local one, bar its memory row;\nlocal stderr=\n{local_err}\n\
         remote stderr=\n{remote_err}"
    );
    assert_memory_rows("nested", &local_out, &remote_out);
    assert_eq!(local_code, Some(0), "stdout=\n{local_out}");
    assert!(remote_out.contains("✓ ready"), "stdout=\n{remote_out}");

    drain(daemon);
}

/// The negative half, and the only case that catches the worst possible implementation: a
/// client that ran the pass **itself** and called it remote.
///
/// The daemon's `PATH` carries the stub and the client's does not, and the client home holds
/// its own copy of the very same config — so a local `afk doctor` there is not-ready/3 while
/// `afk @host doctor` from that same directory, in that same environment, is ready/0. The two
/// answers differ by exactly one thing: which host was probed.
#[test]
fn a_remote_doctor_probes_the_daemons_host_not_the_clients() {
    let stub = stub_bin_dir();
    let empty = empty_bin_dir();
    let port = free_loopback_port();
    let (_dir, daemon) = daemon_with(&daemon_config(port), stub.path());

    // The client's home: the same package, so its local pass asks the same question. It
    // binds nothing — its `main` declares no endpoint, and only the daemon runs. The
    // endpoint's password is piped on the remote run's stdin.
    let client = lunchbox_home("");

    let (local_code, local_out, _) = afkd(client.path(), empty.path(), &["doctor"]);
    assert_eq!(
        local_code,
        Some(3),
        "the client's own host is not provisioned; stdout=\n{local_out}"
    );
    assert!(
        local_out.contains("was not found on PATH"),
        "the local pass names the absent binary; stdout=\n{local_out}"
    );

    let (remote_code, remote_out, remote_err) = afkd_piped(
        client.path(),
        empty.path(),
        &[&format!("@127.0.0.1:{port}"), "doctor"],
    );
    assert_eq!(
        remote_code,
        Some(0),
        "the daemon's host is provisioned, and it is the one that was probed; \
         stdout=\n{remote_out}\nstderr=\n{remote_err}"
    );
    assert!(
        remote_out.contains("afkd-stub-claude 0.0.0"),
        "the reason carries the version the *daemon's* stub printed; stdout=\n{remote_out}"
    );
    assert!(
        !remote_out.contains("was not found on PATH"),
        "the client's own PATH leaked into the remote answer; stdout=\n{remote_out}"
    );

    drain(daemon);
}
