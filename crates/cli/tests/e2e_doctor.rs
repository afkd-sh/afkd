//! End-to-end **`afkd @host doctor`** tests (ADR-0014, ADR-0079 §2f): the readiness pass
//! driven as a real process against a real daemon over a real TCP bind.
//!
//! The sibling of `e2e_status.rs` / `e2e_runs.rs` — same two-home prologue, same `daemon_with`
//! / `free_loopback_port` / `wait_for_log` barriers, no PTY: `doctor` has no terminal, so the
//! observables are the process's own stdout/stderr and its exit code.
//!
//! ## Why the fixture writes its own tools
//!
//! Whatever `claude` or `python3` a developer's host happens to carry would print its own
//! version string into the reason column, so the fixture writes stubs that answer their
//! `--version`-class probes with fixed lines and puts *only that directory* on `PATH` — which
//! also makes the not-ready arm exact: an empty bin dir means the binaries are absent, not
//! merely a different build.
//!
//! The third row is a **skill** probe against a bundled skill, which resolves out of the
//! binary's own embed and is therefore identical on any host. Three rows of unequal label
//! width, one carrying a `→` target and two not, is what puts the renderer's aligned columns
//! on the comparison rather than a single trivial line.

mod common;

use std::time::Duration;

use common::*;

/// A generous bounded budget for every on-disk / process wait, matching `e2e_status.rs`: a
/// never-satisfied predicate fails loudly well before the test binary's own timeout.
const BUDGET: Duration = Duration::from_secs(10);

/// The endpoint password every gated fixture shares. A **real** one, not the literal
/// `password nil` opt-out: an unauthenticated endpoint refuses the query outright (the
/// readiness pass is the one served query that spawns processes), which the last case here
/// drives on purpose.
const PASSWORD: &str = "s3cret";

/// The `lunchbox` package both arms of the parity case check — one `claude` agent, which
/// declares the `claude` executable, carrying a bundled skill, which in turn declares that
/// skill's own host tool. Realistic rather than minimal: three probes across two kinds means
/// the compared bytes carry the renderer's aligned label/target/detail columns — rows of
/// unequal label width, one with a `→` target and two without — rather than one trivial line.
const LUNCHBOX: &str = r#"import "core"; import "core:interval"
poster :: agent(claude) {
  model  "opus"
  skills [ "telegram" ]
}

