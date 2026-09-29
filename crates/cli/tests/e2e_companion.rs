//! End-to-end **companion plugins** against the real binary (ADR-0082 §1/§7): a controlled
//! `$HOME`, a hand-placed (or really installed) companion, a headless daemon, and the one
//! question the shape exists to answer — does naming a plugin in a `plugin NAME { … }` block
//! make the daemon run it, and only then. Under a v2 config the answer moves (lang-v2
//! §16.1/§16.4): installing a companion runs it, with settings from its
//! `plugins/@scope/name.afkd`, and the `v2_*` legs below drive that half.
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

/// The cooperative companion: it answers `hello` in the protocol it was greeted in, **attaches to the socket the daemon told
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
     sys.stdout.write(json.dumps({'ok': True, 'proto': hello['proto']}) + '\\n')\n\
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

// --- v2: installing runs it ----------------------------------------------------------

/// A v2 `daemon.afkd` with one idle service and nothing about a companion: under v2 no
/// config line names one (lang-v2 §16.1).
const V2_MAIN: &str = "package main\n\n\
     tick :: service(interval) {\n  every 1h\n\n  on_run() {\n    $ true\n  }\n}\n";

/// A proto 2 companion's manifest, `name`, with typed `[[config.setting]]`s covering each
/// shape the `hello` JSON table maps: an int (`required`, or defaulted), a defaulted
/// duration, a list, a string, a defaulted enum, a bool, and a string read from the
/// daemon's environment.
fn v2_manifest(name: &str, required: bool) -> String {
    let port = match required {
        true => "required = true",
        false => "default = 8770",
    };
    format!(
        "name = \"{name}\"\nversion = \"0.2.0\"\nproto = 2\nshape = \"companion\"\n\
         source = \"/srv/webui\"\nexec = \"bin/webui\"\n\
         \n[[config.setting]]\nname = \"port\"\ntype = \"int\"\n{port}\n\
         \n[[config.setting]]\nname = \"refresh\"\ntype = \"duration\"\ndefault = \"30s\"\n\
         \n[[config.setting]]\nname = \"allow\"\ntype = \"list[string]\"\n\
         \n[[config.setting]]\nname = \"title\"\ntype = \"string\"\n\
         \n[[config.setting]]\nname = \"theme\"\ntype = \"enum\"\n\
         values = [\"dark\", \"light\"]\ndefault = \"dark\"\n\
         \n[[config.setting]]\nname = \"verbose\"\ntype = \"bool\"\n\
         \n[[config.setting]]\nname = \"token\"\ntype = \"string\"\n"
    )
}

/// A home whose config directory holds [`V2_MAIN`] and nothing else.
fn v2_home() -> tempfile::TempDir {
    let home = tempfile::TempDir::new().expect("tempdir");
    std::fs::create_dir_all(config_dir(home.path())).expect("mk the config dir");
    std::fs::write(daemon_afkd(home.path()), V2_MAIN).expect("write daemon.afkd");
    home
}

/// Hand-place a companion at `<config dir>/plugins/<name>/` with `manifest` and the
/// [`cooperative_companion`] as its program.
fn place_v2_companion(home: &Path, name: &str, manifest: &str) {
    let dir = plugins_root(home).join(name);
    std::fs::create_dir_all(dir.join("bin")).expect("mk the plugin dir");
    std::fs::write(dir.join("afkd-plugin.toml"), manifest).expect("manifest");
    let exec = dir.join("bin").join("webui");
    std::fs::write(&exec, cooperative_companion()).expect("exec");
    set_executable(&exec);
}

/// Write `<config dir>/plugins/<name>.afkd`, the file a v2 companion reads (§16.4).
fn write_plugin_file(home: &Path, name: &str, body: &str) {
    let path = plugins_root(home).join(format!("{name}.afkd"));
    std::fs::create_dir_all(path.parent().expect("has parent")).expect("mk the scope dir");
    std::fs::write(path, body).expect("write the plugin file");
}

