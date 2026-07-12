//! End-to-end tests of the **headless** run path (a bare `afkd`, no `-i`): the
//! server/daemon surface restored alongside the interactive dashboard.
//!
//! Every config uses the sentinel-guard idiom documented in `common`, so assertions
//! are invariant to how many times a trigger fires before the signal lands.

mod common;

use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use common::*;

/// The restart-request exit code the headless `afkd_quit_and_restart` maps to
/// (ADR-0049) — kept in sync with `afkd_app::RESTART_EXIT_CODE`.
const RESTART_EXIT_CODE: i32 = 75;

/// A guarded interval service named `name` that touches `<name>.marker` exactly once.
fn guarded_service(name: &str) -> String {
    format!(
        r#"service {name} {{
             trigger interval {{ every 100ms }}
             on_trigger {{
               if run_cmd "test ! -f {name}.marker" {{ run_cmd "touch {name}.marker" }}
             }}
           }}"#
    )
}

#[test]
fn sighup_reloads_and_adds_a_new_service() {
    // A live SIGHUP reload adds a service: start with service `a`, rewrite the config to
    // ALSO define `b`, send SIGHUP, and prove `b` arms and fires (its marker appears) —
    // the headless counterpart of the TUI's `Ctrl-R` reconcile. A final SIGINT drains
    // cleanly (exit 0).
    let dir = dir_with_config(&guarded_service("a"));
    let child = spawn_headless(dir.path(), &[]);

    // `a` runs first — its marker proves the supervisor is up.
    let a_fired = wait_for(&dir.path().join("a.marker"), Duration::from_secs(10));
    assert!(a_fired, "service `a` must fire before the reload");

    // Rewrite the config to add `b`, then SIGHUP to reload it in place.
    write_sibling(
        dir.path(),
        "afkd.conf",
        &format!("{}\n{}", guarded_service("a"), guarded_service("b")),
    );
    signal_child(&child, libc::SIGHUP);

    // The reload inserts and starts `b`; its marker proves the new service armed.
    let b_fired = wait_for(&dir.path().join("b.marker"), Duration::from_secs(10));

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert!(
        b_fired,
        "SIGHUP must add and start service `b`; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "the reloaded supervisor still drains cleanly on SIGINT"
    );
}

