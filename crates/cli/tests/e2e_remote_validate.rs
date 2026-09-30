//! End-to-end **`afkd @host validate`** tests (ADR-0010, ADR-0079 §2g): the config dry run
//! driven as a real process against a real daemon over a real TCP bind.
//!
//! The sibling of `e2e_doctor.rs` / `e2e_status.rs` — same two-home prologue, same `daemon_with`
//! / `free_loopback_port` / `wait_for_log` barriers, no PTY: `validate` has no terminal, so the
//! observables are the process's own stdout/stderr and its exit code. The **offline** arm keeps
//! its own 970-line suite in `e2e_validate.rs`, untouched by any of this.
//!
//! ## Why both arms name the daemon's own paths
//!
//! The local arm runs in the daemon's home; the remote arm prints the `config_path` the daemon
//! sent. If the client home's own path ever leaked into the remote output, this is exactly where
//! it shows.
//!
//! ## Why the second arm rewrites the config after boot
//!
//! The whole point of the verb is that the daemon **re-reads its file** rather than reporting the
//! config it booted with, so the fault arm plants its break *after* the daemon is up. That is
//! sound today because afkd reloads config only on SIGHUP / the dashboard's `Ctrl+R` / an
//! explicit `afkd reload`, none of which these tests send — if a config watcher ever lands, this
//! is the test that becomes a race.

mod common;

use std::time::Duration;

use common::*;

/// A generous bounded budget for every on-disk / process wait, matching `e2e_doctor.rs`: a
/// never-satisfied predicate fails loudly well before the test binary's own timeout.
const BUDGET: Duration = Duration::from_secs(10);

/// The endpoint password every gated fixture shares. A real one, so the client's stored
/// `top { password }` is on the path — the credential half of the query is not skipped.
const PASSWORD: &str = "s3cret";

/// Where the included fragment lives, relative to the config directory. Nested a directory
/// deep and named in **wide CJK**, so every row it produces has a `loc` whose terminal width its
/// `char` count does not predict — the class the card's column alignment is measured in — and so
/// the closure listing has a relative path worth printing.
const FRAGMENT: &str = "サービス/lunchbox-deployed-by-configuration-management.conf";

/// The **clean** body both arms of the parity case check first: a root that `include`s the
/// fragment, so the `Checked N files under …:` closure listing is non-empty and has to cross the
/// wire, plus an empty workflow — a *warning*, not an error — so the `✓ valid` arm carries a
/// findings card of its own rather than comparing two empty stderrs.
const CLEAN_ROOT: &str = r#"
        include "サービス/lunchbox-deployed-by-configuration-management.conf"
        workflow empty-one {
        }
        service noop {
          trigger none {}
          run { run_cmd "true" }
        }
"#;

/// The included fragment, clean: one service the daemon can actually arm.
const CLEAN_FRAGMENT: &str = r#"
        service München::部署 {
          trigger interval { every 1h }
          run { run_cmd "true" }
        }
"#;

/// The same fragment, **broken**: an agent nothing declares. A fault with no one-line fix (so the
/// `→` column is omitted for its row) in a file that is not the root — which is what puts the
/// `(included by …)` trail and the include-naming verdict on the compared bytes, beside the
/// root's own warning row.
const BROKEN_FRAGMENT: &str = r#"
        service München::部署 {
          trigger interval { every 1h }
          run { run_agent nonexistent-agent-name }
        }
"#;

/// A free loopback port, taken by binding `:0` and releasing it (the `e2e_top.rs` idiom).
fn free_loopback_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
    let port = listener.local_addr().expect("local_addr").port();
    drop(listener);
    port
}

/// [`CLEAN_ROOT`] behind a password-gated TCP `bind` on `port` — the daemon side.
fn daemon_config(port: u16) -> String {
    format!(
        r#"
        bind {{
          listen "127.0.0.1:{port}"
          password "{PASSWORD}"
        }}
        {CLEAN_ROOT}
        "#
    )
}

