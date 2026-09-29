//! End-to-end **companion plugins** against the real binary (ADR-0082 §1/§7): a controlled
//! `$HOME`, a hand-placed (or really installed) companion, a headless daemon, and the one
//! question the shape exists to answer — does naming a plugin in a `plugin NAME { … }` block
//! make the daemon run it, and only then.
//!
//! `e2e_plugins.rs` drives the *provider* halves of the same protocol, and `e2e_install.rs`
//! drives the verbs that place a tree; this suite is the lifecycle in between. Everything is
//! observed the way an operator would see it: what the child wrote to disk, what the daemon
//! log says, and whether a pid is still alive after the drain.
//!
//! The companions are python, so every leg **gates on `python3`** and skips loudly without
//! it ([`python3_available`], the `e2e_pipeline` idiom) — a shell companion cannot open a
//! unix socket, and leg 1's whole point is that the child reaches the daemon over the
//! ordinary control wire with no new protocol.
//!
//! The restart legs inject **millisecond** limits through the five `AFKD_COMPANION_*_MS`
//! variables `Limits::from_env` reads — test-only, exactly as `AFKD_CONTROL_ACCEPT_MS` is —
//! so the park ladder is observed in under a second instead of over four minutes.
//!
//! No network anywhere; the only socket is the daemon's own.

mod common;

use std::path::Path;
use std::time::Duration;

use common::*;

// --- fixtures ----------------------------------------------------------------------

/// The companion's manifest: an `exec` one directory down (so the child's working directory
/// is provably the *plugin* directory and not `exec`'s parent), and a `[config]` vocabulary
/// rich enough to exercise every shape `settings_json` lowers — a required scalar, a
/// repeatable key, a duration-typed key, a flag, and a value-carrying block whose own
/// vocabulary a `[[config.block]]` declares.
const COMPANION_MANIFEST: &str = "name = \"webui\"\nversion = \"0.1.0\"\nproto = 1\n\
     shape = \"companion\"\nsource = \"/srv/webui\"\nexec = \"bin/webui\"\n\
     \n[config]\nsettings = [\"port\", \"refresh\", \"allow\", \"title\", \"verbose\", \"tls\"]\n\
     required = [\"port\"]\nrepeatable = [\"allow\"]\ndurations = [\"refresh\"]\n\
     \n[[config.block]]\npath = \"tls\"\nsettings = [\"cert\"]\n";

/// The `plugin webui { … }` block, with `port` at `port` — deliberately **not** a lone
/// single-line key: a repeatable key written twice, a duration, a wide-glyph unicode scalar,
/// a bare flag and a value-carrying nested block, so what crosses the `hello` wire is the
/// tree that breaks a naive lowering.
fn plugin_block(port: u16, refresh: &str) -> String {
    format!(
        "plugin webui {{\n\
         \x20 port {port}\n\
         \x20 refresh {refresh}\n\
         \x20 allow \"10.0.0.1\"\n\
         \x20 allow \"::1\"\n\
         \x20 title \"監視サービス — afkd\"\n\
         \x20 verbose\n\
         \x20 tls \"on\" {{ cert \"/etc/x.pem\" }}\n\
         }}\n"
    )
}

/// One idle service beside the companion, so the config is a realistic whole rather than a
/// lone block — and so the daemon has something to supervise while the child runs.
const IDLE_SERVICE: &str =
    "service tick {\n  trigger interval { every 1h }\n  run { run_cmd \"true\" }\n}\n";

/// A config naming the companion.
fn config_with(port: u16, refresh: &str) -> String {
    format!("{IDLE_SERVICE}{}", plugin_block(port, refresh))
}

/// Hand-place the companion at `<config dir>/plugins/webui/` with `body` as its program.
fn place_companion(home: &Path, body: &str) {
    let dir = plugins_root(home).join("webui");
    std::fs::create_dir_all(dir.join("bin")).expect("mk the plugin dir");
    std::fs::write(dir.join("afkd-plugin.toml"), COMPANION_MANIFEST).expect("manifest");
    let exec = dir.join("bin").join("webui");
    std::fs::write(&exec, body).expect("exec");
    set_executable(&exec);
}

fn set_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path).expect("stat").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).expect("chmod");
}