/// A realistic `plugins/@local/webui.afkd`: a comment, a two-item list with an IPv6
/// address, a wide-glyph title with an escaped line break, an enum word, a bool, and a
/// token read from the daemon's environment — with `port` at `port` and `refresh` as
/// written.
fn webui_file(port: u16, refresh: &str) -> String {
    format!(
        "// ~/.config/afkd/plugins/@local/webui.afkd\n\
         port    {port}\n\
         refresh {refresh}\n\
         allow   [ \"10.0.0.1\", \"::1\" ]\n\
         title   \"監視サービス — afkd\\n第二行\"\n\
         theme   light\n\
         verbose true\n\
         token   env.WEBUI_TOKEN\n"
    )
}

/// The token [`webui_file`] reads from the daemon's environment.
const WEBUI_TOKEN: (&str, &str) = ("WEBUI_TOKEN", "d6f1c0de-トークン");

#[test]
fn a_v2_companion_starts_on_install_with_its_manifest_defaults() {
    // Installed and no file: it runs, and its `hello` carries the manifest's defaults typed
    // — the unwritten keys with no default absent. Removing the install stops it on the next
    // reload: under v2 the install set is the configuration.
    if !python3_available() {
        eprintln!("skipping: python3 is not on PATH, and the companion is python");
        return;
    }
    let home = v2_home();
    place_v2_companion(
        home.path(),
        "@acme/webui",
        &v2_manifest("@acme/webui", false),
    );

    let daemon = spawn_headless_streaming(home.path(), &[]);
    assert!(
        daemon.wait_for_stderr_line(SUPERVISING_BANNER, Duration::from_secs(20)),
        "the daemon never reached its banner"
    );
    let seen = wait_for_hellos(home.path(), 1, Duration::from_secs(20));
    assert_eq!(
        seen.len(),
        1,
        "the installed companion never got its `hello`"
    );
    let hello = &seen[0]["hello"];
    assert_eq!(
        hello["name"], "@acme/webui",
        "its install name crosses: {hello}"
    );
    assert_eq!(hello["proto"], 2);
    assert_eq!(
        hello["settings"],
        serde_json::json!({"port": 8770, "refresh": 30000, "theme": "dark"}),
        "the manifest's defaults, typed, and nothing else"
    );
    assert_eq!(
        seen[0]["welcome"]["afkd"], "welcome",
        "the companion's own attach was not welcomed: {}",
        seen[0]["welcome"]
    );
    let pid = seen[0]["pid"].as_i64().expect("pid") as i32;

    // Uninstalled, then reloaded: it stops.
    std::fs::remove_dir_all(plugins_root(home.path()).join("@acme").join("webui"))
        .expect("remove the install");
    daemon.signal(libc::SIGHUP);
    let log = wait_for_daemon_log(
        home.path(),
        "companion `@acme/webui` stopped",
        Duration::from_secs(20),
    );
    let gone = std::time::Instant::now() + Duration::from_secs(10);
    while proc_live(pid) && std::time::Instant::now() < gone {
        std::thread::sleep(Duration::from_millis(20));
    }
    daemon.signal(libc::SIGINT);
    let out = daemon.reap(Duration::from_secs(20));
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert!(
        stderr.contains("supervising 1 service(s), 1 companion(s)"),
        "the boot banner must count the installed companion:\n{stderr}"
    );
    assert!(
        log.contains("companion @acme/webui: started"),
        "the daemon log never named the start:\n{log}"
    );
    assert!(
        log.contains("companion `@acme/webui` stopped (no longer configured)"),
        "the reload must narrate the stop:\n{log}"
    );
    assert!(!proc_live(pid), "an uninstalled companion is still running");
    assert_eq!(out.status.code(), Some(0), "a clean drain:\n{stderr}");
}