/// Start a daemon on a fresh home holding `config` plus the clean fragment, and wait for its
/// control socket **and** its TCP endpoint.
fn daemon_with(config: &str) -> (tempfile::TempDir, Daemon) {
    let dir = v1::dir_with_config(config);
    write_sibling(dir.path(), FRAGMENT, CLEAN_FRAGMENT);
    let daemon = spawn_headless(dir.path(), &[]);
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

/// Run one `afkd` invocation from `dir`, returning `(exit code, stdout, stderr)`. Each
/// invocation is its own process — that *is* the surface under test.
fn afkd(dir: &std::path::Path, args: &[&str]) -> (Option<i32>, String, String) {
    let out = run_subcommand_args(dir, args);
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
        "the daemon drains cleanly after the validate queries; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

// --- The remote card is the local one, over both verdicts -----------------------

/// The whole feature in one comparison, run twice against **one** daemon: `afkd validate` in the
/// daemon's own home and `afkd @127.0.0.1:<port> validate` from a **second** home print
/// byte-identical stdout *and* stderr, and exit on the same code — once over the config as
/// seeded (both clean, 0) and once after the included fragment is broken on disk (both invalid,
/// 1).
///
/// The client home carries only a `top { password }`: it holds no copy of the daemon's config
/// and never reads one, so nothing it prints can have come off a local file. Comparing two
/// **real process outputs** rather than either against a literal is what makes the assertion
/// about parity rather than about today's wording.
#[test]
fn a_remote_validate_matches_a_local_validate_of_the_same_config() {
    let port = free_loopback_port();
    let (dir, daemon) = daemon_with(&daemon_config(port));
    let client = v1::dir_with_config(&format!("top {{\n  password \"{PASSWORD}\"\n}}\n"));
    let target = format!("@127.0.0.1:{port}");

    for (arm, clean) in [("as-seeded", true), ("include-broken", false)] {
        if !clean {
            // The daemon re-reads its file on every query, so breaking the *included* fragment
            // under a running daemon is both the fault arm and the proof of that property. The
            // root stays clean, which is what makes the verdict name the include.
            write_sibling(dir.path(), FRAGMENT, BROKEN_FRAGMENT);
        }

        // The local run: the daemon's own home, the daemon's own config — the same file, so
        // every row is answering the same question.
        let (local_code, local_out, local_err) = afkd(dir.path(), &["validate"]);
        // …and the remote one, from a home that knows only the endpoint's password.
        let (remote_code, remote_out, remote_err) = afkd(client.path(), &[&target, "validate"]);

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
            Some(if clean { 0 } else { 1 }),
            "[{arm}] the exit gate is the local one, unchanged; stdout=\n{remote_out}"
        );

        // Non-vacuity, per arm: neither capture is empty, and both really carry the things a
        // wire hop is most likely to lose — an equality over two blank strings would pass
        // whatever the daemon did.
        assert!(
            local_err.contains("  ⚠ ") && local_err.contains("Workflow `empty-one`"),
            "[{arm}] the warning row must be on the compared card; stderr=\n{local_err}"
        );
        if clean {
            assert!(
                local_out.contains("Checked 2 files under ") && local_out.contains(FRAGMENT),
                "[{arm}] the closure listing must cross, wide path and all; stdout=\n{local_out}"
            );
        } else {
            assert!(
                local_err.contains("  ✗ ") && local_err.contains("(included by "),
                "[{arm}] the error row and its include trail must cross; stderr=\n{local_err}"
            );
            assert!(
                local_out.contains(&format!("{FRAGMENT}: invalid")),
                "[{arm}] the verdict must name the include, not the clean root; \
                 stdout=\n{local_out}"
            );
        }
    }

    // Neither remote query is a control, so the daemon's transcript
    // carries no control line for either of them.
    assert!(
        !log(dir.path()).contains("control from client #"),
        "a read-only query stays out of the control audit; log=\n{}",
        log(dir.path())
    );

    drain(daemon);
}

/// The plugin half of the parity rule (ADR-0082): a manifest fault is discovered on the
/// **daemon's** host, crosses the wire as an ordinary card row, and renders byte-identically
/// to the local card — including its lead position ahead of the config's own errors.
///
/// The client's home holds no plugins root at all, so a client that discovered its *own* tier
/// would produce a card missing that row and fail here. The manifest is planted after boot for
/// the same reason the broken fragment is: a broken manifest refuses daemon start, and the
/// verb's whole point is that the daemon re-reads its host on every query.
#[test]
fn a_remote_validate_carries_the_daemons_own_plugin_manifest_fault() {
    let port = free_loopback_port();
    let (dir, daemon) = daemon_with(&daemon_config(port));
    let client = v1::dir_with_config(&format!("top {{\n  password \"{PASSWORD}\"\n}}\n"));
    let target = format!("@127.0.0.1:{port}");

    // A version-skewed manifest under the daemon's own config directory, and a config row
    // below it that is its consequence — the kind the plugin would have provided.
    let plugin = config_dir(dir.path()).join("plugins").join("zed");
    std::fs::create_dir_all(&plugin).expect("mk the plugin dir");
    std::fs::write(
        plugin.join("afkd-plugin.toml"),
        "name = \"zed\"\nversion = \"2.0.0\"\nproto = 4\nshape = \"provider\"\n\
         source = \"/src/zed\"\nexec = \"afkd-zed\"\n\n\
         [[trigger]]\nkind = \"zed\"\nsettings = [\"repo\"]\n",
    )
    .expect("write the manifest");
    write_sibling(
        dir.path(),
        FRAGMENT,
        "service München::部署 {\n  trigger zed { repo \"acme/widgets\" }\n  \
         run { run_cmd \"true\" }\n}\n",
    );

    let (local_code, local_out, local_err) = afkd(dir.path(), &["validate"]);
    let (remote_code, remote_out, remote_err) = afkd(client.path(), &[&target, "validate"]);

    assert_eq!(
        remote_err, local_err,
        "the remote card is not byte-identical;\nlocal stdout=\n{local_out}\n\
         remote stdout=\n{remote_out}"
    );
    assert_eq!(
        remote_out, local_out,
        "the remote verdict is not byte-identical"
    );
    assert_eq!(remote_code, local_code);
    assert_eq!(local_code, Some(1), "stdout=\n{local_out}");

    // Non-vacuity: the compared card really carries the manifest row, it really leads, and it
    // really is followed by the unknown-kind row it explains.
    let rows: Vec<&str> = local_err.lines().filter(|l| l.contains(" ✗ ")).collect();
    assert!(
        rows.len() >= 2,
        "both the manifest fault and its consequence must be on the card; stderr=\n{local_err}"
    );
    assert!(
        rows[0].contains("afkd-plugin.toml")
            && rows[0].contains("declares plugin protocol 4; this afkd speaks 1"),
        "the manifest row leads the card: {rows:?}"
    );
    assert!(
        !rows[0].contains("(included by "),
        "nothing included the manifest: {rows:?}"
    );
    assert!(
        rows.iter()
            .any(|r| r.contains("Unknown trigger kind `zed`")),
        "the consequence row must be there too: {rows:?}"
    );
    // The client's own home was never read: it has no plugins root, so a leaked client-side
    // discovery would have dropped the row asserted above.
    assert!(
        !config_dir(client.path()).join("plugins").exists(),
        "the client home must stay plugin-free for the negative to mean anything"
    );

    drain(daemon);
}

/// The negative half, and the only case that catches the worst possible implementation: a client
/// that validated a file **it** could see and called it remote.
///
/// The client home holds its own `afkd.conf` — a *different*, perfectly clean one — while the
/// daemon's config is broken. A local `afkd validate` in that directory is clean/0; an
/// `afkd @host validate` from that same directory is invalid/1 and names the daemon's paths. The
/// two answers differ by exactly one thing: whose disk was read.
#[test]
fn a_remote_validate_reads_the_daemons_config_not_the_clients() {
    let port = free_loopback_port();
    let (dir, daemon) = daemon_with(&daemon_config(port));
    write_sibling(dir.path(), FRAGMENT, BROKEN_FRAGMENT);

    // The client's home: a clean config of its own, plus the endpoint's password. It binds
    // nothing — only the daemon does.
    let client = v1::dir_with_config(&format!(
        "top {{\n  password \"{PASSWORD}\"\n}}\n\
         service client_only {{\n  trigger none {{}}\n  run {{ run_cmd \"true\" }}\n}}\n"
    ));

    let (local_code, local_out, local_err) = afkd(client.path(), &["validate"]);
    assert_eq!(
        local_code,
        Some(0),
        "the client's own config is clean; stdout=\n{local_out}\nstderr=\n{local_err}"
    );

    let (remote_code, remote_out, remote_err) =
        afkd(client.path(), &[&format!("@127.0.0.1:{port}"), "validate"]);
    assert_eq!(
        remote_code,
        Some(1),
        "the daemon's config is broken, and it is the one that was read; \
         stdout=\n{remote_out}\nstderr=\n{remote_err}"
    );
    assert!(
        remote_err.contains("Unknown agent `nonexistent-agent-name`"),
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

// --- A remote validate answers for the daemon's config, not one the client names -----

/// `afkd @orion validate some.conf` is a usage refusal naming the positional, with the `→` line
/// that says why a path which works locally does not here. Refused by the parser, so no daemon is
/// needed and nothing is ever dialled — asserted at the process level, since the route-level
/// assertion lives in `args.rs` and neither proves the other.
#[test]
fn a_targeted_validate_refuses_a_positional_at_the_process_level() {
    let dir = v1::dir_with_config("service noop { trigger none {}; run { run_cmd \"true\" } }\n");
    for args in [
        vec!["@orion", "validate", "some.conf"],
        vec!["validate", "some.conf", "@orion"],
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
            err.contains("refusing unrecognized input: some.conf"),
            "the refusal names the positional; stderr=\n{err}"
        );
        assert!(
            err.contains(
                "a remote validate answers for the daemon's own config: afkd @orion validate"
            ),
            "the refusal says why a local path does not cross; stderr=\n{err}"
        );
        assert!(
            out.stdout.is_empty(),
            "a refusal prints no verdict; stdout=\n{}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    // …and the local grammar is untouched: with no target the positional is still `validate`'s
    // own `[PATH]`, so this refusal cannot have been bought by breaking the local arm.
    let named = dir.path().join("named.conf");
    std::fs::write(
        &named,
        "service noop { trigger none {}; run { run_cmd \"true\" } }\n",
    )
    .expect("write a second config");
    let out = run_subcommand_args(dir.path(), &["validate", &named.display().to_string()]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "`afkd validate <PATH>` still reads the named file; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

// --- "could not ask" is never a verdict ----------------------------------------------

/// An unreachable daemon exits **1** with the reason on stderr and **nothing** on stdout — never
/// a verdict line, so a script cannot read "could not ask" as either "valid" or "invalid".
///
/// The target is a documentation-range IPv6 address (RFC 3849), so the dial cannot accidentally
/// reach a daemon a developer happens to be running on this machine.
#[test]
fn an_unreachable_daemon_exits_one_and_prints_no_verdict() {
    let dir = v1::dir_with_config("service noop { trigger none {}; run { run_cmd \"true\" } }\n");
    let (code, out, err) = afkd(dir.path(), &["@2001:db8::1", "validate"]);
    assert_eq!(code, Some(1), "an unreachable daemon fails at the dial");
    assert!(
        err.starts_with("afkd validate: no afkd daemon reachable at [2001:db8::1]:8788"),
        "the diagnostic names the endpoint under the `afkd validate:` prefix; stderr=\n{err}"
    );
    assert!(
        out.is_empty(),
        "a daemon that could not be asked leaves stdout empty; stdout=\n{out}"
    );
    for verdict in ["valid", "invalid"] {
        assert!(
            !out.contains(verdict) && !err.contains(&format!(": {verdict}")),
            "\"could not ask\" must never read as `{verdict}`; stdout=\n{out}\nstderr=\n{err}"
        );
    }
}
