//! End-to-end tests of the **headless** run path (a bare `afkd`, no `-i`): the
//! server/daemon surface restored alongside the interactive dashboard.
//!
//! Most configs use the sentinel-guard idiom documented in `common`, so assertions are invariant
//! to how many times a trigger runs before the signal lands. The reload test additionally uses a
//! **versioned** service ([`versioned_service`]), whose ever-growing file makes a service's
//! *liveness* observable — what turns "the `autostart false` add never ran" from a sleep into a
//! barrier ([`wait_for_further_runs`]).

use std::fmt::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::sync::Mutex;
use std::time::Duration;

use crate::common::*;

/// `body` as a whole entry file of `package main`, importing each of `imports` first — the shape
/// every entry file below takes — and the std packages `body` uses, on its first line.
fn main_package(imports: &[&str], body: &str) -> String {
    let imports: String = imports.iter().fold(String::new(), |mut out, import| {
        let _ = writeln!(out, "import \"{import}\"");
        out
    });
    let gap = if imports.is_empty() { "" } else { "\n" };
    format!("{}\n\n{imports}{gap}{body}", std_imports(body))
}

/// A guarded interval service named `name` that touches `<name>.marker` exactly once.
fn guarded_service(name: &str) -> String {
    format!(
        r#"{name} :: service(interval) {{
  every 100ms

  on_run proc(run: afkd.Run) {{
    match sh("test ! -f {name}.marker") {{
      Ok(_) => {{
        $ touch {name}.marker
      }}
      Err(_) => {{ }}
    }}
  }}
}}
"#
    )
}

/// A versioned interval service: every run appends `version` as a line to `<name>.out`. Unlike
/// the guarded marker services above it makes the daemon's *liveness* observable — the file
/// keeps growing — which is what the reload test needs for a clock, and its last line names
/// the recipe the last run ran on.
fn versioned_service(name: &str, version: &str) -> String {
    format!(
        r"{name} :: service(interval) {{
  every 100ms

  on_run proc(run: afkd.Run) {{
    $ echo {version} >> {name}.out
  }}
}}
"
    )
}

/// The reload test's `busy` before the reload: its run touches `busy.started` and holds until
/// `gate` exists, then appends what `afkd.is_stopping()` read as it finished, on `v1`.
const BUSY_GATED: &str = r#"busy :: service(interval) {
  every 100ms

  on_run proc(run: afkd.Run) {
    _ = sh("touch busy.started; while [ ! -f gate ]; do sleep 0.05; done")
    $ echo v1 stopping=#{bool.to_str(afkd.is_stopping())} >> busy.out
  }
}
"#;

/// The reload test's `autostart false` add, which touches `parked.marker` if it ever runs.
const PARKED: &str = r"parked :: service(interval) {
  every     100ms
  autostart false

  on_run proc(run: afkd.Run) {
    $ touch parked.marker
  }
}
";

