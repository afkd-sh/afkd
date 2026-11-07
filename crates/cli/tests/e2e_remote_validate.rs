//! End-to-end **`afkd @host validate`** tests (ADR-0010, ADR-0079 §2g): the config dry run
//! driven as a real process against a real daemon over a real TCP bind.
//!
//! The sibling of `e2e_doctor.rs` / `e2e_status.rs` — same two-home prologue, same `daemon_with`
//! / `free_loopback_port` / `wait_for_log` barriers, no PTY: `validate` has no terminal, so the
//! observables are the process's own stdout/stderr and its exit code. The **offline** arm is
//! `e2e_validate.rs`. A short webhook secret, an `afkd lint` finding, reads valid with no warning
//! line, on the card a running daemon serves, on the local one and in the daemon's own stderr.
//!
//! ## Why both arms name the daemon's own paths
//!
//! The parity test is a **byte** comparison between two real process outputs, and a findings card
//! is mostly paths — so the two can only agree because both name the *daemon's* config. The local
//! arm runs in the daemon's home; the remote arm prints the `config_path` the daemon sent. If the
//! client home's own path ever leaked into the remote output, this is exactly where it shows.
//!
//! ## Why the second arm rewrites the config after boot
//!
//! The whole point of the verb is that the daemon **re-reads its file** rather than reporting the
//! config it booted with, so the fault arm plants its break *after* the daemon is up. That is
//! sound today because afkd reloads config only on SIGHUP / the dashboard's `Ctrl+R` / an
//! explicit `afkd reload`, none of which these tests send — if a config watcher ever lands, this
//! is the test that becomes a race.

use std::time::Duration;

use common::*;

mod common;

/// A generous bounded budget for every on-disk / process wait, matching `e2e_doctor.rs`: a
/// never-satisfied predicate fails loudly well before the test binary's own timeout.
const BUDGET: Duration = Duration::from_secs(10);

/// The endpoint password every gated fixture shares. A real one, so the client's prompt is on
/// the path — the credential half of the query is not skipped.
const PASSWORD: &str = "s3cret";

/// Where the `lunchbox` package's file lives, relative to the config directory. The package is
/// its directory, `lunchbox/`, and a file in it may be named anything: here in **wide CJK**, so
/// every row it produces has a `loc` whose terminal width its `char` count does not predict —
/// the class the card's column alignment is measured in — and so the closure listing has a
/// relative path worth printing.
const FRAGMENT: &str = "lunchbox/サービス-deployed-by-configuration-management.afkd";

/// The **clean** body of the entry both arms of the parity case check first, below its
/// `import "lunchbox"` of the fragment's package (so the `Checked N files under …:` closure
/// listing is non-empty and has to cross the wire) and its `daemon` block: a paused queue — a
/// *warning*, not an error — so the `✓ valid` arm carries findings of its own rather than
/// comparing two empty stderrs.
const CLEAN_ROOT: &str = r"idle :: queue {
  capacity 0
}

noop :: service(manual) {
  on_run proc(run: afkd.Run) {
    $ true
  }
}
";

/// The fragment, clean: one service the daemon can actually arm.
const CLEAN_FRAGMENT: &str = r#"import "afkd"; import "service:interval"

deploy :: service(interval) {
  every       1h
  description "München — 部署"

  on_run proc(run: afkd.Run) {
    $ true
  }
}
"#;

/// The same fragment, **broken**: a send to an agent nothing declares, in a file that is not
/// the entry — which is what puts the fragment's own path on the error and the verdict, beside
/// the entry's own warning.
const BROKEN_FRAGMENT: &str = r#"import "afkd"; import "service:interval"