#[test]
fn a_v2_companion_reads_its_settings_file_and_restarts_when_it_changes() {
    // Installed through the real verb — unscoped, so `@local/webui` — and configured by
    // `plugins/@local/webui.afkd`. The file's values cross typed; a respelled duration
    // under a new comment is the same value and bounces nothing; a changed port restarts it.
    if !python3_available() {
        eprintln!("skipping: python3 is not on PATH, and the companion is python");
        return;
    }
    let home = v2_home();
    let source = home.path().join("sources").join("webui");
    std::fs::create_dir_all(source.join("bin")).expect("mk source");
    std::fs::write(source.join("afkd-plugin.toml"), v2_manifest("webui", true)).expect("manifest");
    let exec = source.join("bin").join("webui");
    std::fs::write(&exec, cooperative_companion()).expect("exec");
    set_executable(&exec);
    let installed = run_subcommand_args(home.path(), &["install", "sources/webui"]);
    assert_eq!(
        installed.status.code(),
        Some(0),
        "{}{}",
        String::from_utf8_lossy(&installed.stdout),
        String::from_utf8_lossy(&installed.stderr)
    );
    write_plugin_file(home.path(), "@local/webui", &webui_file(8771, "1m"));

    let daemon = spawn_headless_streaming_with_env(home.path(), &[], &[WEBUI_TOKEN]);
    let seen = wait_for_hellos(home.path(), 1, Duration::from_secs(20));
    assert_eq!(seen.len(), 1, "the installed companion never started");
    let hello = &seen[0]["hello"];
    assert_eq!(hello["name"], "@local/webui");
    assert_eq!(hello["proto"], 2);
    assert_eq!(
        hello["settings"],
        serde_json::json!({
            "port": 8771,
            "refresh": 60000,
            "allow": ["10.0.0.1", "::1"],
            "title": "監視サービス — afkd\n第二行",
            "theme": "light",
            "verbose": true,
            "token": "d6f1c0de-トークン",
        }),
        "the file's values, typed by the manifest"
    );
    let first = seen[0]["pid"].as_i64().expect("pid") as i32;

    let rewrite = |body: String| {
        write_plugin_file(home.path(), "@local/webui", &body);
        daemon.signal(libc::SIGHUP);
    };

    // A comment and `1m` respelled `60s`: the same companion. The barrier is the reload
    // summary itself, so "no second hello" is read after the reload finished.
    rewrite(format!(
        "// respelled, same value\n{}",
        webui_file(8771, "60s")
    ));
    let log = wait_for_daemon_log_count(
        home.path(),
        "reload: Config reloaded",
        1,
        Duration::from_secs(20),
    );
    assert!(
        log.contains("reload: Config reloaded"),
        "the daemon never finished the first reload:\n{log}"
    );
    assert_eq!(
        hellos(home.path()).len(),
        1,
        "a comment and `60s` for `1m` restarted the child; it is the same value"
    );
    assert!(proc_live(first), "and the same child is still running");

    // A changed port restarts it, and the new settings cross.
    rewrite(webui_file(8772, "60s"));
    let seen = wait_for_hellos(home.path(), 2, Duration::from_secs(20));
    let log = wait_for_daemon_log(
        home.path(),
        "companion `@local/webui` restarted",
        Duration::from_secs(10),
    );
    daemon.signal(libc::SIGINT);
    let out = daemon.reap(Duration::from_secs(20));
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert_eq!(
        seen.len(),
        2,
        "the port change did not restart it:\n{stderr}"
    );
    assert_eq!(seen[1]["hello"]["settings"]["port"], 8772);
    assert_ne!(
        seen[1]["pid"].as_i64().expect("pid") as i32,
        first,
        "a restart is a new child"
    );
    assert!(
        log.contains("companion `@local/webui` restarted (settings changed)"),
        "the reload must narrate the restart:\n{log}"
    );
    assert_eq!(
        log.matches("restarted (settings changed)").count(),
        1,
        "only the port change restarted it:\n{log}"
    );
}