/// The cooperative companion: it answers `hello`, **attaches to the socket the daemon told
/// it about** as any control client does (ADR-0060), appends everything it learned to
/// `$HOME/hello.jsonl`, and then parks on stdin — appending to `$HOME/shutdown.log` when it
/// reads EOF, which is the daemon's shutdown signal.
///
/// It records its own pid in the same line, so the assertions can ask whether *that* child
/// is still alive rather than inferring it from a file.
fn cooperative_companion() -> String {
    "#!/usr/bin/env python3\n\
     import json, os, socket, sys\n\
     home = os.environ['HOME']\n\
     hello = json.loads(sys.stdin.readline())\n\
     sys.stdout.write(json.dumps({'ok': True, 'proto': 1}) + '\\n')\n\
     sys.stdout.flush()\n\
     welcome = None\n\
     try:\n\
     \x20   conn = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\n\
     \x20   conn.connect(hello['socket'])\n\
     \x20   wire = conn.makefile('rw', encoding='utf-8', newline='\\n')\n\
     \x20   wire.write(json.dumps({'afkd': 'hello', 'proto': 1}) + '\\n')\n\
     \x20   wire.flush()\n\
     \x20   welcome = json.loads(wire.readline())\n\
     except Exception as err:\n\
     \x20   welcome = {'error': str(err)}\n\
     with open(os.path.join(home, 'hello.jsonl'), 'a') as f:\n\
     \x20   f.write(json.dumps({'hello': hello, 'welcome': welcome, 'pid': os.getpid()}) + '\\n')\n\
     \x20   f.flush()\n\
     \x20   os.fsync(f.fileno())\n\
     # The work is on the socket, never on this pipe: park until stdin closes.\n\
     rest = sys.stdin.readline()\n\
     with open(os.path.join(home, 'shutdown.log'), 'a') as f:\n\
     \x20   f.write('eof\\n' if rest == '' else 'line:' + rest)\n\
     \x20   f.flush()\n\
     \x20   os.fsync(f.fileno())\n"
        .to_string()
}