deploy :: service(interval) {
  every       1h
  description "München — 部署"

  on_run proc(run: afkd.Run) {
    nonexistent_agent_name("x")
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

/// [`CLEAN_ROOT`] behind a password-gated TCP `listen` on `port` — the daemon side's entry.
fn daemon_config(port: u16) -> String {
    format!(
        "import \"afkd\"; import \"service:manual\"\n\nimport \"lunchbox\"\n\n\
         daemon {{\n  listen   \"127.0.0.1:{port}\"\n  password \"{PASSWORD}\"\n}}\n\n\
         {CLEAN_ROOT}"
    )
}

/// Starts a daemon on a fresh home holding `config` plus the clean fragment, and waits for its
/// control socket **and** its TCP endpoint.
fn daemon_with(config: &str) -> (tempfile::TempDir, Daemon) {
    let dir = dir_with_config(config);
    write_sibling(dir.path(), FRAGMENT, CLEAN_FRAGMENT);
    let daemon = spawn_and_wait(dir.path());
    (dir, daemon)
}

/// Starts a headless daemon on the home `dir` and waits for its control socket **and** its TCP
/// endpoint.
fn spawn_and_wait(dir: &std::path::Path) -> Daemon {
    let daemon = spawn_headless(dir, &[]);
    assert!(
        wait_for(&socket_path(dir), BUDGET),
        "the daemon never bound its control socket"
    );
    assert!(
        wait_for_log(dir, "tcp endpoint bound"),
        "the daemon never bound its TCP endpoint; log=\n{}",
        log(dir)
    );
    daemon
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

/// Runs one `afkd` invocation from `dir`, returning `(exit code, stdout, stderr)`. Each
/// invocation is its own process — that *is* the surface under test. Both captures are kept
/// **verbatim** (no trim): the parity test compares bytes.
fn afkd(dir: &std::path::Path, args: &[&str]) -> (Option<i32>, String, String) {
    let out = run_subcommand_args(dir, args);
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// [`afkd`] from a client home, answering a gated daemon's password prompt with [`PASSWORD`]
/// on stdin. The prompt is the one line a remote verb adds to its stderr, so it is checked
/// and stripped here, leaving the stderr a local run of the same verb prints.
fn afkd_piped(dir: &std::path::Path, args: &[&str]) -> (Option<i32>, String, String) {
    let out = run_with_stdin(dir, args, format!("{PASSWORD}\n").as_bytes());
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

/// Reaps the daemon on a first interrupt, asserts it drained cleanly, and returns its stderr,
/// the headless log.
fn drain(daemon: Daemon) -> String {
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly after the validate queries; stderr=\n{stderr}"
    );
    stderr
}

// --- the remote card is the local one, over both verdicts --------------------------------

/// The whole feature in one comparison, run twice against **one** daemon: `afkd validate` in the
/// daemon's own home and `afkd @127.0.0.1:<port> validate` from a **second** home print
/// byte-identical stdout *and* stderr, behind the remote run's one password prompt, and exit
/// on the same code — once over the config as
/// seeded (both clean, 0) and once after the imported fragment is broken on disk (both invalid,
/// 1).
///
/// The client home holds no copy of the daemon's config, and the client reads none: it answers
/// the daemon's challenge with the password piped on its stdin, so nothing it prints can have
/// come off a local file. Comparing two
/// **real process outputs** rather than either against a literal is what makes the assertion
/// about parity rather than about the wording.
#[test]
fn a_remote_validate_matches_a_local_validate_of_the_same_config() {
    let port = free_loopback_port();
    let (dir, daemon) = daemon_with(&daemon_config(port));
    let client = client_home();
    let target = format!("@127.0.0.1:{port}");

    for (arm, clean) in [("as-seeded", true), ("import-broken", false)] {
        if !clean {
            // The daemon re-reads its file on every query, so breaking the *imported* fragment
            // under a running daemon is both the fault arm and the proof of that property. The
            // entry stays clean, which is what makes the verdict name the fragment.
            write_sibling(dir.path(), FRAGMENT, BROKEN_FRAGMENT);
        }

        // The local run: the daemon's own home, the daemon's own config — the same file, so
        // every row is answering the same question.
        let (local_code, local_out, local_err) = afkd(dir.path(), &["validate"]);
        // …and the remote one, from a home that holds nothing of the daemon's.
        let (remote_code, remote_out, remote_err) =
            afkd_piped(client.path(), &[&target, "validate"]);

        assert_eq!(
            remote_err, local_err,
            "[{arm}] the remote findings card is not byte-identical to the local one;\n\
             local stdout=\n{local_out}\nremote stdout=\n{remote_out}"
        );
        assert_eq!(
            remote_out, local_out,
            "[{arm}] the remote verdict is not byte-identical to the local one;\n\
             local stderr=\n{local_err}\nremote stderr=\n{remote_err}"
        );
        assert_eq!(
            remote_code, local_code,
            "[{arm}] the two transports disagree on the verdict; stdout=\n{remote_out}"
        );
        assert_eq!(
            remote_code,
            Some(i32::from(!clean)),
            "[{arm}] the exit gate is the local one, unchanged; stdout=\n{remote_out}"
        );

        // Non-vacuity, per arm: the captures really carry the things a wire hop is most likely
        // to lose — an equality over two blank strings would pass whatever the daemon did. The
        // paused lane `idle` is an `afkd lint` finding, which neither card prints.
        assert!(
            !local_err.contains("warning") && !local_err.contains("is paused"),
            "[{arm}] validate prints no lint finding; stderr=\n{local_err}"
        );
        if clean {
            assert_eq!(
                local_err, "",
                "[{arm}] a clean config's card is its verdict alone"
            );
            assert!(
                local_out.contains("Checked 2 files under ") && local_out.contains(FRAGMENT),
                "[{arm}] the closure listing must cross, wide path and all; stdout=\n{local_out}"
            );
        } else {
            assert!(
                local_err.contains(&format!(
                    "{FRAGMENT}:8:5: error: unknown name \"nonexistent_agent_name\""
                )),
                "[{arm}] the error, located in the fragment, must cross; stderr=\n{local_err}"
            );
            assert!(
                local_out.contains(&format!("{FRAGMENT}: invalid")),
                "[{arm}] the verdict must name the fragment, not the clean entry; \
                 stdout=\n{local_out}"
            );
        }
    }

    // At the process level: neither remote query is a control, so the daemon's transcript
    // carries no control line for either of them.
    assert!(
        !log(dir.path()).contains("control from client #"),
        "a read-only query stays out of the control audit; log=\n{}",
        log(dir.path())
    );

    drain(daemon);
}

/// A config nested to the parser's bound checks the same over the wire: the daemon answers
/// a remote `validate` on a connection thread, which gets the stack a load needs, so the
/// tree a local `validate` loads on its main thread does not overflow it.
#[test]
fn a_remote_validate_checks_a_config_nested_to_the_bound() {
    let port = free_loopback_port();
    let depth = 255;
    let deep = format!(
        "{}\nDEEP :: {}\"媒体 ✓\"{}\n",
        daemon_config(port),
        "(".repeat(depth),
        ")".repeat(depth)
    );
    let (dir, daemon) = daemon_with(&deep);
    let client = client_home();
    let target = format!("@127.0.0.1:{port}");

    let (local_code, local_out, local_err) = afkd(dir.path(), &["validate"]);
    let (remote_code, remote_out, remote_err) = afkd_piped(client.path(), &[&target, "validate"]);
    assert_eq!(
        (remote_code, &remote_out, &remote_err),
        (local_code, &local_out, &local_err),
        "the remote verdict is the local one"
    );
    assert_eq!(
        local_code,
        Some(0),
        "stdout=\n{local_out}\nstderr=\n{local_err}"
    );
    assert!(
        local_out.contains("Checked 2 files under "),
        "stdout=\n{local_out}"
    );

    drain(daemon);
}

/// The negative half, and the only case that catches the worst possible implementation: a client
/// that validated a file **it** could see and called it remote.
///
/// The client home holds its own `daemon.afkd` — a *different*, perfectly clean one — while the
/// daemon's config is broken. A local `afkd validate` in that directory is clean/0; an
/// `afkd @host validate` from that same directory is invalid/1 and names the daemon's paths. The
/// two answers differ by exactly one thing: whose disk was read.
#[test]
fn a_remote_validate_reads_the_daemons_config_not_the_clients() {
    let port = free_loopback_port();
    let (dir, daemon) = daemon_with(&daemon_config(port));
    write_sibling(dir.path(), FRAGMENT, BROKEN_FRAGMENT);

    // The client's home: a clean config of its own ([`NEUTRAL`]). It binds nothing — only the
    // daemon does.
    let client = client_home();

    let (local_code, local_out, local_err) = afkd(client.path(), &["validate"]);
    assert_eq!(
        local_code,
        Some(0),
        "the client's own config is clean; stdout=\n{local_out}\nstderr=\n{local_err}"
    );

    let (remote_code, remote_out, remote_err) =
        afkd_piped(client.path(), &[&format!("@127.0.0.1:{port}"), "validate"]);
    assert_eq!(
        remote_code,
        Some(1),
        "the daemon's config is broken, and it is the one that was read; \
         stdout=\n{remote_out}\nstderr=\n{remote_err}"
    );
    assert!(
        remote_err.contains("error: unknown name \"nonexistent_agent_name\""),
        "the fault is the *daemon's*; stderr=\n{remote_err}"
    );
    assert!(
        remote_out.contains(&dir.path().display().to_string()),
        "the verdict names a path under the daemon's home; stdout=\n{remote_out}"
    );
    assert!(
        !remote_out.contains(&client.path().display().to_string())
            && !remote_err.contains(&client.path().display().to_string()),
        "the client's own home leaked into the remote answer; \
         stdout=\n{remote_out}\nstderr=\n{remote_err}"
    );

    drain(daemon);
}

/// A short webhook secret is an `afkd lint` finding, which no card prints: the card a running
/// daemon serves and the local one both read `✓ valid` with no warning line, in text and in
/// JSON, and the daemon's own stderr, the headless log, names neither the secret's line nor
/// the finding.
#[test]
fn a_short_webhook_secret_reads_valid_with_no_warning_served_and_local() {
    let port = free_loopback_port();
    let hook_port = std::iter::repeat_with(free_loopback_port)
        .find(|&p| p != port)
        .expect("a second free port");
    let config = format!(
        "import \"afkd\"; import \"service:webhook\"\n\n\
         daemon {{\n  listen   \"127.0.0.1:{port}\"\n  password \"{PASSWORD}\"\n}}\n\n\
         deploy :: service(webhook) {{\n  secret \"部署-short-secret\"\n  \
         listen \"127.0.0.1:{hook_port}\"\n\n  \
         on_run proc(run: afkd.Run, request: webhook.Request) {{\n    $ true\n  }}\n}}\n"
    );
    let dir = dir_with_config(&config);
    let daemon = spawn_and_wait(dir.path());
    let client = client_home();
    let target = format!("@127.0.0.1:{port}");
    let message = "webhook secret is shorter than 32 characters";

    for args in [&["validate"][..], &["validate", "--log-format=json"]] {
        let mut remote = vec![target.as_str()];
        remote.extend(args);
        let served = afkd_piped(client.path(), &remote);
        let local = afkd(dir.path(), args);
        assert_eq!(served, local, "{args:?}: the served card is the local one");
        let (code, stdout, stderr) = served;
        assert_eq!(
            code,
            Some(0),
            "{args:?}: stdout=\n{stdout}\nstderr=\n{stderr}"
        );
        assert!(stdout.contains(": valid"), "{args:?}: {stdout}");
        assert_eq!(stderr, "", "{args:?}: no warning line");
    }

    let headless = drain(daemon);
    assert!(
        !headless.contains(message) && !headless.contains("daemon.afkd:9"),
        "the daemon's load names no finding; stderr=\n{headless}"
    );
}
