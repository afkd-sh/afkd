//! End-to-end **companion plugins** against the real binary (ADR-0082 §1/§7): a controlled
//! `$HOME`, a hand-placed (or really installed) companion, a headless daemon, and the one
//! question the shape exists to answer — does the daemon run it, told what, and for how
//! long. Installing a companion runs it (reference §13.1): no config line names it, and its
//! settings come from its own `plugins/@scope/name.afk` (§13.9).
//!
//! `e2e_plugins.rs` drives the *provider* halves of the same protocol, and `e2e_install.rs`
//! drives the verbs that place a tree; this suite is the lifecycle in between. Everything is
//! observed the way an operator would see it: what the child wrote to disk, what the daemon
//! log says, and whether a pid is still alive after the drain.
//!
//! The companions are python, so every leg that runs one **gates on `python3`** and skips
//! loudly without it ([`python3_available`], the `e2e_pipeline` idiom) — a shell companion
//! cannot open a unix socket, and the install leg's whole point is that the child reaches
//! the daemon over the ordinary control wire with no new protocol.
//!
//! No network anywhere; the only socket is the daemon's own.

use std::path::Path;
use std::time::Duration;

use crate::common::*;

// --- fixtures ----------------------------------------------------------------------

/// A `daemon.afk` with one idle service and nothing about a companion: no config line
/// names one (reference §13.1). The idle service makes the config a realistic whole rather than
/// an empty file, and gives the daemon something to supervise while the child runs.
const MAIN: &str = "import \"afkd\"; import \"svc:interval\"\n\n\
     tick :: service(interval) {\n  every 1h\n\n  on_run proc(run: afkd.Run) {\n    $ true\n  }\n}\n";

/// A proto 2 companion's manifest, `name`, with typed `[[config.setting]]`s covering each
/// shape the `hello` JSON table maps: an int (`required`, or defaulted), a defaulted
/// duration, a list, a string, a defaulted enum, a bool, and a string read from the
/// daemon's environment. `exec` sits one directory down, so the child's working directory
/// is provably the *plugin* directory and not `exec`'s parent.
fn companion_manifest(name: &str, required: bool) -> String {
    let port = if required {
        "required = true"
    } else {
        "default = 8770"
    };
    format!(
        "name = \"{name}\"\nversion = \"0.2.0\"\nproto = 2\nshape = \"companion\"\n\
         source = \"/srv/webui\"\nexec = \"bin/webui\"\n\
         \n[[config.setting]]\nname = \"port\"\ntype = \"int\"\n{port}\n\
         \n[[config.setting]]\nname = \"refresh\"\ntype = \"duration\"\ndefault = \"30s\"\n\
         \n[[config.setting]]\nname = \"allow\"\ntype = \"list[str]\"\n\
         \n[[config.setting]]\nname = \"title\"\ntype = \"str\"\n\
         \n[[config.setting]]\nname = \"theme\"\ntype = \"enum\"\n\
         values = [\"Dark\", \"Light\"]\ndefault = \"Dark\"\n\
         \n[[config.setting]]\nname = \"verbose\"\ntype = \"bool\"\n\
         \n[[config.setting]]\nname = \"token\"\ntype = \"str\"\n"
    )
}

/// Hand-places a companion at `<config dir>/plugins/<name>/` with `manifest`, and `body` as
/// its program.
fn place_companion(home: &Path, name: &str, manifest: &str, body: &str) {
    let dir = plugins_root(home).join(name);
    std::fs::create_dir_all(dir.join("bin")).expect("mk the plugin dir");
    std::fs::write(dir.join("afkd-plugin.toml"), manifest).expect("manifest");
    let exec = dir.join("bin").join("webui");
    write_executable(&exec, body);
}

/// The cooperative companion: it answers `hello` in the protocol it was greeted in, **attaches to
/// the socket the daemon told it about** as any control client does (ADR-0060), appends everything
/// it learned to `$HOME/hello.jsonl`, and then parks on stdin — appending to `$HOME/shutdown.log`
/// when it reads EOF, which is the daemon's shutdown signal.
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
        .to_owned()
}