#[test]
fn a_reload_command_over_the_socket_reconciles_config() {
    // ADR-0060 §2: a `reload` command over the control socket drives the SAME headless
    // reconcile a SIGHUP does. Start with service `a`, rewrite the config to ALSO define
    // `b`, then — instead of `signal_child(SIGHUP)` — attach to the UDS (Hello → Welcome
    // → Snapshot) and write `{"type":"command","command":"reload"}`, and prove `b` arms
    // and fires (its marker appears). A final SIGINT drains cleanly (exit 0). This drives
    // the real binary, so the whole wire → host → reload-channel → `headless_reload` path
    // is *observed*, not just asserted.
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    let dir = dir_with_config(&guarded_service("a"));
    let child = spawn_headless(dir.path(), &[]);

    // `a` runs first — its marker proves the supervisor is up.
    let a_fired = wait_for(&dir.path().join("a.marker"), Duration::from_secs(10));
    assert!(a_fired, "service `a` must fire before the reload");

    // Rewrite the config to add `b`, then attach and send a `reload` over the socket.
    write_sibling(
        dir.path(),
        "afkd.conf",
        &format!("{}\n{}", guarded_service("a"), guarded_service("b")),
    );

    let socket = dir.path().join(".afkd").join("afkd.sock");
    let bound = wait_for(&socket, Duration::from_secs(10));
    assert!(bound, "the daemon binds the control socket");
    let stream = UnixStream::connect(&socket).expect("attach to the control socket");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    writer
        .write_all(b"{\"afkd\":\"hello\",\"proto\":1}\n")
        .unwrap();
    writer.flush().unwrap();
    // Drive past the Welcome and the seed Snapshot so we are fully attached before the
    // command, so it cannot race registration.
    let mut welcome = String::new();
    reader.read_line(&mut welcome).unwrap();
    assert!(
        welcome.contains(r#""afkd":"welcome""#),
        "welcomed: {welcome}"
    );
    let mut snapshot = String::new();
    reader.read_line(&mut snapshot).unwrap();
    assert!(
        snapshot.contains(r#""type":"meta""#),
        "a seed snapshot follows the welcome: {snapshot}"
    );
    writer
        .write_all(b"{\"type\":\"command\",\"command\":\"reload\"}\n")
        .unwrap();
    writer.flush().unwrap();

    // The reload inserts and starts `b`; its marker proves the new service armed.
    let b_fired = wait_for(&dir.path().join("b.marker"), Duration::from_secs(10));

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert!(
        b_fired,
        "a `reload` command must add and start service `b`; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "the reloaded supervisor still drains cleanly on SIGINT"
    );
}

#[test]
fn a_run_agent_streams_its_output_to_the_headless_console() {
    // The headless console streams a `run_agent`'s decoded turn-by-turn output — the
    // same activity the TUI log view shows (ADR-0058) — so a long agent run narrates its
    // progress instead of sitting silent between `[RUN]` and `[OK]`. A PATH stub stands
    // in for `claude`, emitting one assistant line then the terminal result envelope.
    let dir = dir_with_config(
        r#"agent fixer { worker claude }
           service demo {
             trigger interval { every 150ms }
             run { run_agent fixer { prompt "fix the bug" } }
           }"#,
    );
    // The stub `claude`: a `--version` answer for the readiness probe, then one streamed
    // assistant text event and the terminal success envelope.
    let stub = dir.path().join("stub");
    std::fs::create_dir_all(&stub).expect("mk stub dir");
    let claude = stub.join("claude");
    std::fs::write(
        &claude,
        "#!/bin/sh\n\
         if [ \"$1\" = \"--version\" ]; then echo \"afkd-stub-claude 0.0.0\"; exit 0; fi\n\
         printf '%s\\n' '{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"STREAMED-AGENT-LINE\"}]}}'\n\
         printf '%s\\n' '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"done\",\"num_turns\":1}'\n",
    )
    .expect("write stub claude");
    let mut perms = std::fs::metadata(&claude).expect("stat stub").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&claude, perms).expect("chmod stub");

    // Spawn headless with the stub leading `PATH` so `claude` resolves to it.
    let path = format!(
        "{}:{}",
        stub.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let child = std::process::Command::new(bin_path())
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .env_remove("AFKD_HOME")
        .env("PATH", path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn afkd");

    // The stub writes no on-disk marker; the agent line on the console IS the signal, so
    // give the fire a moment, then drain.
    std::thread::sleep(Duration::from_secs(2));
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("STREAMED-AGENT-LINE"),
        "the agent's streamed output must reach the headless console; stdout=\n{stdout}\nstderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(0), "SIGINT drains → exit 0");
}

#[test]
fn afkd_status_reports_liveness_and_per_service_state() {
    // ADR-0059: while a daemon runs, `afkd status` exits 0 and reports the running pid
    // + per-service state; after it stops (lock free) it exits 1 and says "not running".
    let dir = dir_with_config(&guarded_service("a"));
    let child = spawn_headless(dir.path(), &[]);
    // Wait for a fire so the status snapshot has folded at least one.
    let fired = wait_for(&dir.path().join("a.marker"), Duration::from_secs(10));
    assert!(fired, "service `a` must fire before we query status");

    // `afkd status` against the SAME home reports the running daemon (exit 0).
    let running = std::process::Command::new(bin_path())
        .env("HOME", dir.path())
        .env_remove("AFKD_HOME")
        .arg("status")
        .output()
        .expect("run afkd status");
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));

    let stdout = String::from_utf8_lossy(&running.stdout);
    assert_eq!(
        running.status.code(),
        Some(0),
        "a running daemon → status exit 0"
    );
    assert!(
        stdout.contains("running (pid"),
        "status names the pid: {stdout}"
    );
    assert!(stdout.contains('a'), "status lists the service: {stdout}");
    // The header carries the run-wide usage clause (mirrors the interactive header)...
    assert!(
        stdout.lines().next().unwrap_or("").contains("tok"),
        "status header shows aggregate usage: {stdout}"
    );
    // ...and a fired/in-flight service shows its total run time ("busy" figure).
    assert!(
        stdout.contains("run "),
        "status shows per-service run time: {stdout}"
    );
    assert_eq!(out.status.code(), Some(0), "the daemon drained cleanly");

    // After the stop, the lock is free → status exits 1 (not running).
    let stopped = std::process::Command::new(bin_path())
        .env("HOME", dir.path())
        .env_remove("AFKD_HOME")
        .arg("status")
        .output()
        .expect("run afkd status");
    assert_eq!(stopped.status.code(), Some(1), "no daemon → status exit 1");
    assert!(
        String::from_utf8_lossy(&stopped.stdout).contains("not running"),
        "status says not running: {}",
        String::from_utf8_lossy(&stopped.stdout)
    );
}

#[test]
fn log_format_json_emits_one_json_object_per_line() {
    // ADR-0059: `--log-format=json` renders each service line as a JSON object on
    // stdout with ts/service/stream/message fields.
    let dir = dir_with_config(
        r#"service demo {
             trigger interval { every 150ms }
             run { run_cmd "echo hello"; run_cmd "touch fired.marker" }
           }"#,
    );
    let child = spawn_headless(dir.path(), &["--log-format=json"]);
    // Wait for a real fire (a marker) rather than a blind sleep — first-run bootstrap
    // makes timing unreliable — then let a few more lines flush before draining.
    let fired = wait_for(&dir.path().join("fired.marker"), Duration::from_secs(10));
    std::thread::sleep(Duration::from_millis(200));
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert!(
        fired,
        "the service must fire in JSON mode; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    // The child echo is a JSON object on stream stdout with a ts and the demo service.
    let json_line = stdout
        .lines()
        .find(|l| l.starts_with('{') && l.contains(r#""message":"[echo] hello""#))
        .unwrap_or_else(|| {
            panic!(
                "no echo JSON line; stdout ({} bytes)=\n{stdout}",
                stdout.len()
            )
        });
    assert!(json_line.contains(r#""service":"demo""#), "{json_line}");
    assert!(json_line.contains(r#""stream":"stdout""#), "{json_line}");
    assert!(json_line.contains(r#""ts":""#), "{json_line}");
    assert_eq!(out.status.code(), Some(0), "SIGINT drains → exit 0");
}

#[test]
fn a_headless_daemon_hosts_the_control_socket_for_afkd_top() {
    // ADR-0060 §4: a running daemon always hosts a per-home UDS at `~/.afkd/afkd.sock`
    // (0600), gated on the running flag (this headless run binds it; `validate`/`doctor`
    // never do). A client speaking the part-B JSONL codec attaches — Hello → Welcome with
    // `auth: none` (local trust) — receives the seed snapshot and the live event stream,
    // and a graceful drain unlinks the socket. This drives the real binary, so the whole
    // `run_headless` wiring (bind + broadcasting reporter) is *observed*, not just asserted.
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    let dir = dir_with_config(&guarded_service("a"));
    let child = spawn_headless(dir.path(), &[]);

    // The socket appears under the per-home `.afkd` dir once the daemon is up.
    let socket = dir.path().join(".afkd").join("afkd.sock");
    let bound = wait_for(&socket, Duration::from_secs(10));
    assert!(bound, "the daemon binds the control socket");
    let mode = std::fs::metadata(&socket).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "the socket is created 0600");

    // Attach and speak the codec: Hello → Welcome(auth none), then the seed snapshot,
    // then the live event stream.
    let stream = UnixStream::connect(&socket).expect("attach to the control socket");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    writer
        .write_all(b"{\"afkd\":\"hello\",\"proto\":1}\n")
        .unwrap();
    writer.flush().unwrap();

    let mut welcome = String::new();
    reader.read_line(&mut welcome).unwrap();
    assert!(
        welcome.contains(r#""afkd":"welcome""#),
        "welcomed: {welcome}"
    );
    assert!(
        welcome.contains(r#""auth":"none""#),
        "UDS auth is none: {welcome}"
    );

    let mut snapshot = String::new();
    reader.read_line(&mut snapshot).unwrap();
    assert!(
        snapshot.contains(r#""type":"meta""#),
        "a seed snapshot follows the welcome: {snapshot}"
    );
    assert!(
        snapshot.contains(r#""name":"a""#),
        "the snapshot names the configured service: {snapshot}"
    );
    // ADR-0060 §3 / card [D1]: the seed is a *full* dashboard, so it carries the
    // per-service fields the afkd-tui model needs — trigger label + expanded detail —
    // computed from the config app-side, not just the host relaying a name.
    assert!(
        snapshot.contains(r#""trigger_label":"interval 100ms""#),
        "the snapshot carries the trigger label from config: {snapshot}"
    );
    assert!(
        snapshot.contains(r#""trigger_detail":"interval · every 100ms""#),
        "the snapshot carries the expanded trigger detail from config: {snapshot}"
    );

    // The interval service fires on its own; a live engine event fans out to the client.
    let mut saw_event = false;
    for _ in 0..100 {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        if line.contains(r#""type":"event""#) && line.contains(r#""service":"a""#) {
            saw_event = true;
            break;
        }
    }
    assert!(
        saw_event,
        "a live engine event fans out to the attached client"
    );

    // A graceful drain exits 0 and unlinks the socket (clean-shutdown removal).
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert_eq!(
        out.status.code(),
        Some(0),
        "SIGINT drains → exit 0; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!socket.exists(), "a clean shutdown unlinks the socket");
}

#[test]
fn a_headless_daemon_fans_log_lines_to_afkd_top() {
    // ADR-0063: a running daemon fans each service's child output line out over the
    // control socket as a `log` frame, so `afkd top` renders a live log pane. A service
    // echoes a marker line on an interval; a client attaches (Hello → Welcome →
    // Snapshot) and reads the stream until it sees a `{"type":"log",…,"service":"a",…}`
    // frame carrying that text. Drives the real binary, so the whole install_log_broadcast
    // + tap_log_broadcast + BroadcastLogSink wiring is *observed*, not just asserted.
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    let dir = dir_with_config(
        r#"service a {
             trigger interval { every 100ms }
             run { run_cmd "echo LOG-ON-THE-WIRE" }
           }"#,
    );
    let child = spawn_headless(dir.path(), &[]);

    let socket = dir.path().join(".afkd").join("afkd.sock");
    let bound = wait_for(&socket, Duration::from_secs(10));
    assert!(bound, "the daemon binds the control socket");

    let stream = UnixStream::connect(&socket).expect("attach to the control socket");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    writer
        .write_all(b"{\"afkd\":\"hello\",\"proto\":1}\n")
        .unwrap();
    writer.flush().unwrap();

    // Drive past the Welcome and the seed Snapshot so we are fully attached.
    let mut welcome = String::new();
    reader.read_line(&mut welcome).unwrap();
    assert!(
        welcome.contains(r#""afkd":"welcome""#),
        "welcomed: {welcome}"
    );
    let mut snapshot = String::new();
    reader.read_line(&mut snapshot).unwrap();
    assert!(
        snapshot.contains(r#""type":"meta""#),
        "a seed snapshot follows the welcome: {snapshot}"
    );

    // The interval service fires and echoes; its stdout line crosses the wire as a `log`
    // frame tagged with the service and stream.
    let mut saw_log = false;
    for _ in 0..200 {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        if line.contains(r#""type":"log""#)
            && line.contains(r#""service":"a""#)
            && line.contains(r#""stream":"stdout""#)
            && line.contains("LOG-ON-THE-WIRE")
        {
            saw_log = true;
            break;
        }
    }

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert!(
        saw_log,
        "a child log line fans out to the attached client; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "SIGINT drains → exit 0; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn afkd_quit_and_restart_exits_the_restart_code_headless() {
    // The `afkd_quit_and_restart` step (ADR-0049) on the headless path drains and exits
    // the dedicated restart code (75) — it does NOT re-exec in place; the process manager
    // owns the re-launch. No signal is needed: the step itself ends the run.
    let dir = dir_with_config(
        r#"service r {
             trigger interval { every 100ms }
             on_trigger {
               if run_cmd "test ! -f fired.marker" {
                 run_cmd "touch fired.marker"
                 afkd_quit_and_restart
               }
             }
           }"#,
    );
    let child = spawn_headless(dir.path(), &[]);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert_eq!(
        out.status.code(),
        Some(RESTART_EXIT_CODE),
        "afkd_quit_and_restart drains then exits the restart code; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