#[test]
fn a_v2_companion_missing_a_required_key_is_refused() {
    // `port` is required: with no file, and with a file that leaves it out, `validate`
    // names it and the daemon refuses to start — nothing is spawned.
    let home = v2_home();
    place_v2_companion(
        home.path(),
        "@acme/webui",
        &v2_manifest("@acme/webui", true),
    );

    let out = run_subcommand(home.path(), "validate");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_ne!(out.status.code(), Some(0), "validate passed:\n{stderr}");
    assert!(
        stderr.contains(
            "daemon.afkd:1:1: error: missing required setting \"port\" for plugin @acme/webui, \
             which has no config file"
        ),
        "validate must name the key and the plugin:\n{stderr}"
    );
    assert!(
        stderr.contains("hint: create plugins/@acme/webui.afkd and set port there"),
        "and say where it goes:\n{stderr}"
    );

    let daemon = spawn_headless_streaming(home.path(), &[]);
    let out = daemon.reap(Duration::from_secs(20));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_ne!(out.status.code(), Some(0), "the daemon started:\n{stderr}");
    assert!(
        stderr.contains("missing required setting \"port\" for plugin @acme/webui"),
        "the daemon's refusal names the key:\n{stderr}"
    );
    assert!(
        !home.path().join("hello.jsonl").exists(),
        "a refused config spawned the companion"
    );

    // A file that sets every other key still misses `port`, now reported at the file.
    write_plugin_file(
        home.path(),
        "@acme/webui",
        "// plugins/@acme/webui.afkd\ntheme   light\nallow   [ \"::1\" ]\n",
    );
    let out = run_subcommand(home.path(), "validate");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_ne!(out.status.code(), Some(0), "validate passed:\n{stderr}");
    assert!(
        stderr.contains(
            "plugins/@acme/webui.afkd:1:1: error: missing required setting \"port\" for plugin \
             @acme/webui\n"
        ),
        "validate must name the key at the file:\n{stderr}"
    );
}

#[test]
fn an_orphan_v2_plugin_file_is_a_warning_and_ignored() {
    // A file for a plugin nobody installed, and one for a companion with no config schema:
    // each is a warning, never an error, and ignored — the schema-less companion still runs,
    // told nothing, and the orphan starts nothing.
    let home = v2_home();
    write_plugin_file(home.path(), "@acme/ghost", "haunt true\n");
    place_v2_companion(
        home.path(),
        "@acme/bare",
        "name = \"@acme/bare\"\nversion = \"0.1.0\"\nproto = 2\nshape = \"companion\"\n\
         source = \"/srv/bare\"\nexec = \"bin/webui\"\n",
    );
    write_plugin_file(home.path(), "@acme/bare", "volume 3\ntitle \"監視\"\n");

    let out = run_subcommand(home.path(), "validate");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "warnings only:\n{stderr}");
    for warning in [
        "plugins/@acme/ghost.afkd:1:1: warning: no plugin @acme/ghost is installed, so this \
         file is ignored",
        "plugins/@acme/bare.afkd:1:1: warning: plugin @acme/bare has no config schema, so \
         this file is ignored",
    ] {
        assert!(stderr.contains(warning), "no `{warning}`:\n{stderr}");
    }

    if !python3_available() {
        eprintln!("skipping the daemon half: python3 is not on PATH, and the companion is python");
        return;
    }
    let daemon = spawn_headless_streaming(home.path(), &[]);
    let seen = wait_for_hellos(home.path(), 1, Duration::from_secs(20));
    daemon.signal(libc::SIGINT);
    let out = daemon.reap(Duration::from_secs(20));
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert_eq!(
        seen.len(),
        1,
        "the schema-less companion never started:\n{stderr}"
    );
    assert_eq!(seen[0]["hello"]["name"], "@acme/bare");
    assert_eq!(
        seen[0]["hello"]["settings"],
        serde_json::json!({}),
        "its ignored file tells it nothing"
    );
    assert!(
        stderr.contains("supervising 1 service(s), 1 companion(s)"),
        "the orphan file started nothing:\n{stderr}"
    );
}