/// Every `hello` record the cooperative companion has written under `home`, in order.
fn hellos(home: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(home.join("hello.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).expect("one JSON record per line"))
        .collect()
}

/// Polls until `home/hello.jsonl` holds at least `want` records, up to `budget`.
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

/// Polls the daemon log until it holds `needle`, up to `budget`, returning what it holds.
fn wait_for_daemon_log(home: &Path, needle: &str, budget: Duration) -> String {
    let deadline = std::time::Instant::now() + budget;
    loop {
        let log = std::fs::read_to_string(daemon_log(home)).unwrap_or_default();
        if log.contains(needle) || std::time::Instant::now() >= deadline {
            return log;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

// --- the legs ----------------------------------------------------------------------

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
    let dir = dir_with_config(MAIN);
    place_companion(
        dir.path(),
        "@acme/webui",
        &companion_manifest("@acme/webui", false),
        &cooperative_companion(),
    );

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
        log.contains("companion @acme/webui: stopped (eof)"),
        "the log must say it went on the EOF, not on the grace expiring:\n{log}"
    );
}

#[test]
fn a_companion_starts_on_install_with_its_manifest_defaults() {
    // Installed and no file: it runs, is told where the daemon's socket is, and its `hello`
    // carries the manifest's defaults typed — the unwritten keys with no default absent. The
    // child reaches the daemon over the ordinary control wire, the welcome frame `afkd top`
    // gets, with no new protocol. Removing the install stops it on the next reload, and
    // putting it back starts a fresh child on the one after: the install set is the
    // configuration.
    if !python3_available() {
        eprintln!("skipping: python3 is not on PATH, and the companion is python");
        return;
    }
    let home = dir_with_config(MAIN);
    let manifest = companion_manifest("@acme/webui", false);
    place_companion(
        home.path(),
        "@acme/webui",
        &manifest,
        &cooperative_companion(),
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
    assert_eq!(hello["call"], "hello");
    assert_eq!(
        hello["name"], "@acme/webui",
        "its install name crosses: {hello}"
    );
    assert_eq!(hello["proto"], 2);
    assert_eq!(
        hello["socket"].as_str().map(Path::new),
        Some(socket_path(home.path()).as_path()),
        "the socket is the one the daemon bound, passed as data: {hello}"
    );
    assert_eq!(
        hello["settings"],
        serde_json::json!({"port": 8770, "refresh": 30000, "theme": "Dark"}),
        "the manifest's defaults, typed, and nothing else"
    );
    let state = plugin_state_dir(home.path(), "@acme/webui");
    assert_eq!(
        hello["state_dir"].as_str().map(Path::new),
        Some(state.as_path()),
        "the plugin's own state directory, passed as data: {hello}"
    );
    let mode = std::os::unix::fs::PermissionsExt::mode(
        &std::fs::symlink_metadata(&state)
            .expect("made before the companion started")
            .permissions(),
    );
    assert_eq!(mode & 0o777, 0o700, "{mode:o}");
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
    let stopped = !proc_live(pid);

    // Put back, then reloaded: a fresh child starts. Without this leg a companion *added* to
    // a running daemon never goes through the reload wiring at all.
    place_companion(
        home.path(),
        "@acme/webui",
        &manifest,
        &cooperative_companion(),
    );
    daemon.signal(libc::SIGHUP);
    let seen = wait_for_hellos(home.path(), 2, Duration::from_secs(20));
    let restarted = wait_for_daemon_log(
        home.path(),
        "companion `@acme/webui` started",
        Duration::from_secs(10),
    );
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
    assert!(stopped, "an uninstalled companion is still running");
    assert_eq!(
        seen.len(),
        2,
        "the reinstalled companion started nothing:\n{stderr}"
    );
    assert_ne!(
        seen[1]["pid"].as_i64().expect("pid") as i32,
        pid,
        "the reinstall is a genuinely new child, not a resurrected pid"
    );
    assert!(
        restarted.contains("companion `@acme/webui` started"),
        "the reload must narrate the start:\n{restarted}"
    );
    assert_eq!(out.status.code(), Some(0), "a clean drain:\n{stderr}");
}