/// The lines of `path` so far, none while it does not exist.
fn lines_of(path: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// Waits until `path`'s last line reads `want`, returning whether it did inside the budget.
fn wait_for_last_line(path: &std::path::Path, want: &str) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if lines_of(path).last().is_some_and(|line| line == want) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Rewrites the entry file of the daemon rooted at `dir` with `body`, the edit a reload test
/// makes before it signals.
fn rewrite_config(dir: &std::path::Path, body: &str) {
    std::fs::write(daemon_afk(dir), body).expect("rewrite daemon.afk");
}

/// The number of runs a counting service has recorded in `path` so far.
fn run_count(path: &std::path::Path) -> usize {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .count()
}

/// Waits until the versioned service writing `path` has completed `runs` further runs past
/// `baseline`, returning whether it did inside the budget.
///
/// This is what makes the "the `autostart false` add never ran" assertion below more than a
/// sleep: its log line lands at the same instant a wrong daemon would dispatch its `Start`,
/// so reading a marker right after it is a coin flip. Advancing a *live* 100ms service by
/// several runs is a positive, daemon-driven measure that the arm-and-run window has been
/// and gone — an added service armed at the reload runs on the same cadence, so it would
/// have run `runs` times over.
fn wait_for_further_runs(path: &std::path::Path, baseline: usize, runs: usize) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if run_count(path) >= baseline + runs {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The daemon-side barrier every reload-add assertion below hangs off: poll the daemon's
/// own transcript (ADR-0065, `<state dir>/daemon.log`) until it records that `name` was
/// added, returning whether it landed inside the budget.
///
/// It has to be this line and not a marker file: an `autostart false` add *never* runs.
/// `headless_reload` writes it on the reload thread as the last thing it does for the add,
/// after the `Start` of one that starts with the daemon, so it pins "the reload has fully
/// applied" — and [`wait_for_further_runs`] then pins "long enough for an armed service to
/// have run", which is the half that makes the negative assertion bite.
fn wait_for_add(dir: &std::path::Path, name: &str) -> bool {
    wait_for_daemon_log(dir, &format!("added service `{name}` ("), 1)
}

/// Polls the daemon's **own** transcript (ADR-0065, `<state dir>/daemon.log`) until `needle`
/// has been recorded at least `count` times, returning whether it was inside the budget — a
/// daemon-side barrier for the edges that leave no marker file (a staged reload, a re-arm).
fn wait_for_daemon_log(dir: &std::path::Path, needle: &str, count: usize) -> bool {
    let log = daemon_log(dir);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if std::fs::read_to_string(&log)
            .unwrap_or_default()
            .matches(needle)
            .count()
            >= count
        {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Runs `afk status` against the daemon rooted at `dir` and returns its stdout.
fn status_output(dir: &std::path::Path) -> String {
    let mut cmd = std::process::Command::new(afk_path());
    let out = clear_layout_env(&mut cmd)
        .env("HOME", dir)
        .arg("status")
        .output()
        .expect("run afk status");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A reload puts every service on its new config as soon as it can without cutting a run
/// short. `idle` and `busy` both change: `idle`, between runs, restarts on its new recipe at
/// once, and `busy`, its run held at a gate, finishes that run on the old recipe, its stop
/// token untouched, and runs its next on the new one. Of the two adds, `added` starts as boot
/// would start it, and `parked`, `autostart false`, stays stopped. Nobody sends a `restart`
/// or a `start`. A second edit, reloaded by SIGHUP, reaches `idle` the same way, and a final
/// SIGINT drains cleanly.
#[test]
fn a_reload_restarts_each_changed_service_once_its_run_finishes_and_starts_what_it_adds() {
    let dir = dir_with_config(&main_package(
        &[],
        &format!("{}\n{BUSY_GATED}", versioned_service("idle", "v1")),
    ));
    let child = spawn_headless(dir.path(), &[]);
    let (idle_out, busy_out) = (dir.path().join("idle.out"), dir.path().join("busy.out"));
    assert!(
        wait_for_last_line(&idle_out, "v1")
            && wait_for(&dir.path().join("busy.started"), Duration::from_secs(10)),
        "`idle` must run and `busy` must hold its run before the reload; log=\n{}",
        std::fs::read_to_string(daemon_log(dir.path())).unwrap_or_default()
    );

    // Both change, `busy` losing its gate, and two services are added.
    rewrite_config(
        dir.path(),
        &main_package(
            &[],
            &format!(
                "{}\n{}\n{}\n{PARKED}",
                versioned_service("idle", "v2"),
                versioned_service("busy", "v2"),
                guarded_service("added"),
            ),
        ),
    );
    let reload = run_subcommand_args(dir.path(), &["reload"]);
    let said = String::from_utf8_lossy(&reload.stdout).into_owned();
    assert_eq!(
        reload.status.code(),
        Some(0),
        "stderr=\n{}",
        String::from_utf8_lossy(&reload.stderr)
    );
    // `idle` is between runs nearly always, but a reload that lands in its short run lets it
    // finish too, so only `busy` is sure to be named.
    let waiting = said
        .split(" · ")
        .find(|clause| clause.contains(" once "))
        .unwrap_or_else(|| panic!("the reload names no service waiting for its run: {said}"));
    assert!(
        said.starts_with("Config reloaded · 2 added, 2 changed · ")
            && waiting.split([',', ' ']).any(|word| word == "busy"),
        "the reload line names `busy` as waiting for its run: {said}"
    );

    // While its run holds, `afk status` says `busy` restarts on its new config after it, and
    // the run's output is not written yet.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let busy_line = loop {
        let line = status_line(&status_output(dir.path()), "busy").unwrap_or_default();
        if line.ends_with("  restarts on its new config after this run")
            || std::time::Instant::now() >= deadline
        {
            break line;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(
        busy_line.ends_with("  restarts on its new config after this run"),
        "`afk status` says `busy` waits for its run: {busy_line:?}"
    );
    assert!(
        !busy_out.exists(),
        "`busy`'s held run ended before its gate opened"
    );

    // `idle` runs on its new recipe with no restart from anyone, and `added` starts.
    assert!(
        wait_for_last_line(&idle_out, "v2"),
        "`idle` never ran on its new recipe: {:?}",
        lines_of(&idle_out)
    );
    assert!(
        wait_for(&dir.path().join("added.marker"), Duration::from_secs(10)),
        "the reload never started `added`"
    );

    // Released, `busy`'s run finishes on the old recipe, its token never wound, and its next
    // run is on the new one.
    std::fs::write(dir.path().join("gate"), "").expect("open the gate");
    assert!(
        wait_for_last_line(&busy_out, "v2"),
        "`busy` never ran on its new recipe: {:?}",
        lines_of(&busy_out)
    );
    let busy_lines = lines_of(&busy_out);
    assert_eq!(
        busy_lines[0], "v1 stopping=false",
        "`busy`'s held run finished on its old recipe, unstopped: {busy_lines:?}"
    );
    assert!(
        busy_lines[1..].iter().all(|line| line == "v2"),
        "every run after the held one is on the new recipe: {busy_lines:?}"
    );

    // `parked` never runs: the reload has fully applied it, and `idle` has then run five more
    // runs, any of which a `parked` armed on the same cadence would have run beside.
    let added = wait_for_add(dir.path(), "parked");
    let ticked = wait_for_further_runs(&idle_out, run_count(&idle_out), 5);
    assert!(
        added && ticked,
        "the reload never applied `parked`, or `idle` stalled"
    );
    assert!(
        !dir.path().join("parked.marker").exists(),
        "an `autostart false` add ran"
    );
    let stdout = status_output(dir.path());
    let parked_line =
        status_line(&stdout, "parked").unwrap_or_else(|| panic!("`parked` not listed: {stdout}"));
    assert!(
        parked_line.contains("stopped"),
        "`afk status` shows `parked` stopped: {parked_line}"
    );

    // A second edit, reloaded by SIGHUP, reaches `idle` the same way.
    rewrite_config(
        dir.path(),
        &main_package(
            &[],
            &format!(
                "{}\n{}\n{}\n{PARKED}",
                versioned_service("idle", "v3"),
                versioned_service("busy", "v2"),
                guarded_service("added"),
            ),
        ),
    );
    signal_child(&child, libc::SIGHUP);
    let v3 = wait_for_last_line(&idle_out, "v3");

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        v3,
        "the SIGHUP reload never reached `idle`; stderr=\n{stderr}"
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "the reloaded supervisor drains cleanly on SIGINT; stderr=\n{stderr}"
    );

    // ADR-0065: the daemon log records the SIGHUP, named, and what each reload did to each
    // service, so the operator reading it sees which change waited for a run.
    let log = std::fs::read_to_string(daemon_log(dir.path())).expect("the daemon log exists");
    for line in [
        "signal: SIGHUP",
        "Service `busy` config changed; restarts on it once its run finishes",
        "added service `added` (started)",
        "added service `parked` (stopped; autostart false)",
    ] {
        assert!(log.contains(line), "the log lacks {line:?}: {log}");
    }
}

/// A pool grows with a plugin installed after the daemon started. The daemon boots on a config
/// with no plugin; `afk install` places the poller `@local/inbox`, and a reload brings in a
/// config whose `n(2)` pool `crew` runs its trigger. The base `crew.0` takes the one item in
/// the watched dir and holds its run at a gate, so the pool mints `crew.1`, which must build
/// with the registry the reload discovered: a mint on the boot registry fails with `unknown
/// trigger kind`, and the pool never grows.
#[test]
fn a_pool_grows_on_a_plugin_installed_after_the_daemon_started() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = dir_with_config(&main_package(&[], &guarded_service("idle")));
    let child = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&dir.path().join("idle.marker"), Duration::from_secs(10)),
        "the daemon never ran `idle`; log=\n{}",
        std::fs::read_to_string(daemon_log(dir.path())).unwrap_or_default()
    );

    // The plugin's source, installed from a path while the daemon runs.
    write_poller_plugin(
        &dir.path().join("sources").join("inbox"),
        "inbox",
        Duration::from_millis(50),
    );
    let installed = run_subcommand_args(dir.path(), &["install", "sources/inbox"]);
    assert_eq!(
        installed.status.code(),
        Some(0),
        "stderr=\n{}",
        String::from_utf8_lossy(&installed.stderr)
    );

    // One item to claim, and a config whose pool runs on the plugin's trigger.
    let watched = dir.path().join("watched");
    std::fs::create_dir_all(&watched).expect("mk the watched dir");
    std::fs::write(watched.join("one.md"), "# one\n").expect("drop an item");
    rewrite_config(
        dir.path(),
        &format!(
            r#"import "afkd"

import "@local/inbox"

crew :: service(inbox) {{
  dir       "{watched}"
  every     100ms
  instances n(2)
  work_dir  "{root}"

  on_run proc(run: afkd.Run, item: inbox.Item) {{
    $ sh -c "echo #{{run.instance}} >> started; while [ ! -f gate ]; do sleep 0.05; done"
  }}
}}
"#,
            watched = watched.display(),
            root = dir.path().display(),
        ),
    );
    let reload = run_subcommand_args(dir.path(), &["reload"]);
    assert_eq!(
        reload.status.code(),
        Some(0),
        "stderr=\n{}",
        String::from_utf8_lossy(&reload.stderr)
    );

    // Both copies run: the base, and the copy the pool minted once the base was busy.
    let started = dir.path().join("started");
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while !(lines_of(&started).contains(&"0".to_owned())
        && lines_of(&started).contains(&"1".to_owned()))
    {
        assert!(
            std::time::Instant::now() < deadline,
            "the pool never ran both copies: {:?}; log=\n{}",
            lines_of(&started),
            std::fs::read_to_string(daemon_log(dir.path())).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let log = std::fs::read_to_string(daemon_log(dir.path())).expect("the daemon log exists");
    assert!(log.contains("service crew.1: spawned"), "{log}");
    for refusal in ["spawn failed", "unknown trigger kind"] {
        assert!(!log.contains(refusal), "the log says {refusal:?}: {log}");
    }

    std::fs::write(dir.path().join("gate"), "").expect("open the gate");
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(15));
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn an_agents_raw_lines_go_to_run_log_not_the_daemon_console_and_its_words_to_the_tree() {
    // ADR-0059 (firehose split): under a daemon — stdout is a journald pipe, not a
    // terminal — a line an agent's CLI writes that is no event goes to that run's `run.log`
    // ONLY and is kept off the journal, while afkd's own tree of the run's steps, the
    // agent's words under its line among them, tees to the console as well. A PATH stub
    // stands in for `claude`, emitting one raw line, one assistant line then the terminal
    // result envelope; we assert the raw line lands complete in `run.log` and never reaches
    // the piped (daemon) console, and the assistant's words are a line of the tree.
    let dir = dir_with_config(&main_package(
        &[],
        r#"import "afkd"; import "svc:interval"
fixer :: agent(claude)

demo :: service(interval) {
  every     150ms
  keep_runs Always
  jail      unconfined

  on_run proc(run: afkd.Run) {
    _ = ask fixer("fix the bug")
    $ touch ran.marker
  }
}
"#,
    ));
    // The stub `claude`: a `--version` answer for the readiness probe, then one streamed
    // assistant text event and the terminal success envelope.
    let stub = dir.path().join("stub");
    std::fs::create_dir_all(&stub).expect("mk stub dir");
    let claude = stub.join("claude");
    write_executable(
        &claude,
        "#!/bin/sh\n\
         if [ \"$1\" = \"--version\" ]; then echo \"afkd-stub-claude 0.0.0\"; exit 0; fi\n\
         printf '%s\\n' 'RAW-AGENT-LINE'\n\
         printf '%s\\n' '{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"STREAMED-AGENT-LINE\"}]}}'\n\
         printf '%s\\n' '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"done\",\"num_turns\":1}'\n",
    );

    // Spawn headless with the stub leading `PATH` so `claude` resolves to it — the guard
    // (via `spawn_headless_with_env`) reaps the daemon even if an assertion below panics.
    let path = format!(
        "{}:{}",
        stub.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let child = spawn_headless_with_env(dir.path(), &[], &[("PATH", &path)]);

    // The agent send streams its output to `run.log` before the trailing `$` line touches
    // `ran.marker`, so the marker's appearance is the barrier that the agent line has
    // already been recorded — an on-disk sentinel, not a blind "give the run a moment" sleep.
    let ran = wait_for(&dir.path().join("ran.marker"), Duration::from_secs(10));
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert!(
        ran,
        "the agent run completed and wrote run.log; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    // The agent's raw output stays OFF the daemon console (the journal firehose)...
    assert!(
        !stdout.contains("RAW-AGENT-LINE"),
        "the agent's verbatim output must not reach the daemon console; stdout=\n{stdout}"
    );
    // ...and lands complete in this run's `run.log` — the forensic record stays whole,
    // carrying both afkd's tree of the run, its stamp and service label then the
    // indentation, with the agent's words under its line, and the agent's raw line. (That
    // the tree tees to the journal is proven by the
    // `narration_reaches_the_sink_on_every_trigger` unit test, without this
    // rapid-fire scenario's stdout-flush race.)
    let logs = run_logs(dir.path(), "demo");
    assert!(
        logs.iter()
            .any(|p| std::fs::read_to_string(p).is_ok_and(|s| {
                let tree: Vec<&str> = s
                    .lines()
                    .filter_map(|line| line.split_once("[demo] ").map(|(_, rest)| rest))
                    .collect();
                tree.starts_with(&["on_run", "  fixer  fix the bug"])
                    && tree.contains(&"    STREAMED-AGENT-LINE")
                    && s.contains("RAW-AGENT-LINE")
                    && !s.contains(r#"{"type":"#)
            })),
        "run.log carries both the tree and the raw agent line; logs={logs:?}"
    );
    assert_eq!(out.status.code(), Some(0), "SIGINT drains → exit 0");
}

#[test]
fn afkd_status_reports_liveness_and_per_service_state() {
    // ADR-0059: while a daemon runs, `afk status` exits 0 and reports the running pid
    // + per-service state; after it stops (lock free) it exits 1 and says "not running".
    let dir = dir_with_config(&main_package(&[], &guarded_service("a")));
    let child = spawn_headless(dir.path(), &[]);
    // Wait for a run so the status snapshot has folded at least one.
    let ran = wait_for(&dir.path().join("a.marker"), Duration::from_secs(10));
    assert!(ran, "service `a` must run before we query status");

    // `afk status` against the SAME home reports the running daemon (exit 0).
    let mut running_cmd = std::process::Command::new(afk_path());
    let running = clear_layout_env(&mut running_cmd)
        .env("HOME", dir.path())
        .arg("status")
        .output()
        .expect("run afk status");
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
    // ...and a run/in-flight service shows its total run time ("busy" figure).
    assert!(
        stdout.contains("run "),
        "status shows per-service run time: {stdout}"
    );
    assert_eq!(out.status.code(), Some(0), "the daemon drained cleanly");

    // After the stop, the lock is free → status exits 1 (not running).
    let mut stopped_cmd = std::process::Command::new(afk_path());
    let stopped = clear_layout_env(&mut stopped_cmd)
        .env("HOME", dir.path())
        .arg("status")
        .output()
        .expect("run afk status");
    assert_eq!(stopped.status.code(), Some(1), "no daemon → status exit 1");
    assert!(
        String::from_utf8_lossy(&stopped.stdout).contains("not running"),
        "status says not running: {}",
        String::from_utf8_lossy(&stopped.stdout)
    );
}

/// The `afk status` service line for `name` (`format!("  {name:<20} ...")`), if present.
fn status_line(stdout: &str, name: &str) -> Option<String> {
    stdout
        .lines()
        .find(|l| l.starts_with(&format!("  {name:<20} ")))
        .map(str::to_owned)
}

#[test]
fn a_headless_daemon_hosts_the_control_socket_for_afkd_top() {
    // ADR-0060 §4 (amended by ADR-0075): a running daemon always hosts a UDS at
    // `~/.local/state/afkd/sock`
    // (0600), gated on the running flag (this headless run binds it; `validate`/`doctor`
    // never do). A client speaking the part-B JSONL codec attaches — Hello → Welcome with
    // `auth: none` (local trust) — receives the seed snapshot and the live event stream,
    // and a graceful drain unlinks the socket. This drives the real binary, so the whole
    // `run_headless` wiring (bind + broadcasting reporter) is *observed*, not just asserted.
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    let dir = dir_with_config(&main_package(&[], &guarded_service("a")));
    let child = spawn_headless(dir.path(), &[]);

    // The socket appears under afkd's state dir once the daemon is up.
    let socket = socket_path(dir.path());
    let bound = wait_for(&socket, Duration::from_secs(10));
    assert!(bound, "the daemon binds the control socket");
    let mode = std::fs::metadata(&socket).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "the socket is created 0600");
    // The leaf is `sock` and nothing else: ADR-0075 de-stuttered it (the containing
    // directory is now literally named `afkd`), so no file named `afkd.sock` may be
    // created beside it.
    assert!(
        !state_dir(dir.path()).join("afkd.sock").exists(),
        "the daemon creates no file named `afkd.sock`"
    );
    // Nor is the retired dotfolder created anywhere (ADR-0075: no fallback, no migration).
    assert!(
        !dir.path().join(".afkd").exists(),
        "the retired dotfolder is created nowhere"
    );
    // The other operator-facing rendering of the leaf (ADR-0065): the daemon's own transcript
    // records the resolved path it bound.
    assert!(
        wait_for_daemon_log(
            dir.path(),
            &format!("socket bound: path={}", socket.display()),
            1
        ),
        "the daemon log records the bound socket path"
    );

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
        snapshot.contains(r#""trigger_label":"Every 100ms""#),
        "the snapshot carries the trigger label from config: {snapshot}"
    );
    assert!(
        snapshot.contains(r#""trigger_detail":"interval · every 100ms""#),
        "the snapshot carries the expanded trigger detail from config: {snapshot}"
    );
    // ADR-0072: the service `group` (its namespace) rides the wire too. Service `a` is bare
    // (un-namespaced), so its group is the empty string — the top-level, no-bucket render.
    assert!(
        snapshot.contains(r#""group":"""#),
        "the snapshot carries the config-derived service group: {snapshot}"
    );

    // The interval service runs on its own; a live engine event fans out to the client.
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
fn daemon_log_records_start_and_exit() {
    // ADR-0065: a running daemon keeps its own transcript at `~/.local/state/afkd/daemon.log`. It
    // names the daemon at start (version) and — above all — records the exit with a reason
    // and an exit code on a clean drain. Drives the real binary, so the whole `run_headless`
    // daemon-log wiring is *observed*.
    let dir = dir_with_config(&main_package(&[], &guarded_service("a")));
    let child = spawn_headless(dir.path(), &[]);
    let ran = wait_for(&dir.path().join("a.marker"), Duration::from_secs(10));
    assert!(ran, "service `a` must run before we drain");

    signal_child(&child, libc::SIGTERM);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert_eq!(out.status.code(), Some(0), "SIGTERM drains → exit 0");

    let log = std::fs::read_to_string(daemon_log(dir.path())).expect("the daemon log exists");
    assert!(
        log.contains("started: version="),
        "the log names the daemon at start: {log}"
    );
    // Daemon-level service lifecycle lands too: service `a` arms at boot.
    assert!(
        log.contains("service a: armed"),
        "the daemon log records service arming: {log}"
    );
    assert!(
        log.contains("exited: reason=graceful code=0"),
        "the exit is recorded with a reason and code: {log}"
    );

    // ADR-0065 (amended): the same records are teed to stdout, where systemd captures them
    // into the journal. Both the startup records and, above all, the exit reach stdout
    // byte-identically to the file.
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("started: version="),
        "the daemon's start record reaches stdout (→ journal): {stdout}"
    );
    assert!(
        stdout.contains("service a: armed"),
        "the daemon's arming record reaches stdout: {stdout}"
    );
    assert!(
        stdout.contains("exited: reason=graceful code=0"),
        "the exit reason reaches stdout — the criterion this change exists for: {stdout}"
    );
}

#[test]
fn a_daemon_that_cannot_make_scopes_runs_uncapped_and_says_so_once() {
    // A daemon that cannot reach its service manager makes no scopes: its runs go uncapped, as
    // every run did before ceilings, and it says so exactly once, at start, as a daemon
    // record — in `daemon.log` and teed to stdout, never doubled onto stderr. Its run with no
    // sandbox still runs. The buses are pointed at nothing, so whatever unit the test runs in,
    // the manager does not answer; the reason itself is worded by the `cgroup` unit tests.
    let dir = dir_with_config(&main_package(&[], &guarded_service("a")));
    let child = spawn_headless_from(
        &afkd_path(),
        dir.path(),
        &[],
        &[
            ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent"),
            ("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nonexistent"),
        ],
    );
    assert!(
        wait_for(&dir.path().join("a.marker"), Duration::from_secs(10)),
        "service `a` must run uncapped"
    );
    signal_child(&child, libc::SIGTERM);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert_eq!(out.status.code(), Some(0), "SIGTERM drains → exit 0");

    let warning = "memory: runs are not capped: ";
    let log = std::fs::read_to_string(daemon_log(dir.path())).expect("the daemon log exists");
    let records: Vec<&str> = log.lines().filter(|l| l.contains("memory: ")).collect();
    assert_eq!(records.len(), 1, "one start-up verdict: {log}");
    assert!(records[0].contains(warning), "{}", records[0]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(stdout.matches(warning).count(), 1, "{stdout}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("memory:"), "{stderr}");
}

#[test]
fn daemon_records_and_operator_diagnostics_stay_on_disjoint_streams() {
    // ADR-0065 (amended): daemon *records* tee to stdout (→ journal), operator *diagnostics*
    // stay `eprintln!` on stderr. Neither stream carries the other's text, so no diagnostic
    // is doubled onto the journal via the record tee.
    let dir = dir_with_config(&main_package(&[], &guarded_service("a")));
    let child = spawn_headless(dir.path(), &[]);
    assert!(
        wait_for(&dir.path().join("a.marker"), Duration::from_secs(10)),
        "service `a` must run before we drain"
    );
    signal_child(&child, libc::SIGTERM);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert_eq!(out.status.code(), Some(0), "SIGTERM drains → exit 0");

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    // The record rides stdout, not stderr.
    assert!(
        stdout.contains("started: version="),
        "the start record is on stdout: {stdout}"
    );
    assert!(
        !stderr.contains("started: version="),
        "the record is not also on stderr: {stderr}"
    );
    // The operator diagnostic rides stderr, not stdout — so it is not doubled onto the journal.
    assert!(
        stderr.contains("afkd: supervising"),
        "the operator diagnostic is on stderr: {stderr}"
    );
    assert!(
        !stdout.contains("afkd: supervising"),
        "the operator diagnostic is not doubled onto stdout/journal: {stdout}"
    );
}

#[test]
fn daemon_log_honors_json_format() {
    // ADR-0065: `--log-format=json` governs `daemon.log` too, not just the service stdout
    // stream — so a Loki shipper reads the same structured records in the file. Every
    // non-empty line is a JSON object tagged `service:"afkd"`.
    let dir = dir_with_config(&main_package(&[], &guarded_service("a")));
    let child = spawn_headless(dir.path(), &["--log-format=json"]);
    let ran = wait_for(&dir.path().join("a.marker"), Duration::from_secs(10));
    assert!(ran, "service `a` must run before we drain");
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert_eq!(out.status.code(), Some(0), "SIGINT drains → exit 0");

    let log = std::fs::read_to_string(daemon_log(dir.path())).expect("the daemon log exists");
    let lines: Vec<&str> = log.lines().filter(|l| !l.is_empty()).collect();
    assert!(!lines.is_empty(), "the json daemon log is non-empty: {log}");
    for line in &lines {
        assert!(
            line.starts_with('{')
                && line.contains(r#""ts":""#)
                && line.contains(r#""service":"afkd""#),
            "every daemon-log line is an afkd JSON record: {line}"
        );
    }
    // The exit record is present in JSON form too.
    assert!(
        lines
            .iter()
            .any(|l| l.contains(r#""message":"exited: reason=graceful code=0""#)),
        "the exit is recorded as a JSON record: {log}"
    );

    // ADR-0065 (amended): the same JSON records are teed to stdout, where a Loki shipper /
    // the journal reads them — the exit record included, matching the file's json form.
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(r#""service":"afkd""#)
            && stdout.contains(r#""message":"exited: reason=graceful code=0""#),
        "the json exit record reaches stdout (→ journal): {stdout}"
    );
}

#[test]
fn a_daemon_quit_call_drains_and_exits_zero() {
    // `afkd.quit()` (ADR-0049) on the headless path drains the supervisor and exits 0 —
    // the same clean-shutdown path a `systemctl stop` takes; the process manager
    // (`Restart=always`) owns the re-launch. No signal is needed: the call itself ends the
    // run.
    let dir = dir_with_config(&main_package(
        &[],
        r#"import "afkd"; import "svc:interval"
r :: service(interval) {
  every 100ms

  on_run proc(run: afkd.Run) {
    match sh("test ! -f ran.marker") {
      Ok(_) => {
        $ touch ran.marker
        _ = afkd.quit()
      }
      Err(_) => { }
    }
  }
}
"#,
    ));
    let child = spawn_headless(dir.path(), &[]);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert_eq!(
        out.status.code(),
        Some(0),
        "afkd.quit() drains then exits 0; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

// --- the harness leaks no daemons: the `Daemon` guard reaps on Drop ---------------
//
// The two tests below pin the guard's contract directly. Every
// other test in this suite exercises it implicitly — `spawn_headless` hands back a
// `Daemon`, so a panicking assertion anywhere already reaps its daemon on unwind.

#[test]
fn a_panicking_test_reaps_its_daemon_no_orphan() {
    // The case that matters. A test that spawns a daemon and then PANICS must
    // still leave no orphan, because `Daemon`'s `Drop` runs on unwind — and a *failing*
    // test is precisely the one that would leak without this guard. Spawn inside a
    // `catch_unwind`, record the pid, wait for a run (the daemon is truly up), then panic
    // so the guard drops mid-unwind, and afterwards assert the pid is gone.
    let dir = dir_with_config(&main_package(&[], &guarded_service("a")));
    let pid_slot: Mutex<Option<u32>> = Mutex::new(None);

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let child = spawn_headless(dir.path(), &[]);
        *pid_slot.lock().unwrap() = Some(child.id());
        assert!(
            wait_for(&dir.path().join("a.marker"), Duration::from_secs(10)),
            "the daemon must run before we panic"
        );
        panic!("deliberate panic — exercises the guard's Drop on unwind");
        // `child` (a `Daemon`) drops here during unwind → kill + reap.
    }));
    assert!(result.is_err(), "the closure panicked as intended");

    let pid = pid_slot.lock().unwrap().expect("daemon pid recorded") as i32;
    // The guard reaped it (a `wait`, not just a `kill`), so the pid is fully gone —
    // `kill(pid, 0)` → ESRCH — within a short budget.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while pid_present(pid) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !pid_present(pid),
        "the panicking test's daemon (pid {pid}) outlived the unwind — the guard did not reap it"
    );
}

#[test]
fn dropping_the_guard_takes_the_daemons_children_with_it() {
    // A killed daemon takes its own children down too. A guarded run records the
    // shell's pid then `exec`s a long `sleep` that ignores the stop token, so it holds the
    // graceful drain open and forces the guard's SECOND interrupt (→ `kill_all` over the
    // child's own process group). We spawn, capture that grandchild pid, then DROP the
    // guard (no manual signals) and assert the grandchild is gone.
    let dir = dir_with_config(&main_package(
        &[],
        r#"import "afkd"; import "svc:interval"
worker :: service(interval) {
  every 200ms

  on_run proc(run: afkd.Run) {
    match sh("test ! -f started.marker") {
      Ok(_) => {
        $ touch started.marker
        $ echo $$ > child.pid; exec sleep 300
      }
      Err(_) => { }
    }
  }
}
"#,
    ));
    let child = spawn_headless(dir.path(), &[]);
    let pidfile = dir.path().join("child.pid");
    assert!(
        wait_for(&pidfile, Duration::from_secs(10)),
        "the in-flight child never recorded its pid"
    );
    let grandchild: i32 = read_trimmed(dir.path(), "child.pid")
        .parse()
        .expect("child.pid is a number");
    assert!(
        proc_live(grandchild),
        "the grandchild should be alive before the drop"
    );

    // Drop the guard: its `Drop` escalates 1st→2nd SIGINT, driving the daemon's forced
    // `kill_all` down through the child's process group.
    drop(child);

    // The grandchild is reparented to init and reaped there, so poll `/proc` for gone
    // (missing or `Z`) rather than `kill(pid, 0)` (a lingering zombie still answers that).
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while proc_live(grandchild) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !proc_live(grandchild),
        "dropping the guard must tear down the daemon's in-flight child (pid {grandchild})"
    );
}
