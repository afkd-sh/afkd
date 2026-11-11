//! End to end through the real binary: a joined daemon keeps a link to a loopback stand-in for
//! afkd's server and runs the configuration the stand-in assigns it, held in
//! memory only. Each run is under a temp `$HOME` whose credential file names the stand-in.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::{Duration, Instant, SystemTime};

use common::cloudlink::CloudLink;
use common::*;

mod common;

/// A machine's credential, shaped as the server mints one.
const CREDENTIAL: &str = "afk_machine_Qm9vZ2xlIGlzIG5vdCBhIGNyZWRlbnRpYWwgYXQgYWxs";

/// How long a daemon may take to bind, link, run, settle or drain.
const BUDGET: Duration = Duration::from_secs(20);

/// How long a daemon that should run nothing more is watched for a run.
const QUIET: Duration = Duration::from_secs(3);

/// The marker every configuration file carries in a comment, so a copy of it on disk is found.
const MARKER: &str = "cloud-marker-7f3a-監視";

/// The machine's own files: `ticker` writes `ticks`, and its `jobs` package writes
/// `disk-jobs`. A joined daemon runs neither.
const OWN_DAEMON: &str = r#"import "afkd"; import "service:interval"
import "jobs"

ticker :: service(interval) {
  every    300ms
  work_dir "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo チック >> ticks"
  }
}
"#;

/// The machine's own `jobs` package.
const OWN_JOBS: &str = r#"import "afkd"; import "service:interval"

writer :: service(interval) {
  every    300ms
  work_dir "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo disk >> disk-jobs"
  }
}
"#;

/// A configuration's `daemon.afkd`, importing the configuration's own `jobs`: `cloud_ticker` writes
/// `cloud-ticks`.
const CLOUD_DAEMON: &str = r#"import "afkd"; import "service:interval"
import "jobs"

// @MARKER@ — the configuration's own config
cloud_ticker :: service(interval) {
  every    300ms
  work_dir "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo 監視 >> cloud-ticks"
  }
}
"#;

/// The configuration's `jobs` package: its `writer` writes `cloud-jobs`.
const CLOUD_JOBS: &str = r#"import "afkd"; import "service:interval"

// @MARKER@ — ジョブ
writer :: service(interval) {
  every    300ms
  work_dir "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo ジョブ >> cloud-jobs"
  }
}
"#;

/// A configuration whose `long` service runs one build at a time: it writes `started`, waits for
/// the file `gate`, then writes `@END@`. `@EXTRA@` is more of the file.
const CLOUD_LONG: &str = r#"import "afkd"; import "service:interval"

// @MARKER@
long :: service(interval) {
  every    200ms
  work_dir "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo started >> long-log; while [ ! -f gate ]; do sleep 0.1; done; echo @END@ >> long-log"
  }
}
@EXTRA@"#;

/// A service a saved change adds, which starts with the daemon.
const ADDED: &str = r#"
added :: service(interval) {
  every    300ms
  work_dir "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo 追加 >> added-ticks"
  }
}
"#;

/// Two services on no lane, due together: each run writes its name to `started`, then waits for
/// the file `gate`.
const CLOUD_PAIR: &str = r#"import "afkd"; import "service:interval"

// @MARKER@ — two at once
first :: service(interval) {
  every    200ms
  work_dir "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo first >> started; while [ ! -f gate ]; do sleep 0.1; done"
  }
}

second :: service(interval) {
  every    200ms
  work_dir "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo second >> started; while [ ! -f gate ]; do sleep 0.1; done"
  }
}
"#;

/// The frame assigning `configuration` its `files`, each with `@HOME@` and `@MARKER@` filled in,
/// at most `limit` runs at once.
fn frame(home: &Path, configuration: Option<&str>, limit: u32, files: &[(&str, &str)]) -> String {
    let files: BTreeMap<&str, String> = files
        .iter()
        .map(|(path, text)| (*path, fill(home, text)))
        .collect();
    serde_json::json!({ "configuration": configuration, "limit": limit, "files": files })
        .to_string()
}

/// `text` with the home and the marker in.
fn fill(home: &Path, text: &str) -> String {
    text.replace("@HOME@", &home.display().to_string())
        .replace("@MARKER@", MARKER)
}

/// The `long` configuration, its build ending with `end`, `extra` after it, at most `limit` runs
/// at once.
fn long_configuration(home: &Path, end: &str, extra: &str, limit: u32) -> String {
    let daemon = CLOUD_LONG.replace("@END@", end).replace("@EXTRA@", extra);
    frame(home, Some("develop"), limit, &[("daemon.afkd", &daemon)])
}