develop :: service(interval) {
  every 1h

  on_run(run: core.Run) {
    poster <- "post it"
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

/// Start a daemon on a fresh home holding `main` and the [`LUNCHBOX`] package with `PATH`
/// pinned to `bin`, and wait for its control socket **and** its TCP endpoint.
fn daemon_with(main: &str, bin: &std::path::Path) -> (tempfile::TempDir, Daemon) {
    let dir = dir_with_tree(main, &[("lunchbox", LUNCHBOX)]);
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

/// Run one `afkd` invocation from `dir` with `PATH` pinned to `bin`, returning `(exit code,
/// stdout, stderr)`.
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

/// Reap the daemon on a first interrupt and assert it drained cleanly.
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
/// `claude` and the bundled skill's `python3` — each answering its `--version`-class probe with
/// a **fixed** line.
fn stub_bin_dir() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::TempDir::new().expect("tempdir for the stub tools");
    for (program, version) in [
        ("claude", "afkd-stub-claude 0.0.0"),
        ("python3", "Python 0.0.0"),
    ] {
        let path = dir.path().join(program);
        std::fs::write(&path, format!("#!/bin/sh\necho '{version}'\nexit 0\n"))
            .unwrap_or_else(|err| panic!("write the stub `{program}`: {err}"));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("mark +x");
    }
    dir
}

/// An empty bin dir — the not-ready arm, where `claude` resolves nowhere at all.
fn empty_bin_dir() -> tempfile::TempDir {
    tempfile::TempDir::new().expect("tempdir for an empty PATH")
}

// --- The remote report is the local one, over both verdicts -------------------------

/// The whole feature in one comparison, run twice: `afkd doctor` on the daemon's own home and
/// `afkd @127.0.0.1:<port> doctor` from a **second** home print byte-identical stdout and exit
/// on the same code — once with the stub on `PATH` (both ready, 0) and once with an empty bin
/// dir (both not ready, 3).
///
/// The client home carries only a `top.afkd` password: it holds no copy of the daemon's config
/// and never reads one, so nothing it prints can have come off a local file. Comparing two
/// **real process outputs** rather than either against a literal is what makes the assertion
/// about parity rather than about today's wording.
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
        // …and the remote one, from a home that knows only the endpoint's password.
        let client = client_home(Some(PASSWORD));
        let (remote_code, remote_out, remote_err) = afkd(
            client.path(),
            bin.path(),
            &[&format!("@127.0.0.1:{port}"), "doctor"],
        );

        assert_eq!(
            remote_out, local_out,
            "[{arm}] the remote report is not byte-identical to the local one;\n\
             local stderr=\n{local_err}\nremote stderr=\n{remote_err}"
        );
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
        for row in ["claude", "skill", "telegram"] {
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
    let client = client_home(Some(PASSWORD));

    let (local_code, local_out, local_err) = afkd(dir.path(), bin.path(), &["doctor"]);
    let (remote_code, remote_out, remote_err) = afkd(
        client.path(),
        bin.path(),
        &[&format!("@127.0.0.1:{port}"), "doctor"],
    );
    assert_eq!(
        (remote_code, &remote_out),
        (local_code, &local_out),
        "the remote report is the local one;\nlocal stderr=\n{local_err}\n\
         remote stderr=\n{remote_err}"
    );
    assert_eq!(local_code, Some(0), "stdout=\n{local_out}");
    assert!(remote_out.contains("✓ ready"), "stdout=\n{remote_out}");

    drain(daemon);
}

/// The negative half, and the only case that catches the worst possible implementation: a
/// client that ran the pass **itself** and called it remote.
///
/// The daemon's `PATH` carries the stub and the client's does not, and the client home holds
/// its own copy of the very same config — so a local `afkd doctor` there is not-ready/3 while
/// `afkd @host doctor` from that same directory, in that same environment, is ready/0. The two
/// answers differ by exactly one thing: which host was probed.
#[test]
fn a_remote_doctor_probes_the_daemons_host_not_the_clients() {
    let stub = stub_bin_dir();
    let empty = empty_bin_dir();
    let port = free_loopback_port();
    let (_dir, daemon) = daemon_with(&daemon_config(port), stub.path());

    // The client's home: the same package (so its local pass asks the same question) plus
    // the endpoint's password in its `top.afkd`. It binds nothing — its `main` declares no
    // endpoint, and only the daemon runs.
    let client = dir_with_tree("", &[("lunchbox", LUNCHBOX)]);
    write_sibling(
        client.path(),
        "top.afkd",
        &format!("password \"{PASSWORD}\"\n"),
    );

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

    let (remote_code, remote_out, remote_err) = afkd(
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

// --- A remote doctor answers for the daemon's config, not one the client names -------

/// `afkd @orion doctor some.afkd` is a usage refusal naming the positional, with the `→` line
/// that says why a path which works locally does not here. Refused by the parser, so no daemon
/// is needed and nothing is ever dialled — asserted at the process level, since the route-level
/// assertion lives in `args.rs` and neither proves the other.
#[test]
fn a_targeted_doctor_refuses_a_positional_at_the_process_level() {
    let dir = dir_with_config(NEUTRAL);
    for args in [
        vec!["@orion", "doctor", "some.afkd"],
        vec!["doctor", "some.afkd", "@orion"],
    ] {
        let out = run_subcommand_args(dir.path(), &args);
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(2),
            "`afkd {}` must be a usage refusal; stderr=\n{err}",
            args.join(" ")
        );
        assert!(
            err.contains("refusing unrecognized input: some.afkd"),
            "the refusal names the positional; stderr=\n{err}"
        );
        assert!(
            err.contains("a remote doctor answers for the daemon's own config: afkd @orion doctor"),
            "the refusal says why a local path does not cross; stderr=\n{err}"
        );
        assert!(
            out.stdout.is_empty(),
            "a refusal prints no report; stdout=\n{}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    // …and the local grammar is untouched: with no target the positional is still `doctor`'s
    // own `[PATH]`, so this refusal cannot have been bought by breaking the local arm.
    let named = dir.path().join("named.afkd");
    std::fs::write(&named, NEUTRAL).expect("write a second config");
    let out = run_subcommand_args(dir.path(), &["doctor", &named.display().to_string()]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "`afkd doctor <PATH>` still reads the named file; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

// --- "could not ask" is never "not ready" -------------------------------------------

/// An unreachable daemon exits **1** with the reason on stderr and **nothing** on stdout —
/// never 3, which is reserved for a host that really was probed and really is not ready.
///
/// The target is a documentation-range IPv6 address (RFC 3849), so the dial cannot
/// accidentally reach a daemon a developer happens to be running on this machine.
#[test]
fn a_remote_doctor_at_an_unreachable_daemon_exits_one_and_prints_no_report() {
    let dir = dir_with_config(NEUTRAL);
    let (code, out, err) = afkd(dir.path(), dir.path(), &["@2001:db8::1", "doctor"]);
    assert_eq!(code, Some(1), "an unreachable daemon fails at the dial");
    assert_ne!(
        code,
        Some(3),
        "\"could not ask\" must never be reported as \"not ready\"; stderr=\n{err}"
    );
    assert!(
        err.starts_with("afkd doctor: no afkd daemon reachable at [2001:db8::1]:8788"),
        "the diagnostic names the endpoint under the `afkd doctor:` prefix; stderr=\n{err}"
    );
    assert!(
        out.is_empty(),
        "a daemon that could not be asked leaves stdout empty; stdout=\n{out}"
    );
}

// --- cost 2: the endpoint gate ------------------------------------------------------------

/// An **unauthenticated** endpoint (`password nil`) refuses the readiness pass and says so,
/// while still answering the read-only queries on the very same connection.
///
/// Every other served query is a file or memory read; this one spawns processes, so an
/// endpoint the operator declared public must not be able to make the daemon fork. Driven as
/// two real invocations against one daemon, so the gate is proved to be this query's alone.
#[test]
fn an_unauthenticated_endpoint_refuses_a_remote_doctor_but_not_a_remote_status() {
    let stub = stub_bin_dir();
    let port = free_loopback_port();
    let (_dir, daemon) = daemon_with(&daemon_block(port, "nil"), stub.path());
    let client = client_home(None);
    let target = format!("@127.0.0.1:{port}");

    let (code, out, err) = afkd(client.path(), stub.path(), &[&target, "doctor"]);
    assert_eq!(code, Some(1), "a refused pass is exit 1, not a verdict");
    assert!(
        err.contains("afkd doctor: this endpoint is unauthenticated (`password nil`)")
            && err.contains("gate it with a `bind { password }`"),
        "the refusal says what to do about it; stderr=\n{err}"
    );
    assert!(
        out.is_empty(),
        "a refused pass prints no report; stdout=\n{out}"
    );

    // The same open endpoint still answers a read-only query, so the gate is not a blanket
    // refusal of everything remote.
    let (code, out, err) = afkd(client.path(), stub.path(), &[&target, "status"]);
    assert_eq!(
        code,
        Some(0),
        "the open endpoint still answers `status`; stderr=\n{err}"
    );
    assert!(
        out.contains("lunchbox.develop"),
        "…with the daemon's own services; stdout=\n{out}"
    );

    drain(daemon);
}