/// Every `hello` record the cooperative companion has written under `home`, in order.
fn hellos(home: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(home.join("hello.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).expect("one JSON record per line"))
        .collect()
}

/// Poll until `home/hello.jsonl` holds at least `want` records, up to `budget`.
fn wait_for_hellos(home: &Path, want: usize, budget: Duration) -> Vec<serde_json::Value> {
    let deadline = std::time::Instant::now() + budget;
    loop {
        let seen = hellos(home);
        if seen.len() >= want || std::time::Instant::now() >= deadline {
            return seen;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Poll the daemon log until it holds at least `want` occurrences of `needle`, up to
/// `budget`, returning what it holds.
///
/// Counting rather than `contains`, because the reload legs need a barrier that distinguishes
/// the *n*th reload from the one before it: every applied reload whose only edit was a
/// `plugin` block narrates the same all-zero summary, so a `contains` on the sentence is
/// satisfied by the previous phase and would let the next read race the SIGHUP.
fn wait_for_daemon_log_count(home: &Path, needle: &str, want: usize, budget: Duration) -> String {
    let deadline = std::time::Instant::now() + budget;
    loop {
        let log = std::fs::read_to_string(daemon_log(home)).unwrap_or_default();
        if log.matches(needle).count() >= want || std::time::Instant::now() >= deadline {
            return log;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// [`wait_for_daemon_log_count`] for the common "it happened at all" case.
fn wait_for_daemon_log(home: &Path, needle: &str, budget: Duration) -> String {
    wait_for_daemon_log_count(home, needle, 1, budget)
}

/// The five test-only limit variables, wound down so the ladder and the park are observable
/// in under a second. `CEILING` above `BACKOFF` so the doubling is visible in the log.
///
/// `SURVIVAL` is wound **up**, not down, and deliberately: it decides only whether a run
/// counted as a success, and a child that exits at once can still take a few hundred
/// milliseconds to spawn on a loaded box — a short survival would read that as "it stayed
/// up", reset the failure count, and the park would never arrive. Five seconds is far longer
/// than any leg's child lives and does not lengthen the ladder, which `BACKOFF`/`CEILING`
/// alone set.
const FAST_LIMITS: [(&str, &str); 5] = [
    ("AFKD_COMPANION_CALL_MS", "5000"),
    ("AFKD_COMPANION_BACKOFF_MS", "50"),
    ("AFKD_COMPANION_CEILING_MS", "200"),
    ("AFKD_COMPANION_SURVIVAL_MS", "5000"),
    ("AFKD_COMPANION_GRACE_MS", "1000"),
];

// --- the legs ----------------------------------------------------------------------

#[test]
fn a_configured_companion_is_started_and_told_where_the_socket_is() {
    // The daemon spawns the child, hands it its name, its lowered
    // settings and the socket it just bound, and the child reaches the daemon over the
    // ordinary control wire — the welcome frame `afkd top` gets, with no new protocol.
    if !python3_available() {
        eprintln!("skipping: python3 is not on PATH, and the companion is python");
        return;
    }
    let dir = dir_with_config(&config_with(8770, "1m"));
    place_companion(dir.path(), &cooperative_companion());

    let daemon = spawn_headless_streaming(dir.path(), &[]);
    assert!(
        daemon.wait_for_stderr_line(SUPERVISING_BANNER, Duration::from_secs(20)),
        "the daemon never reached its banner"
    );
    let seen = wait_for_hellos(dir.path(), 1, Duration::from_secs(20));
    daemon.signal(libc::SIGINT);
    let out = daemon.reap(Duration::from_secs(20));
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert_eq!(
        seen.len(),
        1,
        "the companion never got its `hello`:\n{stderr}"
    );
    let hello = &seen[0]["hello"];
    assert_eq!(hello["call"], "hello");
    assert_eq!(hello["proto"], 1);
    assert_eq!(hello["name"], "webui", "its own name crosses: {hello}");
    assert_eq!(
        hello["socket"].as_str().map(Path::new),
        Some(socket_path(dir.path()).as_path()),
        "the socket is the one the daemon bound, passed as data: {hello}"
    );
    // The lowering, in full: the required scalar, the repeatable key as an array at count 2,
    // the declared duration canonicalized, the wide-glyph scalar intact, the flag as `true`,
    // and the value-carrying block as an object under `@value`.
    assert_eq!(
        hello["settings"],
        serde_json::json!({
            "port": "8770",
            "refresh": "60000ms",
            "allow": ["10.0.0.1", "::1"],
            "title": "監視サービス — afkd",
            "verbose": true,
            "tls": {"@value": "on", "cert": "/etc/x.pem"},
        }),
        "the block's tree is lowered the way a provider's settings are"
    );
    // …and the socket really is a daemon: the child's attach was welcomed.
    assert_eq!(
        seen[0]["welcome"]["afkd"], "welcome",
        "the companion's own attach was not welcomed: {}",
        seen[0]["welcome"]
    );

    // The banner names the companion, so an operator sees the set at boot.
    assert!(
        stderr.contains("supervising 1 service(s), 1 companion(s)"),
        "the boot banner must name the companion set:\n{stderr}"
    );
    // The daemon log carries the lifecycle by name, which is the companion's only sink.
    let log = std::fs::read_to_string(daemon_log(dir.path())).expect("daemon log");
    assert!(
        log.contains("companion webui: started"),
        "the daemon log never named the start:\n{log}"
    );
}

#[test]
fn a_clean_drain_closes_the_companions_stdin_and_reaps_it() {
    // Shutdown closes stdin **first** — the companion's chance to close its listener —
    // and no companion outlives the daemon. Both halves, because either alone is satisfied
    // by the wrong implementation: a bare SIGKILL reaps the child without the EOF, and an
    // EOF the child ignores leaves it running.
    if !python3_available() {
        eprintln!("skipping: python3 is not on PATH, and the companion is python");
        return;
    }
    let dir = dir_with_config(&config_with(8770, "1m"));
    place_companion(dir.path(), &cooperative_companion());

    let daemon = spawn_headless_streaming(dir.path(), &[]);
    let seen = wait_for_hellos(dir.path(), 1, Duration::from_secs(20));
    assert_eq!(seen.len(), 1, "the companion never started");
    let pid = seen[0]["pid"].as_i64().expect("the child recorded its pid") as i32;
    assert!(proc_live(pid), "the companion is running before the drain");

    daemon.signal(libc::SIGINT);
    let out = daemon.reap(Duration::from_secs(20));
    assert_eq!(
        out.status.code(),
        Some(0),
        "a clean drain: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    assert_eq!(
        std::fs::read_to_string(dir.path().join("shutdown.log")).unwrap_or_default(),
        "eof\n",
        "the companion read EOF on stdin, not a kill"
    );
    assert!(
        !proc_live(pid),
        "companion pid {pid} outlived the daemon that started it"
    );
    let log = std::fs::read_to_string(daemon_log(dir.path())).expect("daemon log");
    assert!(
        log.contains("companion webui: stopped (eof)"),
        "the log must say it went on the EOF, not on the grace expiring:\n{log}"
    );
}

#[test]
fn a_companion_that_keeps_exiting_is_restarted_then_parked() {
    // A dying companion is restarted with a growing backoff, and one that will not stay
    // up is **parked** with a named line rather than restarted forever. A web UI whose port
    // is taken must not become a fork bomb.
    if !python3_available() {
        eprintln!("skipping: python3 is not on PATH, and the companion is python");
        return;
    }
    let dir = dir_with_config(&config_with(8770, "1m"));
    // Appends one line and leaves — never answering `hello`, which is the realistic shape of
    // a companion whose listener cannot bind.
    place_companion(
        dir.path(),
        "#!/usr/bin/env python3\n\
         import os\n\
         with open(os.path.join(os.environ['HOME'], 'attempts.log'), 'a') as f:\n\
         \x20   f.write('tried\\n')\n\
         \x20   f.flush()\n\
         \x20   os.fsync(f.fileno())\n",
    );

    let daemon = spawn_headless_streaming_with_env(dir.path(), &[], &FAST_LIMITS);
    let log = wait_for_daemon_log(
        dir.path(),
        "companion webui: parked",
        Duration::from_secs(30),
    );
    let attempts = |home: &Path| {
        std::fs::read_to_string(home.join("attempts.log"))
            .unwrap_or_default()
            .lines()
            .count()
    };
    let parked_at = attempts(dir.path());
    // The restarts genuinely stopped: nothing more is appended over a window several
    // ladder-steps wide.
    std::thread::sleep(Duration::from_millis(1500));
    let later = attempts(dir.path());
    daemon.signal(libc::SIGINT);
    let out = daemon.reap(Duration::from_secs(20));

    assert!(
        log.contains("companion webui: parked"),
        "the daemon never parked it:\n{log}"
    );
    assert!(
        log.contains("5 consecutive failures") && log.contains("a reload re-arms it"),
        "the parked line must name the count and how to re-arm:\n{log}"
    );
    assert_eq!(
        parked_at, 5,
        "five attempts, then the restarts stop:\n{log}"
    );
    assert_eq!(later, 5, "nothing restarted it after the park:\n{log}");

    // The backoff grew, and held at its ceiling — read off the log's own stated delays.
    let delays: Vec<&str> = log
        .lines()
        .filter_map(|line| line.split("restarting (in ").nth(1))
        .filter_map(|rest| rest.split(')').next())
        .collect();
    assert_eq!(
        delays,
        ["50ms", "100ms", "200ms", "200ms"],
        "the backoff doubles to its ceiling and stays there:\n{log}"
    );
    // …and the daemon itself is unharmed by any of it.
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon still drains cleanly: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn an_unnamed_companion_is_never_spawned_and_nothing_lands_on_path() {
    if !python3_available() {
        eprintln!("skipping: python3 is not on PATH, and the companion is python");
        return;
    }
    // A config with no `plugin` block at all — everything else identical to leg 1's.
    let dir = dir_with_config(IDLE_SERVICE);

    // Installed through the real verb, so this is what an operator's disk looks like.
    let source = dir.path().join("sources").join("webui");
    std::fs::create_dir_all(source.join("bin")).expect("mk source");
    std::fs::write(source.join("afkd-plugin.toml"), COMPANION_MANIFEST).expect("manifest");
    let exec = source.join("bin").join("webui");
    std::fs::write(&exec, cooperative_companion()).expect("exec");
    set_executable(&exec);
    let installed = run_subcommand_args(dir.path(), &["install", "sources/webui"]);
    assert_eq!(
        installed.status.code(),
        Some(0),
        "{}{}",
        String::from_utf8_lossy(&installed.stdout),
        String::from_utf8_lossy(&installed.stderr)
    );
    let on_path: Vec<String> = std::fs::read_dir(dir.path().join(".local").join("bin"))
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    assert!(
        on_path.is_empty(),
        "`afkd install` placed {on_path:?} in ~/.local/bin; nothing may go there"
    );

    let daemon = spawn_headless_streaming(dir.path(), &[]);
    assert!(
        daemon.wait_for_stderr_line(SUPERVISING_BANNER, Duration::from_secs(20)),
        "the daemon never reached its banner"
    );
    // A window several times wider than the one leg 1's child needed to write its record.
    std::thread::sleep(Duration::from_secs(2));
    daemon.signal(libc::SIGINT);
    let out = daemon.reap(Duration::from_secs(20));
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert!(
        !dir.path().join("hello.jsonl").exists(),
        "an installed companion no `plugin` block names was spawned anyway:\n{stderr}"
    );
    assert!(
        stderr.contains("supervising 1 service(s) - Ctrl-C to stop"),
        "with no companion the banner stays byte-identical:\n{stderr}"
    );
    let log = std::fs::read_to_string(daemon_log(dir.path())).unwrap_or_default();
    assert!(
        !log.contains("companion"),
        "nothing about a companion reaches the log either:\n{log}"
    );
    // And the positive control for the fixture: the very same tree, once a block names it,
    // does start — so the absence above is the config's doing and not a broken companion.
    // Installed unscoped, it is `@local/webui` (lang-v2 §16.2), and the block says so.
    let named = config_with(8770, "1m").replace("plugin webui {", "plugin @local/webui {");
    std::fs::write(main_conf(dir.path()), named).expect("rewrite the config");
    let daemon = spawn_headless_streaming(dir.path(), &[]);
    let seen = wait_for_hellos(dir.path(), 1, Duration::from_secs(20));
    daemon.signal(libc::SIGINT);
    let out = daemon.reap(Duration::from_secs(20));
    assert_eq!(
        seen.len(),
        1,
        "the same installed companion starts once a block names it: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn a_reload_starts_stops_and_restarts_companions_to_match_the_config() {
    // A settings change restarts the child, a
    // spelling-only duration change does not, a removed block stops it, and a re-added block
    // starts a fresh one. Each phase is a real SIGHUP through `headless_reload`, not a unit
    // call on `reconcile`.
    if !python3_available() {
        eprintln!("skipping: python3 is not on PATH, and the companion is python");
        return;
    }
    let dir = dir_with_config(&config_with(8770, "1m"));
    place_companion(dir.path(), &cooperative_companion());

    let daemon = spawn_headless_streaming(dir.path(), &[]);
    let seen = wait_for_hellos(dir.path(), 1, Duration::from_secs(20));
    assert_eq!(seen.len(), 1, "the companion never started");
    let first = seen[0]["pid"].as_i64().expect("pid") as i32;

    let reload = |body: String| {
        std::fs::write(main_conf(dir.path()), body).expect("rewrite the config");
        daemon.signal(libc::SIGHUP);
    };

    // (a) A changed value **restarts** it, and the new settings cross.
    reload(config_with(8771, "1m"));
    let seen = wait_for_hellos(dir.path(), 2, Duration::from_secs(20));
    assert_eq!(seen.len(), 2, "the port change did not restart the child");
    assert_eq!(seen[1]["hello"]["settings"]["port"], "8771");
    let second = seen[1]["pid"].as_i64().expect("pid") as i32;
    assert_ne!(second, first, "a restart is a new child");
    assert!(
        wait_for_daemon_log(
            dir.path(),
            "companion `webui` restarted",
            Duration::from_secs(10)
        )
        .contains("companion `webui` restarted (settings changed)"),
        "the reload must narrate the restart"
    );

    // (b) A **spelling-only** change on a manifest-declared duration key is not a change:
    //     `1m` rewritten `60s` must leave the child exactly where it is. The barrier is the
    //     *second* reload summary in the log — a reload the daemon has demonstrably finished
    //     — so "no third hello" is read after the fact rather than racing the SIGHUP.
    reload(config_with(8771, "60s"));
    let log = wait_for_daemon_log_count(
        dir.path(),
        "reload: Config reloaded",
        2,
        Duration::from_secs(20),
    );
    assert!(
        log.matches("reload: Config reloaded").count() >= 2,
        "the daemon never finished the second reload:\n{log}"
    );
    assert_eq!(
        hellos(dir.path()).len(),
        2,
        "`1m` rewritten `60s` restarted the child; it is the same value"
    );
    assert!(
        proc_live(second),
        "and the same child is still the one running"
    );
    assert_eq!(
        log.matches("companion `webui` restarted").count(),
        1,
        "only the port change restarted it:\n{log}"
    );

    // (c) The block removed **stops** it.
    reload(IDLE_SERVICE.to_string());
    let log = wait_for_daemon_log(
        dir.path(),
        "companion `webui` stopped",
        Duration::from_secs(20),
    );
    assert!(
        log.contains("companion `webui` stopped (no longer configured)"),
        "the reload must narrate the stop:\n{log}"
    );
    let gone = std::time::Instant::now() + Duration::from_secs(10);
    while proc_live(second) && std::time::Instant::now() < gone {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !proc_live(second),
        "a companion whose block left the config is still running"
    );

    // (d) …and re-adding it **starts** a fresh one. Without this leg a block *added* to a
    //     config that had none never goes through the reload wiring at all.
    reload(config_with(8772, "1m"));
    let seen = wait_for_hellos(dir.path(), 3, Duration::from_secs(20));
    daemon.signal(libc::SIGINT);
    let out = daemon.reap(Duration::from_secs(20));
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert_eq!(
        seen.len(),
        3,
        "the re-added block started nothing:\n{stderr}"
    );
    assert_eq!(seen[2]["hello"]["settings"]["port"], "8772");
    let third = seen[2]["pid"].as_i64().expect("pid") as i32;
    assert!(
        third != first && third != second,
        "the re-add is a genuinely new child, not a resurrected pid"
    );
    assert!(
        stderr.contains("companion `webui` started"),
        "the reload must narrate the start:\n{stderr}"
    );
}

#[test]
fn a_companion_that_answers_with_the_wrong_proto_is_refused() {
    // A `hello` reply declaring a protocol this build does not speak is a
    // start failure naming **both** versions — the half that tells the author which build to
    // target — the child's group is ended, and the daemon itself stays up.
    if !python3_available() {
        eprintln!("skipping: python3 is not on PATH, and the companion is python");
        return;
    }
    let dir = dir_with_config(&config_with(8770, "1m"));
    place_companion(
        dir.path(),
        "#!/usr/bin/env python3\n\
         import json, os, sys, time\n\
         sys.stdin.readline()\n\
         with open(os.path.join(os.environ['HOME'], 'pid.txt'), 'a') as f:\n\
         \x20   f.write(str(os.getpid()) + '\\n')\n\
         \x20   f.flush()\n\
         \x20   os.fsync(f.fileno())\n\
         sys.stdout.write(json.dumps({'ok': True, 'proto': 2}) + '\\n')\n\
         sys.stdout.flush()\n\
         time.sleep(600)\n",
    );

    let daemon = spawn_headless_streaming_with_env(dir.path(), &[], &FAST_LIMITS);
    let log = wait_for_daemon_log(
        dir.path(),
        "companion webui: parked",
        Duration::from_secs(30),
    );
    let pids: Vec<i32> = std::fs::read_to_string(dir.path().join("pid.txt"))
        .unwrap_or_default()
        .lines()
        .map(|line| line.parse().expect("a pid per line"))
        .collect();
    daemon.signal(libc::SIGINT);
    let out = daemon.reap(Duration::from_secs(20));
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert!(
        log.contains("companion webui: start failed"),
        "a skewed `hello` reply is a start failure:\n{log}"
    );
    assert!(
        log.contains("plugin protocol 2") && log.contains("this afkd speaks 1"),
        "the sentence must name both versions:\n{log}"
    );
    assert_eq!(
        pids.len(),
        5,
        "it is retried to the bound, then parked:\n{log}"
    );
    for pid in pids {
        assert!(
            !proc_live(pid),
            "the refused child's group was left running (pid {pid})"
        );
    }
    // The daemon is unharmed: it reached its banner and drained clean.
    assert!(
        stderr.contains(SUPERVISING_BANNER),
        "the daemon must come up despite the refusal:\n{stderr}"
    );
    assert_eq!(out.status.code(), Some(0), "and drain cleanly:\n{stderr}");
}