/// A home holding the machine's own files, joined to `server`.
fn joined_home(server: &str) -> tempfile::TempDir {
    let home = dir_with_config(NEUTRAL);
    let own = |text: &str| text.replace("@HOME@", &home.path().display().to_string());
    fs::write(daemon_afkd(home.path()), own(OWN_DAEMON)).expect("write the machine's files");
    let jobs = config_dir(home.path()).join("jobs");
    fs::create_dir_all(&jobs).expect("mk the machine's jobs");
    fs::write(jobs.join("jobs.afkd"), own(OWN_JOBS)).expect("write the machine's jobs");
    let file = state_dir(home.path()).join("cloud.json");
    fs::create_dir_all(file.parent().expect("the state dir")).expect("mk the state dir");
    let body = serde_json::json!({
        "server": server,
        "organization": "acme",
        "machine": "orbit",
        "credential": CREDENTIAL,
    });
    fs::write(&file, body.to_string()).expect("plant the credential file");
    home
}

/// Starts a daemon under `home` and waits for its control socket.
fn start_daemon(home: &Path) -> Daemon {
    let daemon = spawn_headless(home, &[]);
    assert!(
        wait_for(&socket_path(home), BUDGET),
        "the daemon never bound its control socket"
    );
    daemon
}

/// Drains the daemon and returns what it printed.
fn drain(daemon: Daemon) -> Output {
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// The lines of `name` under `home`, none when it is not there.
fn lines(home: &Path, name: &str) -> Vec<String> {
    fs::read_to_string(home.join(name))
        .map(|text| text.lines().map(str::to_owned).collect())
        .unwrap_or_default()
}

/// Waits until `holds`, within [`BUDGET`].
fn eventually(what: &str, holds: impl Fn() -> bool) {
    let deadline = Instant::now() + BUDGET;
    while !holds() {
        assert!(Instant::now() < deadline, "never: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The daemon log under `home`.
fn log(home: &Path) -> String {
    fs::read_to_string(daemon_log(home)).unwrap_or_default()
}

/// Every file under `dir`, with its bytes and its modification time.
fn snapshot(dir: &Path) -> BTreeMap<PathBuf, (Vec<u8>, SystemTime)> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(dir).expect("read the dir") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            files.extend(snapshot(&path));
        } else {
            let modified = fs::metadata(&path)
                .and_then(|meta| meta.modified())
                .expect("a modification time");
            files.insert(
                path.clone(),
                (fs::read(&path).expect("read a file"), modified),
            );
        }
    }
    files
}

/// Every file under `dir` whose bytes hold `needle`.
fn files_holding(dir: &Path, needle: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return found;
    };
    for entry in entries {
        let path = entry.expect("dir entry").path();
        if path.is_dir() && !path.is_symlink() {
            found.extend(files_holding(&path, needle));
        } else if fs::read(&path).is_ok_and(|bytes| {
            bytes
                .windows(needle.len())
                .any(|window| window == needle.as_bytes())
        }) {
            found.push(path);
        }
    }
    found
}

/// The service rows `afkd status` prints, by name.
fn status_names(home: &Path) -> Vec<String> {
    let out = run_subcommand_args(home, &["status"]);
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .skip(1)
        .filter_map(|line| line.split_whitespace().next().map(str::to_owned))
        .collect()
}

#[test]
fn a_machine_put_in_a_configuration_runs_its_config_from_memory_and_writes_none_of_it() {
    let server = CloudLink::start(CREDENTIAL, r#"{"configuration":null,"limit":1,"files":{}}"#);
    let home = joined_home(server.base_url());
    let own = snapshot(&config_dir(home.path()));
    let daemon = start_daemon(home.path());

    // In no configuration it runs nothing; put in one, it runs the configuration.
    eventually("a link", || server.upgrades() == 1);
    std::thread::sleep(QUIET);
    assert_eq!(
        lines(home.path(), "cloud-ticks"),
        Vec::<String>::new(),
        "a machine in no configuration ran"
    );
    server.set(&frame(
        home.path(),
        Some("develop"),
        1,
        &[
            ("daemon.afkd", CLOUD_DAEMON),
            ("jobs/jobs.afkd", CLOUD_JOBS),
        ],
    ));
    eventually("the configuration's ticker runs", || {
        lines(home.path(), "cloud-ticks").len() >= 2
    });
    eventually("the configuration's own jobs runs", || {
        lines(home.path(), "cloud-jobs").len() >= 2
    });
    assert_eq!(lines(home.path(), "cloud-ticks")[0], "監視");
    assert_eq!(lines(home.path(), "cloud-jobs")[0], "ジョブ");
    let mut names = status_names(home.path());
    names.sort();
    assert_eq!(names, ["cloud_ticker", "jobs.writer"], "{names:?}");

    drain(daemon);
    assert!(
        lines(home.path(), "ticks").is_empty(),
        "the machine's files ran"
    );
    assert!(
        lines(home.path(), "disk-jobs").is_empty(),
        "the machine's jobs ran"
    );
    assert_eq!(
        files_holding(home.path(), MARKER),
        Vec::<PathBuf>::new(),
        "a configuration file reached the disk"
    );
    assert_eq!(
        snapshot(&config_dir(home.path())),
        own,
        "the machine's files are as they were"
    );
    assert!(
        log(home.path()).contains(&format!(
            "configuration develop: config from {}",
            server.base_url()
        )),
        "{}",
        log(home.path())
    );
}

#[test]
fn a_change_saved_in_the_configuration_reloads_it_and_a_running_build_keeps_going() {
    let server = CloudLink::start(CREDENTIAL, r#"{"configuration":null,"limit":1,"files":{}}"#);
    let home = joined_home(server.base_url());
    server.set(&long_configuration(home.path(), "finished", "", 2));
    let daemon = start_daemon(home.path());
    eventually("the build starts", || {
        lines(home.path(), "long-log") == ["started"]
    });

    // The saved change edits the running service and adds one that starts with the daemon, and
    // runs beside the build under a limit of 2.
    server.set(&long_configuration(home.path(), "finished-v2", ADDED, 2));
    eventually("the added service runs", || {
        !lines(home.path(), "added-ticks").is_empty()
    });
    assert!(
        log(home.path()).contains("Service `long` config changed; staged (restart to adopt)"),
        "{}",
        log(home.path())
    );
    // The running build was kept: it ends as it began, on the recipe it started with.
    assert_eq!(lines(home.path(), "long-log"), ["started"]);
    fs::write(home.path().join("gate"), "").expect("open the gate");
    eventually("the build finishes", || {
        lines(home.path(), "long-log").get(1).map(String::as_str) == Some("finished")
    });
    // Then the service restarts on the saved config, which no operator has to adopt.
    eventually("the saved config runs", || {
        lines(home.path(), "long-log").contains(&"finished-v2".to_owned())
    });
    drain(daemon);
}

#[test]
fn taking_the_machine_out_lets_its_run_finish_and_drops_the_config() {
    let server = CloudLink::start(CREDENTIAL, r#"{"configuration":null,"limit":1,"files":{}}"#);
    let home = joined_home(server.base_url());
    server.set(&long_configuration(home.path(), "finished", "", 1));
    let daemon = start_daemon(home.path());
    eventually("the build starts", || {
        lines(home.path(), "long-log") == ["started"]
    });

    server.set(r#"{"configuration":null,"limit":1,"files":{}}"#);
    eventually("the take-out reloads", || {
        log(home.path()).contains("runs none of this machine's files")
    });
    assert_eq!(
        lines(home.path(), "long-log"),
        ["started"],
        "the run was cut"
    );
    fs::write(home.path().join("gate"), "").expect("open the gate");
    eventually("the run finishes", || {
        lines(home.path(), "long-log") == ["started", "finished"]
    });
    eventually("the service is gone", || {
        status_names(home.path()).is_empty()
    });
    std::thread::sleep(QUIET);
    assert_eq!(
        lines(home.path(), "long-log"),
        ["started", "finished"],
        "a run started after the take-out"
    );
    assert_eq!(
        status_names(home.path()),
        Vec::<String>::new(),
        "the dropped config left a service"
    );
    drain(daemon);
}

#[test]
fn a_machine_put_back_while_its_run_finishes_runs_the_configuration_again_after_it() {
    let server = CloudLink::start(CREDENTIAL, r#"{"configuration":null,"limit":1,"files":{}}"#);
    let home = joined_home(server.base_url());
    let long = long_configuration(home.path(), "finished", "", 1);
    server.set(&long);
    let daemon = start_daemon(home.path());
    eventually("the build starts", || {
        lines(home.path(), "long-log") == ["started"]
    });

    // Taken out mid-build, then put back before the build ends.
    server.set(r#"{"configuration":null,"limit":1,"files":{}}"#);
    eventually("the take-out reloads", || {
        log(home.path()).contains("runs none of this machine's files")
    });
    server.set(&long);
    // Give the put-back frame the loopback link's time to land while the build still runs.
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(
        lines(home.path(), "long-log"),
        ["started"],
        "the run was cut"
    );
    fs::write(home.path().join("gate"), "").expect("open the gate");
    eventually("the configuration runs its service again", || {
        lines(home.path(), "long-log").starts_with(&[
            "started".to_owned(),
            "finished".to_owned(),
            "started".to_owned(),
        ])
    });
    assert_eq!(status_names(home.path()), ["long"]);
    drain(daemon);
}

#[test]
fn a_dropped_link_is_opened_again_and_the_config_fetched_anew() {
    let server = CloudLink::start(CREDENTIAL, r#"{"configuration":null,"limit":1,"files":{}}"#);
    let home = joined_home(server.base_url());
    server.set(&frame(
        home.path(),
        Some("develop"),
        1,
        &[
            ("daemon.afkd", CLOUD_DAEMON),
            ("jobs/jobs.afkd", CLOUD_JOBS),
        ],
    ));
    let daemon = start_daemon(home.path());
    eventually("the configuration runs", || {
        !lines(home.path(), "cloud-ticks").is_empty()
    });

    // The link drops, and the configuration changes while none is open.
    server.drop_links();
    std::thread::sleep(Duration::from_millis(300));
    let changed = CLOUD_DAEMON.replace("cloud-ticks", "cloud-ticks-2");
    server.set(&frame(
        home.path(),
        Some("develop"),
        1,
        &[("daemon.afkd", &changed), ("jobs/jobs.afkd", CLOUD_JOBS)],
    ));
    eventually("the changed configuration runs", || {
        !lines(home.path(), "cloud-ticks-2").is_empty()
    });
    assert!(server.upgrades() >= 2, "the link was not opened again");
    assert!(
        log(home.path()).contains("cloud: no link to "),
        "{}",
        log(home.path())
    );
    drain(daemon);
}

#[test]
fn a_restarted_machine_fetches_its_config_again() {
    let server = CloudLink::start(CREDENTIAL, r#"{"configuration":null,"limit":1,"files":{}}"#);
    let home = joined_home(server.base_url());
    server.set(&frame(
        home.path(),
        Some("develop"),
        1,
        &[
            ("daemon.afkd", CLOUD_DAEMON),
            ("jobs/jobs.afkd", CLOUD_JOBS),
        ],
    ));
    let daemon = start_daemon(home.path());
    eventually("the configuration runs", || {
        !lines(home.path(), "cloud-ticks").is_empty()
    });
    drain(daemon);

    let before = lines(home.path(), "cloud-ticks").len();
    let daemon = start_daemon(home.path());
    eventually("the configuration runs again", || {
        lines(home.path(), "cloud-ticks").len() > before
    });
    assert_eq!(server.upgrades(), 2, "one link per start");
    drain(daemon);
    assert_eq!(files_holding(home.path(), MARKER), Vec::<PathBuf>::new());
}

#[test]
fn a_machine_runs_at_most_its_limit_at_once_and_a_raised_limit_reloads_nothing() {
    let server = CloudLink::start(CREDENTIAL, r#"{"configuration":null,"limit":1,"files":{}}"#);
    let home = joined_home(server.base_url());
    let pair = |limit| {
        frame(
            home.path(),
            Some("develop"),
            limit,
            &[("daemon.afkd", CLOUD_PAIR)],
        )
    };
    server.set(&pair(1));
    let daemon = start_daemon(home.path());

    // Two services due together under a limit of 1: one runs, and the other waits for it.
    eventually("a run starts", || !lines(home.path(), "started").is_empty());
    std::thread::sleep(QUIET);
    let started = lines(home.path(), "started");
    assert_eq!(started.len(), 1, "two runs ran at once: {started:?}");
    let other = if started[0] == "first" {
        "second"
    } else {
        "first"
    };
    let status = run_subcommand_args(home.path(), &["status"]);
    let status = String::from_utf8_lossy(&status.stdout).into_owned();
    let row = status
        .lines()
        .find(|line| line.split_whitespace().next() == Some(other))
        .unwrap_or_else(|| panic!("no `{other}` row in\n{status}"));
    assert!(
        row.contains("queued") && row.contains("[the machine's run limit]"),
        "{status}"
    );
    assert!(
        log(home.path()).contains(&format!(
            "service {other}: queued (the machine's run limit)"
        )),
        "{}",
        log(home.path())
    );

    // A frame raising the limit to 2 lets the held run start beside the first, which goes on.
    server.set(&pair(2));
    eventually("the held run starts", || {
        let mut started = lines(home.path(), "started");
        started.sort();
        started == ["first", "second"]
    });
    let reloads = log(home.path())
        .matches("configuration develop: config from")
        .count();
    assert_eq!(reloads, 1, "the raised limit reloaded the config");

    // `afkd cloud` says what the daemon runs, and at what limit. The stand-in answers no
    // identity request, so the rows are the ones a server that cannot be asked leaves.
    let cloud = || {
        let out = run_subcommand_args_with_env(
            home.path(),
            &["cloud"],
            &[("NO_PROXY", "127.0.0.1"), ("no_proxy", "127.0.0.1")],
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    eventually("afkd cloud names the raised limit", || {
        cloud().contains("\nDaemon        runs develop, at most 2 runs at once\n")
    });
    fs::write(home.path().join("gate"), "").expect("open the gate");
    drain(daemon);
}
