//! End to end through the real binary: a joined daemon keeps a link to a loopback stand-in for
//! afkd's server and runs the configurations the stand-in assigns it, held in
//! memory only. Each run is under a temp `$HOME` whose credential file names the stand-in.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::{Duration, Instant, SystemTime};

use crate::common::cloudlink::CloudLink;
use crate::common::*;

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
const OWN_DAEMON: &str = r#"import "afkd"; import "svc:interval"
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
const OWN_JOBS: &str = r#"import "afkd"; import "svc:interval"

writer :: service(interval) {
  every    300ms
  work_dir "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo disk >> disk-jobs"
  }
}
"#;

/// A configuration's `daemon.afk`, importing the configuration's own `jobs`: `cloud_ticker` writes
/// `cloud-ticks`, and keeps every run.
const CLOUD_DAEMON: &str = r#"import "afkd"; import "svc:interval"
import "jobs"

// @MARKER@ — the configuration's own config
cloud_ticker :: service(interval) {
  every     300ms
  work_dir  "@HOME@"
  keep_runs Always

  on_run proc(run: afkd.Run) {
    $ sh -c "echo 監視 >> cloud-ticks"
  }
}
"#;

/// The configuration's `jobs` package: its `writer` writes `cloud-jobs`.
const CLOUD_JOBS: &str = r#"import "afkd"; import "svc:interval"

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
const CLOUD_LONG: &str = r#"import "afkd"; import "svc:interval"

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

/// A service a saved change adds, which stays stopped: `autostart false`.
const SPARE: &str = r#"
spare :: service(interval) {
  every     300ms
  autostart false
  work_dir  "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo 予備 >> spare-ticks"
  }
}
"#;

/// A configuration whose `idle` writes `@VERSION@` to `idle-log` on each run, and whose `busy`
/// runs `@BUSY@`, either [`BUSY_HELD`] or [`BUSY_FREE`]. `@EXTRA@` is more of the file.
const CLOUD_CHANGING: &str = r#"import "afkd"; import "std:bool"; import "svc:interval"

// @MARKER@ — each service takes a saved change
idle :: service(interval) {
  every    200ms
  work_dir "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo @VERSION@ >> idle-log"
  }
}

busy :: service(interval) {
  every    200ms
  work_dir "@HOME@"

  on_run proc(run: afkd.Run) {
@BUSY@  }
}
@EXTRA@"#;

/// `busy`'s run before the saved change: it writes `started` to `busy-log`, waits for the file
/// `gate`, then writes what `afkd.is_stopping()` read as it finished, on `v1`.
const BUSY_HELD: &str = r#"    $ sh -c "echo started >> busy-log; while [ ! -f gate ]; do sleep 0.1; done"
    $ sh -c "echo v1 stopping=#{bool.to_str(afkd.is_stopping())} >> busy-log"
"#;

/// `busy`'s run after the saved change: it writes `v2` to `busy-log`.
const BUSY_FREE: &str = r#"    $ sh -c "echo v2 >> busy-log"
"#;

/// Two services on the lane `pair`, two places wide, due together: each run writes its name to
/// `started`, then waits for the file `gate`.
const CLOUD_PAIR: &str = r#"import "afkd"; import "svc:interval"

// @MARKER@ — two at once
pair :: queue { capacity 2 }

first :: service(interval) {
  every    200ms
  queue    pair
  work_dir "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo first >> started; while [ ! -f gate ]; do sleep 0.1; done"
  }
}

second :: service(interval) {
  every    200ms
  queue    pair
  work_dir "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo second >> started; while [ ! -f gate ]; do sleep 0.1; done"
  }
}
"#;

/// The frame of a machine in no configuration.
const NO_CONFIGURATION: &str = r#"{"configurations":{}}"#;

/// The frame of a machine whose organization is not paid for, as the server sends it.
const UNPAID: &str = r#"{"configurations":{},"unpaid":true}"#;

/// The frame of a machine in none of its organization's pools, as the server sends it to a link
/// that named the `unpooled` key.
const UNPOOLED: &str = r#"{"configurations":{},"unpooled":true}"#;

/// Where a configuration's copies run, as a frame says it to one machine: the machine's id, the
/// ids of the configuration's live machines, and the copies its other machines run now.
type Placing<'a> = (&'a str, &'a [&'a str], &'a [&'a str]);

/// The placing of a configuration whose only live machine is `orbit`.
const ALONE: Placing<'static> = ("orbit", &["orbit"], &[]);

/// One configuration of a frame: its name, its placing, and its files, each its path and its
/// text.
type Placed<'a> = (&'a str, Placing<'a>, &'a [(&'a str, &'a str)]);

/// The frame assigning each configuration its files, each with `@HOME@` and `@MARKER@` filled
/// in, to `orbit` as the configuration's only live machine.
fn frame(home: &Path, configurations: &[(&str, &[(&str, &str)])]) -> String {
    let alone: Vec<Placed<'_>> = configurations
        .iter()
        .map(|(name, files)| (*name, ALONE, *files))
        .collect();
    placed_frame(home, &alone)
}

/// The frame assigning each configuration its files, each with `@HOME@` and `@MARKER@` filled
/// in, and its placing: the machine's id, the configuration's live machines and the copies the
/// others run.
fn placed_frame(home: &Path, configurations: &[Placed<'_>]) -> String {
    let configurations: BTreeMap<&str, serde_json::Value> = configurations
        .iter()
        .map(|(name, (machine, machines, elsewhere), files)| {
            let files: BTreeMap<&str, String> = files
                .iter()
                .map(|(path, text)| (*path, fill(home, text)))
                .collect();
            let configuration = serde_json::json!({
                "files": files,
                "machine": machine,
                "machines": machines,
                "elsewhere": elsewhere,
            });
            (*name, configuration)
        })
        .collect();
    serde_json::json!({ "configurations": configurations }).to_string()
}

/// The live machine of `machines` that copy `copy` is placed on: the one whose id gives the
/// highest first 8 bytes, read big-endian, of the SHA-256 of the copy's name, a NUL byte and the
/// id, the greater id on a tie. Worked out here apart from the daemon, which must agree.
fn winner<'a>(copy: &str, machines: &[&'a str]) -> &'a str {
    use sha2::{Digest, Sha256};
    machines
        .iter()
        .map(|&machine| {
            let digest = Sha256::digest([copy.as_bytes(), b"\0", machine.as_bytes()].concat());
            let mut first = [0; 8];
            first.copy_from_slice(&digest[..8]);
            (u64::from_be_bytes(first), machine)
        })
        .max()
        .expect("a live machine")
        .1
}

/// The copies of `copies` that `machine` wins among `machines`, in the order given.
fn won<'a>(copies: &[&'a str], machine: &str, machines: &[&str]) -> Vec<&'a str> {
    copies
        .iter()
        .copied()
        .filter(|copy| winner(copy, machines) == machine)
        .collect()
}

/// `text` with the home and the marker in.
fn fill(home: &Path, text: &str) -> String {
    text.replace("@HOME@", &home.display().to_string())
        .replace("@MARKER@", MARKER)
}

/// The `long` configuration, its build ending with `end`, `extra` after it.
fn long_configuration(home: &Path, end: &str, extra: &str) -> String {
    let daemon = CLOUD_LONG.replace("@END@", end).replace("@EXTRA@", extra);
    frame(home, &[("develop", &[("daemon.afk", &daemon)])])
}

/// The `develop` configuration of [`CLOUD_CHANGING`], its `idle` writing `version`, its `busy`
/// running `busy`, `extra` after them.
fn changing_configuration(home: &Path, version: &str, busy: &str, extra: &str) -> String {
    let daemon = CLOUD_CHANGING
        .replace("@VERSION@", version)
        .replace("@BUSY@", busy)
        .replace("@EXTRA@", extra);
    frame(home, &[("develop", &[("daemon.afk", &daemon)])])
}

/// A home holding the machine's own files.
fn own_home() -> tempfile::TempDir {
    let home = dir_with_config(NEUTRAL);
    let own = |text: &str| text.replace("@HOME@", &home.path().display().to_string());
    fs::write(daemon_afk(home.path()), own(OWN_DAEMON)).expect("write the machine's files");
    let jobs = config_dir(home.path()).join("jobs");
    fs::create_dir_all(&jobs).expect("mk the machine's jobs");
    fs::write(jobs.join("jobs.afk"), own(OWN_JOBS)).expect("write the machine's jobs");
    home
}

/// A home holding the machine's own files, joined to `server` as `orbit`.
fn joined_home(server: &str) -> tempfile::TempDir {
    joined_home_as(server, "orbit")
}

/// A home holding the machine's own files, joined to `server` as the machine named `machine`.
fn joined_home_as(server: &str, machine: &str) -> tempfile::TempDir {
    let home = own_home();
    let file = state_dir(home.path()).join("cloud.json");
    fs::create_dir_all(file.parent().expect("the state dir")).expect("mk the state dir");
    let body = serde_json::json!({
        "server": server,
        "organization": "acme",
        "machine": machine,
        "credential": CREDENTIAL,
    });
    fs::write(&file, body.to_string()).expect("plant the credential file");
    home
}

/// Starts a daemon under `home` and waits for its control socket.
fn start_daemon(home: &Path) -> Daemon {
    start_daemon_with_env(home, &[])
}

/// What the disk holding the runs stands for in a debug build's daemon, `"<free> <total>"` in
/// bytes: room enough, so a test's own disk filling up adds no problem to the machine's report.
const ROOMY_DISK: &str = "100000000000 200000000000";

/// Starts a daemon under `home` with each `(name, value)` of `env` set, its disk roomy unless
/// `env` says otherwise, and waits for its control socket.
fn start_daemon_with_env(home: &Path, env: &[(&str, &str)]) -> Daemon {
    let mut env = env.to_vec();
    env.insert(0, ("AFKD_TEST_DISK_USE", ROOMY_DISK));
    let daemon = spawn_headless_with_env(home, &[], &env);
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
        .map_or_default(|text| text.lines().map(str::to_owned).collect())
}

/// Waits until `holds`, within [`BUDGET`].
fn eventually(what: &str, holds: impl Fn() -> bool) {
    let deadline = Instant::now() + BUDGET;
    while !holds() {
        assert!(Instant::now() < deadline, "never: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Waits until `holds`, within [`BUDGET`], and shows the daemon log under `home` if it never
/// does.
fn eventually_logged(home: &Path, what: &str, holds: impl Fn() -> bool) {
    let deadline = Instant::now() + BUDGET;
    while !holds() {
        assert!(Instant::now() < deadline, "never: {what}\n{}", log(home));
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

/// The service rows `afk status` prints, by name.
fn status_names(home: &Path) -> Vec<String> {
    let out = run_subcommand_args(home, &["status"]);
    names_in(&String::from_utf8_lossy(&out.stdout))
}

/// The names of the service rows in `said`, what `afk status` printed.
fn names_in(said: &str) -> Vec<String> {
    said.lines()
        .skip(1)
        .filter_map(|line| line.split_whitespace().next().map(str::to_owned))
        .collect()
}

#[test]
fn a_machine_put_in_a_configuration_runs_its_config_from_memory_and_writes_none_of_it() {
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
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
        &[(
            "develop",
            &[("daemon.afk", CLOUD_DAEMON), ("jobs/jobs.afk", CLOUD_JOBS)],
        )],
    ));
    eventually("the configuration's ticker runs", || {
        lines(home.path(), "cloud-ticks").len() >= 2
    });
    eventually("the configuration's own jobs runs", || {
        lines(home.path(), "cloud-jobs").len() >= 2
    });
    assert_eq!(lines(home.path(), "cloud-ticks")[0], "監視");
    assert_eq!(lines(home.path(), "cloud-jobs")[0], "ジョブ");
    let out = run_subcommand_args(home.path(), &["status"]);
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    let mut names = names_in(&said);
    names.sort();
    assert_eq!(
        names,
        ["develop/cloud_ticker", "develop/jobs.writer"],
        "afk status said:\n{said}\nlog:\n{}",
        log(home.path())
    );
    // Its runs are kept under the configuration's own root, and listed under its name.
    let ticker_runs = state_dir(home.path()).join("runs/develop/cloud_ticker");
    assert!(ticker_runs.is_dir(), "no {}", ticker_runs.display());
    let runs = run_subcommand_args(home.path(), &["runs"]);
    let runs = String::from_utf8_lossy(&runs.stdout).into_owned();
    assert!(
        runs.lines()
            .any(|line| line.split_whitespace().next() == Some("develop/cloud_ticker")),
        "{runs}"
    );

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
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let home = joined_home(server.base_url());
    server.set(&long_configuration(home.path(), "finished", ""));
    let daemon = start_daemon(home.path());
    eventually("the build starts", || {
        lines(home.path(), "long-log") == ["started"]
    });

    // The saved change edits the running service and adds one that starts with the daemon, and
    // runs beside the build.
    server.set(&long_configuration(home.path(), "finished-v2", ADDED));
    eventually("the added service runs", || {
        !lines(home.path(), "added-ticks").is_empty()
    });
    let waits = "Service `develop/long` config changed; restarts on it once its run finishes";
    assert!(log(home.path()).contains(waits), "{}", log(home.path()));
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

/// A saved change reaches each service of a joined machine as soon as its run in flight ends:
/// `idle`, between runs, runs its next run on the new recipe, and `busy`, its run held at a
/// gate, finishes that run on the old recipe, its stop token untouched, and runs its next on
/// the new one. Of the two services the change adds, `added` starts with it and `spare`,
/// `autostart false`, stays stopped.
#[test]
fn a_saved_change_restarts_each_changed_service_once_its_run_ends_and_starts_what_it_adds() {
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let home = joined_home(server.base_url());
    server.set(&changing_configuration(home.path(), "v1", BUSY_HELD, ""));
    let daemon = start_daemon(home.path());
    eventually_logged(home.path(), "the busy run holds and idle runs", || {
        lines(home.path(), "busy-log") == ["started"]
            && lines(home.path(), "idle-log").last().map(String::as_str) == Some("v1")
    });

    let saved = changing_configuration(home.path(), "v2", BUSY_FREE, &format!("{ADDED}{SPARE}"));
    server.set(&saved);
    eventually_logged(home.path(), "idle runs on the saved config", || {
        lines(home.path(), "idle-log").last().map(String::as_str) == Some("v2")
    });
    eventually_logged(home.path(), "the added service runs", || {
        !lines(home.path(), "added-ticks").is_empty()
    });
    let waits = "Service `develop/busy` config changed; restarts on it once its run finishes";
    assert!(log(home.path()).contains(waits), "{}", log(home.path()));
    assert_eq!(
        lines(home.path(), "busy-log"),
        ["started"],
        "the held run was cut"
    );

    // Released, the held run ends on its old recipe, unstopped, and the next is on the new one.
    fs::write(home.path().join("gate"), "").expect("open the gate");
    eventually_logged(home.path(), "busy runs on the saved config", || {
        lines(home.path(), "busy-log").last().map(String::as_str) == Some("v2")
    });
    let busy = lines(home.path(), "busy-log");
    assert_eq!(busy[..2], ["started", "v1 stopping=false"], "{busy:?}");
    assert!(busy[2..].iter().all(|line| line == "v2"), "{busy:?}");

    // The add with `autostart false` never ran, and reads stopped: `idle` runs five more times
    // meanwhile, a service of the same cadence the reload did start.
    let seen = lines(home.path(), "idle-log").len();
    eventually_logged(home.path(), "idle runs five more times", || {
        lines(home.path(), "idle-log").len() >= seen + 5
    });
    assert_eq!(
        lines(home.path(), "spare-ticks"),
        Vec::<String>::new(),
        "an `autostart false` add ran"
    );
    let out = run_subcommand_args(home.path(), &["status"]);
    let status = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        status.lines().any(|line| {
            let mut words = line.split_whitespace();
            words.next() == Some("develop/spare") && words.next() == Some("stopped")
        }),
        "{status}"
    );
    drain(daemon);
}

#[test]
fn taking_the_machine_out_lets_its_run_finish_and_drops_the_config() {
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let home = joined_home(server.base_url());
    server.set(&long_configuration(home.path(), "finished", ""));
    let daemon = start_daemon(home.path());
    eventually("the build starts", || {
        lines(home.path(), "long-log") == ["started"]
    });

    server.set(NO_CONFIGURATION);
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
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let home = joined_home(server.base_url());
    let long = long_configuration(home.path(), "finished", "");
    server.set(&long);
    let daemon = start_daemon(home.path());
    eventually("the build starts", || {
        lines(home.path(), "long-log") == ["started"]
    });

    // Taken out mid-build, then put back before the build ends.
    server.set(NO_CONFIGURATION);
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
    assert_eq!(status_names(home.path()), ["develop/long"]);
    drain(daemon);
}

#[test]
fn an_unpaid_organization_lets_its_run_finish_then_runs_nothing_until_it_is_paid() {
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let home = joined_home(server.base_url());
    let long = long_configuration(home.path(), "finished", "");
    server.set(&long);
    let daemon = start_daemon(home.path());
    eventually("the build starts", || {
        lines(home.path(), "long-log") == ["started"]
    });

    server.set(UNPAID);
    eventually_logged(home.path(), "the daemon hears it is not paid for", || {
        log(home.path())
            .contains("cloud: acme is not paid for; this machine runs nothing until it is")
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
        "a run started while the organization was not paid for"
    );
    let rows = cloud_rows(home.path());
    assert!(
        rows.contains(
            "\nDaemon        acme is not paid for: it runs nothing until an owner pays for it\n"
        ),
        "{rows}"
    );
    assert_eq!(cloud_block(home.path())["unpaid"], true);
    assert_eq!(
        cloud_block(home.path())["configurations"],
        serde_json::json!([])
    );

    // Paid again: the same configuration is sent, and its next run starts.
    server.set(&long);
    eventually_logged(home.path(), "the next run starts", || {
        lines(home.path(), "long-log").starts_with(&[
            "started".to_owned(),
            "finished".to_owned(),
            "started".to_owned(),
        ])
    });
    assert!(
        log(home.path()).contains("cloud: acme is paid for again"),
        "{}",
        log(home.path())
    );
    eventually_logged(home.path(), "afk cloud names the configuration", || {
        cloud_rows(home.path()).contains("\nDaemon        runs develop  1 machine live\n")
    });
    assert_eq!(cloud_block(home.path())["unpaid"], false);
    drain(daemon);
}

#[test]
fn a_machine_in_no_pool_says_so_once_runs_its_pool_once_added_and_says_so_again_once_taken_out() {
    let server = CloudLink::start(CREDENTIAL, UNPOOLED);
    let home = joined_home(server.base_url());
    let said = format!(
        "cloud: orbit is in no pool of acme; it runs nothing until it is added to one on {}",
        server.base_url()
    );
    let said_times = || log(home.path()).matches(&said).count();
    let daemon = start_daemon(home.path());
    let started = daemon.id();
    eventually_logged(home.path(), "the daemon says it is in no pool", || {
        said_times() == 1
    });
    let row = format!(
        "\nDaemon        orbit is in no pool of acme: it runs nothing until it is added to one on {}\n",
        server.base_url()
    );
    eventually_logged(home.path(), "afk cloud says it is in no pool", || {
        cloud_rows(home.path()).contains(&row) && cloud_block(home.path())["unpooled"] == true
    });

    // The link drops and reopens with the same frame: no new line.
    let upgrades = server.upgrades();
    server.drop_links();
    eventually_logged(home.path(), "the link opens again", || {
        server.upgrades() > upgrades
    });
    std::thread::sleep(QUIET);
    assert_eq!(said_times(), 1, "{}", log(home.path()));

    // Added to a pool: its configuration runs, with no restart and no new line.
    server.set(&frame(
        home.path(),
        &[(
            "develop",
            &[("daemon.afk", CLOUD_DAEMON), ("jobs/jobs.afk", CLOUD_JOBS)],
        )],
    ));
    eventually("the pool's configuration runs", || {
        !lines(home.path(), "cloud-ticks").is_empty()
    });
    assert_eq!(said_times(), 1, "{}", log(home.path()));
    eventually_logged(home.path(), "afk cloud names the configuration", || {
        cloud_rows(home.path()).contains("\nDaemon        runs develop  1 machine live\n")
    });
    eventually_logged(home.path(), "the machine is pooled", || {
        cloud_block(home.path())["unpooled"] == false
    });
    assert_eq!(daemon.id(), started, "the daemon restarted");

    // Taken out of its last pool: it stops, and says so again.
    server.set(UNPOOLED);
    eventually_logged(
        home.path(),
        "the daemon says it is in no pool again",
        || said_times() == 2,
    );
    eventually("the service is gone", || {
        status_names(home.path()).is_empty()
    });
    eventually_logged(home.path(), "status says it is in no pool", || {
        cloud_block(home.path())["unpooled"] == true
    });
    drain(daemon);
}

#[test]
fn a_dropped_link_is_opened_again_and_the_config_fetched_anew() {
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let home = joined_home(server.base_url());
    server.set(&frame(
        home.path(),
        &[(
            "develop",
            &[("daemon.afk", CLOUD_DAEMON), ("jobs/jobs.afk", CLOUD_JOBS)],
        )],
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
        &[(
            "develop",
            &[("daemon.afk", &changed), ("jobs/jobs.afk", CLOUD_JOBS)],
        )],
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
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let home = joined_home(server.base_url());
    server.set(&frame(
        home.path(),
        &[(
            "develop",
            &[("daemon.afk", CLOUD_DAEMON), ("jobs/jobs.afk", CLOUD_JOBS)],
        )],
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
fn a_machine_runs_both_services_due_together_on_lanes_that_allow_both() {
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let home = joined_home(server.base_url());
    server.set(&frame(
        home.path(),
        &[("develop", &[("daemon.afk", CLOUD_PAIR)])],
    ));
    let daemon = start_daemon(home.path());

    // Two services due together on a lane of two: nothing above the lane holds either, so both
    // run at once.
    eventually("both runs start", || {
        let mut started = lines(home.path(), "started");
        started.sort();
        started == ["first", "second"]
    });

    // `afk cloud` says what the daemon runs. The stand-in has no route for the identity request
    // and answers it `[]`, which names no machine, so the rows are the ones a server that cannot be
    // asked leaves.
    let cloud = || {
        let out = run_subcommand_args_with_env(
            home.path(),
            &["cloud"],
            &[("NO_PROXY", "127.0.0.1"), ("no_proxy", "127.0.0.1")],
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    eventually("afk cloud names what the daemon runs", || {
        cloud().contains("\nDaemon        runs develop  1 machine live\n")
    });
    fs::write(home.path().join("gate"), "").expect("open the gate");
    drain(daemon);
}

// --- what a joined machine tells its server of its runs ---

/// A configuration whose `holder`, run by hand, holds the lane `heavy` until the file `gate` is
/// there, and whose `triage`, an `@local/inbox` poller on the same lane, beats every second and
/// works on each issue dropped in `inbox`: its run deletes the issue's file and writes its name to
/// `triaged`.
const CLOUD_TRIAGE: &str = r#"import "afkd"; import "svc:interval"
import "@local/inbox"

// @MARKER@ — 仕分け, one lane for the holder and the poller
heavy :: queue

holder :: service(interval) {
  every    1h
  queue    heavy
  work_dir "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "while [ ! -f gate ]; do sleep 0.1; done"
  }
}

triage :: service(inbox) {
  dir      "@HOME@/inbox"
  every    1s
  queue    heavy
  work_dir "@HOME@"

  on_run proc(run: afkd.Run, item: inbox.Item) {
    $ sh -c "rm -f inbox/ENG-1718.md; echo 仕分け ENG-1718 >> triaged"
  }
}
"#;

/// The line the lines frame `frame` holds for `develop`'s instance `instance`, `null` for none.
fn line_of(frame: &serde_json::Value, instance: &str) -> serde_json::Value {
    frame["instances"]["develop"][instance].clone()
}

/// Waits until `holds`, within [`BUDGET`], and shows `afk status`, the daemon log under `home`
/// and every frame the machine sent `server` if it never does.
fn eventually_sent(home: &Path, server: &CloudLink, what: &str, holds: impl Fn() -> bool) {
    let deadline = Instant::now() + BUDGET;
    while !holds() {
        assert!(
            Instant::now() < deadline,
            "never: {what}\n{}\n{}\n{:#?}",
            String::from_utf8_lossy(&run_subcommand_args(home, &["status"]).stdout),
            log(home),
            server.frames()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_runs_queue_wait_start_and_end_each_send_its_line_and_its_trace_follows() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let began = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .expect("after the epoch")
        .as_millis();
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let home = joined_home(server.base_url());
    plant_poller_plugin(home.path(), Duration::from_millis(100));
    fs::create_dir_all(home.path().join("inbox")).expect("mk the inbox");
    server.set(&frame(
        home.path(),
        &[("develop", &[("daemon.afk", CLOUD_TRIAGE)])],
    ));
    let daemon = start_daemon(home.path());
    eventually_sent(
        home.path(),
        &server,
        "a lines frame names the holder",
        || {
            server
                .lines()
                .iter()
                .any(|frame| line_of(frame, "holder")["state"] == "idle")
        },
    );
    let run = run_subcommand_args(home.path(), &["run", "develop/holder"]);
    assert_eq!(
        run.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );

    // With the holder on the lane, the poller's beat waits for it: the line says so.
    eventually_sent(
        home.path(),
        &server,
        "a lines frame names triage waiting for heavy",
        || {
            server.lines().iter().any(|frame| {
                line_of(frame, "triage")["state"] == "waiting"
                    && line_of(frame, "triage")["queue"] == "heavy"
            })
        },
    );
    let held = server.lines();
    let last = held.last().expect("a lines frame");
    assert_eq!(line_of(last, "holder")["state"], "running", "{last}");

    // An issue arrives and the holder lets go: the poller claims it, runs it and ends.
    fs::write(
        home.path().join("inbox").join("ENG-1718.md"),
        "# A machine's runs go over its link\n仕分け\n",
    )
    .expect("drop the issue");
    fs::write(home.path().join("gate"), "").expect("open the gate");
    eventually_sent(home.path(), &server, "triage ran ENG-1718", || {
        lines(home.path(), "triaged") == ["仕分け ENG-1718"]
    });
    eventually_sent(
        home.path(),
        &server,
        "a lines frame names triage idle after its run",
        || {
            let frames = server.lines();
            let ran = frames
                .iter()
                .position(|frame| line_of(frame, "triage")["state"] == "running");
            ran.is_some_and(|ran| {
                frames[ran..]
                    .iter()
                    .any(|frame| line_of(frame, "triage")["state"] == "idle")
            })
        },
    );
    drain(daemon);

    // Its wait, its start on the issue and its end each went as a line, in that order, and its
    // run's trace between the start and the end. Every frame names `develop`'s two alone.
    let frames: Vec<serde_json::Value> = server
        .frames()
        .iter()
        .map(|text| serde_json::from_str(text).expect("a frame is JSON"))
        .collect();
    let at = |what: &str, holds: &dyn Fn(&serde_json::Value) -> bool| {
        frames
            .iter()
            .position(holds)
            .unwrap_or_else(|| panic!("no frame {what} in {frames:#?}"))
    };
    let waited = at("names triage waiting", &|frame| {
        line_of(frame, "triage")["state"] == "waiting"
    });
    let started = at("names triage running", &|frame| {
        line_of(frame, "triage")["state"] == "running"
    });
    let line = line_of(&frames[started], "triage");
    assert_eq!(
        line["issue"],
        serde_json::json!({ "id": "ENG-1718" }),
        "{line}"
    );
    let since = u128::from(line["since_ms"].as_u64().expect("a since"));
    assert!(
        since >= began,
        "the run started at {since}, before the test at {began}"
    );
    let ended = started
        + frames[started..]
            .iter()
            .position(|frame| line_of(frame, "triage")["state"] == "idle")
            .expect("an idle line after the run");
    assert!(waited < started, "the wait came before the start");
    let traced: Vec<&serde_json::Value> = frames[started..ended]
        .iter()
        .filter_map(|frame| frame.get("trace"))
        .collect();
    assert!(
        traced.iter().any(|trace| trace["event"]["op"] == "opened"
            && trace["event"]["node"]["kind"] == "cmd"
            && trace["event"]["node"]["label"]
                .as_str()
                .is_some_and(|label| label.contains("仕分け ENG-1718")))
            && traced.iter().any(|trace| trace["event"]["op"] == "closed"),
        "the run's `$` line opened and closed between its start and its end: {traced:#?}"
    );
    assert!(
        traced
            .iter()
            .all(|trace| trace["configuration"] == "develop" && trace["instance"] == "triage"),
        "{traced:#?}"
    );
    for frame in server.lines() {
        let configurations: Vec<&String> = frame["instances"]
            .as_object()
            .expect("an object")
            .keys()
            .collect();
        assert!(
            configurations.is_empty() || configurations == ["develop"],
            "{frame}"
        );
        if let Some(instances) = frame["instances"]["develop"].as_object() {
            let names: Vec<&String> = instances.keys().collect();
            assert_eq!(names, ["holder", "triage"], "{frame}");
        }
    }
    assert_eq!(files_holding(home.path(), MARKER), Vec::<PathBuf>::new());
}

/// A configuration whose `broken`, run by hand, fails until the file `cloud-fixed` is there.
const CLOUD_BROKEN: &str = r#"import "afkd"; import "svc:interval"

// @MARKER@ — 失败 until cloud-fixed is there
broken :: service(interval) {
  every    1h
  work_dir "@HOME@"

  on_run proc(run: afkd.Run) {
    $ test -e cloud-fixed
  }
}
"#;

/// The time now, in epoch ms.
fn now_ms() -> u64 {
    let since = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .expect("after the epoch");
    u64::try_from(since.as_millis()).expect("epoch ms fit a u64")
}

#[test]
fn a_failing_services_line_tells_its_failures_and_next_try_until_a_run_ends_ok() {
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let home = joined_home(server.base_url());
    server.set(&frame(
        home.path(),
        &[("develop", &[("daemon.afk", CLOUD_BROKEN)])],
    ));
    let daemon = start_daemon(home.path());
    eventually_sent(
        home.path(),
        &server,
        "a lines frame names broken idle",
        || {
            server
                .lines()
                .iter()
                .any(|frame| line_of(frame, "broken")["state"] == "idle")
        },
    );
    let run_by_hand = || {
        let run = run_subcommand_args(home.path(), &["run", "develop/broken"]);
        assert_eq!(
            run.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
    };
    let failed = |count: u64| {
        server.lines().into_iter().find(|frame| {
            let line = line_of(frame, "broken");
            line["state"] == "idle" && line["failures"] == count && line["next_ms"].is_u64()
        })
    };

    // Its first run fails: the line idles with one failure and the hour its trigger waits.
    let began = now_ms();
    run_by_hand();
    eventually_sent(
        home.path(),
        &server,
        "a lines frame names broken idle with one failure and its next try",
        || failed(1).is_some(),
    );
    let seen = now_ms();
    let line = line_of(&failed(1).expect("the frame just seen"), "broken");
    let next = line["next_ms"].as_u64().expect("a next try");
    let hour = 3_600_000;
    assert!(
        (began + hour - 1000..=seen + hour + 1000).contains(&next),
        "the next try {next} is an hour after the run, between {began} and {seen}: {line}"
    );

    // Its second run fails too, then one ends ok with the file there.
    run_by_hand();
    eventually_sent(
        home.path(),
        &server,
        "a lines frame names broken idle with two failures",
        || failed(2).is_some(),
    );
    fs::write(home.path().join("cloud-fixed"), "").expect("fix the service");
    run_by_hand();
    eventually_sent(
        home.path(),
        &server,
        "the last lines frame names broken idle without failures after a third run",
        || {
            let frames = server.lines();
            let runs = frames
                .iter()
                .filter(|frame| line_of(frame, "broken")["state"] == "running")
                .count();
            let last = frames.last().map(|frame| line_of(frame, "broken"));
            runs >= 3
                && last.is_some_and(|last| {
                    last["state"] == "idle"
                        && last.get("failures").is_none()
                        && last.get("next_ms").is_none()
                })
        },
    );
    drain(daemon);

    // A running retry carries neither field, however many failed before it.
    for frame in server.lines() {
        let line = line_of(&frame, "broken");
        if line["state"] == "running" {
            assert!(
                line.get("failures").is_none() && line.get("next_ms").is_none(),
                "{line}"
            );
        }
    }
    assert_eq!(files_holding(home.path(), MARKER), Vec::<PathBuf>::new());
}

/// A configuration whose `stepper` builds in the proc `build_step`, whose `$` line writes
/// `stepping` and waits for the file `gate`.
const CLOUD_STEPS: &str = r#"import "afkd"; import "svc:interval"

// @MARKER@ — 段階
build_step :: proc() {
  $ sh -c "echo 段階 >> stepping; while [ ! -f gate ]; do sleep 0.1; done"
}

stepper :: service(interval) {
  every    200ms
  work_dir "@HOME@"

  on_run proc(run: afkd.Run) {
    build_step()
  }
}
"#;

/// The trace event of `frame`, a frame a machine sent, when it is a trace frame of `develop`'s
/// `stepper`.
fn stepper_event(frame: &serde_json::Value) -> Option<&serde_json::Value> {
    let trace = frame.get("trace")?;
    (trace["configuration"] == "develop" && trace["instance"] == "stepper")
        .then_some(&trace["event"])
}

#[test]
fn a_link_opened_again_mid_run_is_sent_the_steps_still_open_right_after_the_lines() {
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let home = joined_home(server.base_url());
    server.set(&frame(
        home.path(),
        &[("develop", &[("daemon.afk", CLOUD_STEPS)])],
    ));
    let daemon = start_daemon(home.path());
    let parsed = || -> Vec<serde_json::Value> {
        server
            .frames()
            .iter()
            .map(|text| serde_json::from_str(text).expect("a frame is JSON"))
            .collect()
    };
    let opens_the_line = |frame: &serde_json::Value| {
        stepper_event(frame)
            .is_some_and(|event| event["op"] == "opened" && event["node"]["kind"] == "cmd")
    };
    eventually_sent(home.path(), &server, "the `$` line's step is sent", || {
        parsed().iter().any(opens_the_line)
    });

    // The link drops with the run holding its proc and its `$` line open, and opens again.
    let before = server.frames().len();
    let upgrades = server.upgrades();
    server.drop_links();
    eventually_sent(
        home.path(),
        &server,
        "the new link is sent the `$` line's step again",
        || server.upgrades() > upgrades && parsed()[before..].iter().any(opens_the_line),
    );
    let again = parsed().split_off(before);
    let lines = again
        .iter()
        .position(|frame| frame.get("instances").is_some())
        .unwrap_or_else(|| panic!("no lines frame after the open: {again:#?}"));
    assert_eq!(
        again[lines]["instances"]["develop"]["stepper"]["state"], "running",
        "{again:#?}"
    );
    let steps: Vec<&serde_json::Value> =
        again[lines + 1..].iter().map_while(stepper_event).collect();
    let proc = steps
        .iter()
        .find(|event| {
            event["node"]["kind"] == "workflow"
                && event["node"]["label"]
                    .as_str()
                    .is_some_and(|label| label == "build_step()")
        })
        .unwrap_or_else(|| panic!("the proc's step is caught up: {again:#?}"));
    let line = steps
        .iter()
        .find(|event| event["node"]["kind"] == "cmd")
        .unwrap_or_else(|| panic!("the `$` line's step is caught up: {again:#?}"));
    assert!(
        steps.iter().all(|event| event["op"] == "opened"),
        "the catch-up opens steps alone: {steps:#?}"
    );
    assert_eq!(
        line["node"]["parent"], proc["node"]["id"],
        "the `$` line is caught up under its proc"
    );
    assert!(
        line["node"]["label"]
            .as_str()
            .is_some_and(|label| label.contains("echo 段階 >> stepping")),
        "{line}"
    );

    // The gate opens: the run ends, its `$` line and its proc closing over the new link.
    fs::write(home.path().join("gate"), "").expect("open the gate");
    eventually_sent(home.path(), &server, "the run's steps close", || {
        parsed()[before..].iter().any(|frame| {
            stepper_event(frame)
                .is_some_and(|event| event["op"] == "closed" && event["id"] == line["node"]["id"])
        })
    });
    drain(daemon);
    assert_eq!(files_holding(home.path(), MARKER), Vec::<PathBuf>::new());
}

// --- a joined machine runs several configurations side by side ---

/// A configuration's `daemon.afk` as `@NAME@`: its `builder`, on its own lane `heavy` of one and
/// in the working dir its configuration gives it, writes `@NAME@/builder` to `started` and its
/// working dir to `@NAME@-pwd`, then waits for the file `gate`. `@EXTRA@` is more of the file.
const CLOUD_LANED: &str = r#"import "afkd"; import "svc:interval"

// @MARKER@ — 重い, the lane @NAME@'s builds take turns on
heavy :: queue { capacity 1 }

builder :: service(interval) {
  every     200ms
  queue     heavy
  keep_runs Always

  on_run proc(run: afkd.Run) {
    $ sh -c "echo @NAME@/builder >> @HOME@/started; pwd >> @HOME@/@NAME@-pwd; while [ ! -f @HOME@/gate ]; do sleep 0.1; done"
  }
}
@EXTRA@"#;

/// A `tester` on the same lane as [`CLOUD_LANED`]'s `builder`, writing `@NAME@/tester`.
const LANED_TESTER: &str = r#"
// 試験 — takes turns with the builder
tester :: service(interval) {
  every 200ms
  queue heavy

  on_run proc(run: afkd.Run) {
    $ sh -c "echo @NAME@/tester >> @HOME@/started; while [ ! -f @HOME@/gate ]; do sleep 0.1; done"
  }
}
"#;

/// [`CLOUD_LANED`] as `name`, `extra` after it.
fn laned(name: &str, extra: &str) -> String {
    CLOUD_LANED
        .replace("@EXTRA@", extra)
        .replace("@NAME@", name)
}

/// The lanes `afk queue` lists under `home`, each its name and capacity.
fn lanes(home: &Path) -> Vec<(String, String)> {
    let out = run_subcommand_args(home, &["queue"]);
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(
            |line| match line.split_whitespace().collect::<Vec<_>>()[..] {
                [name, "capacity", capacity] => Some((name.to_owned(), capacity.to_owned())),
                _ => None,
            },
        )
        .collect()
}

/// The row `afk status` prints under `home` for the service `name`, empty for none.
fn status_row(home: &Path, name: &str) -> String {
    let out = run_subcommand_args(home, &["status"]);
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find(|line| line.split_whitespace().next() == Some(name))
        .unwrap_or_default()
        .to_owned()
}

/// The `name` lines of `started` under `home`.
fn runs_of(home: &Path, name: &str) -> usize {
    lines(home, "started")
        .iter()
        .filter(|line| *line == name)
        .count()
}

#[test]
fn two_configurations_in_one_frame_run_apart_each_on_its_own_lanes() {
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let home = joined_home(server.base_url());
    let develop = laned("develop", "");
    let ops = laned("ops", "");
    server.set(&frame(
        home.path(),
        &[
            ("develop", &[("daemon.afk", &develop)]),
            ("ops", &[("daemon.afk", &ops)]),
        ],
    ));
    let daemon = start_daemon(home.path());

    // Both declare `builder` on `heavy`, and both run at once, each under its own name on its own
    // lane: nothing holds one configuration's runs against the other's.
    eventually_logged(home.path(), "both builders run", || {
        let mut started = lines(home.path(), "started");
        started.sort();
        started == ["develop/builder", "ops/builder"]
    });
    let mut names = status_names(home.path());
    names.sort();
    assert_eq!(names, ["develop/builder", "ops/builder"]);
    assert_eq!(
        lanes(home.path()),
        [
            ("develop/heavy".to_owned(), "1".to_owned()),
            ("ops/heavy".to_owned(), "1".to_owned())
        ]
    );

    // A frame adding `develop`'s `tester` on its `heavy`: it waits on `develop/heavy` while
    // develop's builder runs there, and ops's builder runs on.
    let tester = laned("develop", LANED_TESTER);
    server.set(&frame(
        home.path(),
        &[
            ("develop", &[("daemon.afk", &tester)]),
            ("ops", &[("daemon.afk", &ops)]),
        ],
    ));
    eventually_logged(home.path(), "the tester waits on develop's lane", || {
        status_row(home.path(), "develop/tester").contains("queued")
    });
    let row = status_row(home.path(), "develop/tester");
    assert!(row.contains("develop/heavy"), "{row}");
    assert!(
        log(home.path()).contains("service develop/tester: queued (develop/heavy)"),
        "{}",
        log(home.path())
    );
    let started = lines(home.path(), "started");
    assert_eq!(
        started.len(),
        2,
        "develop's two ran at once on a lane of one: {started:?}"
    );

    // `afk stop ops/builder` stops ops's alone: once the gate opens, develop's go on, and ops's
    // runs no more.
    let stop = run_subcommand_args(home.path(), &["stop", "ops/builder"]);
    assert_eq!(
        stop.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&stop.stderr)
    );
    fs::write(home.path().join("gate"), "").expect("open the gate");
    eventually_logged(home.path(), "develop runs on", || {
        runs_of(home.path(), "develop/tester") >= 1 && runs_of(home.path(), "develop/builder") >= 2
    });
    std::thread::sleep(QUIET);
    assert_eq!(
        runs_of(home.path(), "ops/builder"),
        1,
        "ops's builder ran after its stop"
    );

    // Each configuration's runs are kept under its own root, and its builder worked in that
    // root's working dir; neither root holds the other's.
    let runs = state_dir(home.path()).join("runs");
    for (name, other) in [("develop", "ops"), ("ops", "develop")] {
        let kept = runs.join(name).join("builder");
        let held = fs::read_dir(&kept).map_or(0, Iterator::count);
        assert!(
            held >= 1,
            "no run of {name}'s builder in {}",
            kept.display()
        );
        let work = fs::canonicalize(runs.join(name).join(".work")).expect("the working dir");
        let pwd = lines(home.path(), &format!("{name}-pwd"));
        assert!(
            !pwd.is_empty() && pwd.iter().all(|dir| Path::new(dir) == work),
            "{name} worked in {pwd:?}, not {}",
            work.display()
        );
        assert_eq!(
            files_holding(&runs.join(name), &format!("{other}/")),
            Vec::<PathBuf>::new(),
            "{name}'s root holds {other}'s"
        );
        assert!(!runs.join(name).join(other).exists());
    }
    let listed = run_subcommand_args(home.path(), &["runs"]);
    let listed = String::from_utf8_lossy(&listed.stdout).into_owned();
    for name in ["develop/builder", "ops/builder"] {
        assert!(
            listed
                .lines()
                .any(|line| line.split_whitespace().next() == Some(name)),
            "no {name} row in\n{listed}"
        );
    }

    drain(daemon);
    assert_eq!(
        files_holding(home.path(), MARKER),
        Vec::<PathBuf>::new(),
        "a configuration file reached the disk"
    );
}

// --- each configuration's plugin settings and companions are its own ---

/// `@acme/kanban`, a provider with one action, `note`, and a required `token` in its `[config]`.
const KANBAN_MANIFEST: &str = r#"name = "@acme/kanban"
version = "0.1.0"
proto = 2
shape = "provider"
source = "https://example.com/afkd-kanban"
exec = "afkd-kanban"

[[action]]
name = "note"

  [[action.param]]
  name = "text"
  type = "str"
  required = true

[config]

[[config.setting]]
name = "token"
type = "str"
required = true
"#;

/// `@acme/webui`, a companion with a required `title` in its `[config]`.
const WEBUI_MANIFEST: &str = r#"name = "@acme/webui"
version = "0.2.0"
proto = 2
shape = "companion"
source = "https://example.com/afkd-webui"
exec = "bin/webui"

[config]

[[config.setting]]
name = "title"
type = "str"
required = true
"#;

/// A configuration's `daemon.afk`: its `poster` notes the configuration's name on the board.
const CLOUD_POSTER: &str = r#"import "afkd"; import "svc:interval"
import "@acme/kanban"

// @MARKER@ — @NAME@
poster :: service(interval) {
  every 200ms

  on_run proc(run: afkd.Run) {
    _ = kanban.note("@NAME@")
  }
}
"#;

/// The token a configuration's `plugins/@acme/kanban.afk` sets: quotes and wide glyphs.
fn token_of(name: &str) -> String {
    format!("{name} — トークン \"q\"")
}

/// The title a configuration's `plugins/@acme/webui.afk` sets.
fn title_of(name: &str) -> String {
    format!("{name} — 監視 ✓")
}

/// A settings file setting `key` to `value`, under a comment carrying the marker.
fn settings_file(key: &str, value: &str) -> String {
    let value = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!("// @MARKER@ — 設定\n{key} \"{value}\"\n")
}

/// The decoded JSON lines of `name` under `home`.
fn json_lines(home: &Path, name: &str) -> Vec<serde_json::Value> {
    lines(home, name)
        .iter()
        .map(|line| serde_json::from_str(line).expect("each line is JSON"))
        .collect()
}

/// Installs `@acme/kanban` under `home`: its child for each call logs the request it is sent to
/// `calls.jsonl`. The machine's own settings file sets a token no configuration it runs is sent.
fn kanban_provider(home: &Path) {
    let dir = home.display().to_string();
    let plugins = plugins_root(home);
    let kanban = plugins.join("@acme/kanban");
    fs::create_dir_all(&kanban).expect("mk the provider's dir");
    fs::write(kanban.join("afkd-plugin.toml"), KANBAN_MANIFEST).expect("the provider's manifest");
    write_executable(
        &kanban.join("afkd-kanban"),
        format!(
            "#!/bin/sh\nIFS= read -r request\nprintf '%s\\n' \"$request\" >> '{dir}/calls.jsonl'\n\
             printf '%s\\n' '{{\"ok\":true}}'\n"
        ),
    );
    fs::write(
        plugins.join("@acme/kanban.afk"),
        "token \"machine — 機械\"\n",
    )
    .expect("the machine's kanban file");
}

#[test]
fn two_configurations_setting_one_plugin_each_send_their_own_call_and_companion_settings() {
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let home = joined_home(server.base_url());
    let dir = home.path().display().to_string();
    let plugins = plugins_root(home.path());

    // The provider's child for each call logs the request it is sent; the companion logs its
    // `hello` beside its pid, answers, and waits for stdin to close.
    kanban_provider(home.path());
    let webui = plugins.join("@acme/webui");
    fs::create_dir_all(webui.join("bin")).expect("mk the companion's dir");
    fs::write(webui.join("afkd-plugin.toml"), WEBUI_MANIFEST).expect("the companion's manifest");
    write_executable(
        &webui.join("bin/webui"),
        format!(
            "#!/bin/sh\nIFS= read -r hello\n\
             printf '{{\"pid\":%s,\"hello\":%s}}\\n' \"$$\" \"$hello\" >> '{dir}/hellos.jsonl'\n\
             printf '%s\\n' '{{\"ok\":true,\"proto\":2}}'\nwhile IFS= read -r rest; do :; done\n"
        ),
    );
    // The machine's own settings file, which no configuration it runs is sent.
    fs::write(
        plugins.join("@acme/webui.afk"),
        "title \"machine — 機械\"\n",
    )
    .expect("the machine's webui file");

    let files = |name: &str| {
        [
            ("daemon.afk", CLOUD_POSTER.replace("@NAME@", name)),
            (
                "plugins/@acme/kanban.afk",
                settings_file("token", &token_of(name)),
            ),
            (
                "plugins/@acme/webui.afk",
                settings_file("title", &title_of(name)),
            ),
        ]
    };
    let (develop, ops) = (files("develop"), files("ops"));
    let develop = develop
        .each_ref()
        .map(|(path, text)| (*path, text.as_str()));
    let ops = ops.each_ref().map(|(path, text)| (*path, text.as_str()));
    server.set(&frame(home.path(), &[("develop", &develop), ("ops", &ops)]));
    let daemon = start_daemon(home.path());

    // Each configuration's poster calls the one provider, and each call is sent the settings of
    // the configuration the calling service is declared under, never the other's or the
    // machine's.
    eventually_logged(home.path(), "both posters' calls", || {
        let calls = json_lines(home.path(), "calls.jsonl");
        ["develop", "ops"]
            .iter()
            .all(|name| calls.iter().any(|call| call["args"]["text"] == *name))
    });
    for call in json_lines(home.path(), "calls.jsonl") {
        let name = call["args"]["text"].as_str().expect("a text").to_owned();
        assert_eq!(
            call["settings"],
            serde_json::json!({ "token": token_of(&name) }),
            "{call}"
        );
    }

    // Each configuration runs a companion of its own, named under it in the daemon log and
    // told the bare install name and its own configuration's title.
    eventually_logged(home.path(), "both companions greeted", || {
        json_lines(home.path(), "hellos.jsonl").len() == 2
    });
    let hellos = json_lines(home.path(), "hellos.jsonl");
    let logged = log(home.path());
    for name in ["develop", "ops"] {
        let started = format!("companion {name}/@acme/webui: started (pid=");
        let pid: u64 = logged
            .lines()
            .find_map(|line| line.split_once(&started))
            .and_then(|(_, rest)| rest.split(')').next())
            .and_then(|pid| pid.parse().ok())
            .unwrap_or_else(|| panic!("no `{started}` line in\n{logged}"));
        let hello = hellos
            .iter()
            .find(|hello| hello["pid"] == pid)
            .unwrap_or_else(|| panic!("pid {pid} sent no hello: {hellos:?}"));
        assert_eq!(hello["hello"]["name"], "@acme/webui", "{hello}");
        assert_eq!(
            hello["hello"]["settings"],
            serde_json::json!({ "title": title_of(name) }),
            "{hello}"
        );
    }

    drain(daemon);
    assert_eq!(
        files_holding(home.path(), MARKER),
        Vec::<PathBuf>::new(),
        "a configuration file reached the disk"
    );
}

// --- a machine in several configurations reloads and drops each one alone ---

/// A poster beside [`CLOUD_LANED`]'s builder: it notes `@NAME@` on the board.
const LANED_POSTER: &str = r#"
// 掲示 — notes @NAME@ on the board
poster :: service(interval) {
  every 200ms

  on_run proc(run: afkd.Run) {
    _ = kanban.note("@NAME@")
  }
}
"#;

/// The files of configuration `name`: [`CLOUD_LANED`] whose builder runs `every` and waits for
/// the file `<name>-gate`, with [`LANED_POSTER`], and its own `@acme/kanban` token.
fn apart(name: &str, every: &str) -> [(&'static str, String); 2] {
    let daemon = CLOUD_LANED
        .replacen(
            "import \"svc:interval\"",
            "import \"svc:interval\"\nimport \"@acme/kanban\"",
            1,
        )
        .replace("every     200ms", &format!("every     {every}"))
        .replace("@HOME@/gate", "@HOME@/@NAME@-gate")
        .replace("@EXTRA@", LANED_POSTER)
        .replace("@NAME@", name);
    [
        ("daemon.afk", daemon),
        (
            "plugins/@acme/kanban.afk",
            settings_file("token", &token_of(name)),
        ),
    ]
}

/// The frame of `configurations`, each its name and its files.
fn frame_of(home: &Path, configurations: &[(&str, &[(&'static str, String); 2])]) -> String {
    let files: Vec<(&str, [(&str, &str); 2])> = configurations
        .iter()
        .map(|(name, files)| {
            (
                *name,
                files.each_ref().map(|(path, text)| (*path, text.as_str())),
            )
        })
        .collect();
    let sent: Vec<(&str, &[(&str, &str)])> = files
        .iter()
        .map(|(name, files)| (*name, &files[..]))
        .collect();
    frame(home, &sent)
}

/// The daemon log under `home` past its first `from` bytes.
fn log_since(home: &Path, from: usize) -> String {
    log(home).get(from..).unwrap_or_default().to_owned()
}

#[test]
fn a_machine_in_two_configurations_runs_each_apart_and_reloads_and_drops_each_alone() {
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let home = joined_home(server.base_url());
    kanban_provider(home.path());
    let (develop, ops) = (apart("develop", "200ms"), apart("ops", "200ms"));
    server.set(&frame_of(
        home.path(),
        &[("develop", &develop), ("ops", &ops)],
    ));
    let daemon = start_daemon(home.path());

    // Both configurations run at once, each held by its own lane alone, and nothing above the
    // lanes holds one configuration's runs against the other's.
    eventually_logged(home.path(), "both builders run", || {
        let mut started = lines(home.path(), "started");
        started.sort();
        started == ["develop/builder", "ops/builder"]
    });
    // Each poster's call is sent its own configuration's token, never the other's or the
    // machine's.
    eventually_logged(home.path(), "both posters' calls", || {
        let calls = json_lines(home.path(), "calls.jsonl");
        ["develop", "ops"]
            .iter()
            .all(|name| calls.iter().any(|call| call["args"]["text"] == *name))
    });
    for call in json_lines(home.path(), "calls.jsonl") {
        let name = call["args"]["text"].as_str().expect("a text").to_owned();
        assert_eq!(
            call["settings"],
            serde_json::json!({ "token": token_of(&name) }),
            "{call}"
        );
    }
    eventually("afk cloud names both", || {
        cloud_rows(home.path())
            .contains("\nDaemon        runs develop  1 machine live, ops  1 machine live\n")
    });
    assert_eq!(
        cloud_block(home.path())["configurations"],
        serde_json::json!(["develop", "ops"])
    );

    // A save in `develop` while both builds wait: `develop` alone is read again and its builder
    // staged; `ops` is not read, and its run in flight goes on.
    let from = log(home.path()).len();
    let saved = apart("develop", "300ms");
    server.set(&frame_of(
        home.path(),
        &[("develop", &saved), ("ops", &ops)],
    ));
    eventually_logged(home.path(), "the save reloads develop", || {
        log_since(home.path(), from).contains("Service `develop/builder` config changed")
    });
    let said = log_since(home.path(), from);
    assert_eq!(
        said.matches("configuration develop: config from").count(),
        1,
        "{said}"
    );
    assert!(!said.contains("configuration ops: config from"), "{said}");
    assert!(!said.contains("Service `ops/"), "{said}");
    assert_eq!(runs_of(home.path(), "ops/builder"), 1);
    assert!(
        status_row(home.path(), "ops/builder").contains(" busy "),
        "{}",
        status_row(home.path(), "ops/builder")
    );
    // Its build let go, `develop`'s builder runs again, on the saved config.
    fs::write(home.path().join("develop-gate"), "").expect("open develop's gate");
    eventually_logged(home.path(), "develop's builder runs again", || {
        runs_of(home.path(), "develop/builder") >= 2
    });

    // Taken out of `ops` while its build waits: that build is let finish, `develop` runs on.
    let from = log(home.path()).len();
    server.set(&frame_of(home.path(), &[("develop", &saved)]));
    eventually_logged(home.path(), "the take-out reloads", || {
        log_since(home.path(), from).contains("service `ops/builder` removed from config")
    });
    let developed = runs_of(home.path(), "develop/builder");
    eventually_logged(home.path(), "develop runs on beside the drain", || {
        runs_of(home.path(), "develop/builder") > developed
    });
    assert_eq!(runs_of(home.path(), "ops/builder"), 1, "the run was cut");
    assert!(
        status_names(home.path()).contains(&"ops/builder".to_owned()),
        "ops's build in flight was dropped"
    );
    let said = log_since(home.path(), from);
    assert!(
        !said.contains("configuration develop: config from"),
        "{said}"
    );
    assert!(!said.contains("Service `develop/"), "{said}");

    // Once its run finished, `ops`'s services go, and `develop`'s run on.
    fs::write(home.path().join("ops-gate"), "").expect("open ops's gate");
    eventually_logged(home.path(), "ops's services go", || {
        !status_names(home.path())
            .iter()
            .any(|name| name.starts_with("ops/"))
    });
    eventually("afk cloud names develop alone", || {
        cloud_rows(home.path()).contains("\nDaemon        runs develop  1 machine live\n")
    });
    assert_eq!(
        cloud_block(home.path())["configurations"],
        serde_json::json!(["develop"])
    );
    let developed = runs_of(home.path(), "develop/builder");
    eventually_logged(home.path(), "develop runs on after the drop", || {
        runs_of(home.path(), "develop/builder") > developed
    });
    assert_eq!(
        runs_of(home.path(), "ops/builder"),
        1,
        "ops ran after the drop"
    );

    // Each configuration's runs are kept under its own root, and its builder worked in that
    // root's working dir; neither root holds the other's.
    let runs = state_dir(home.path()).join("runs");
    for (name, other) in [("develop", "ops"), ("ops", "develop")] {
        let kept = runs.join(name).join("builder");
        let held = fs::read_dir(&kept).map_or(0, Iterator::count);
        assert!(
            held >= 1,
            "no run of {name}'s builder in {}",
            kept.display()
        );
        let work = fs::canonicalize(runs.join(name).join(".work")).expect("the working dir");
        let pwd = lines(home.path(), &format!("{name}-pwd"));
        assert!(
            !pwd.is_empty() && pwd.iter().all(|dir| Path::new(dir) == work),
            "{name} worked in {pwd:?}, not {}",
            work.display()
        );
        assert_eq!(
            files_holding(&runs.join(name), &format!("{other}/")),
            Vec::<PathBuf>::new(),
            "{name}'s root holds {other}'s"
        );
    }

    drain(daemon);
    assert_eq!(
        files_holding(home.path(), MARKER),
        Vec::<PathBuf>::new(),
        "a configuration file reached the disk"
    );
}

// --- a configuration's copies follow its live machines ---

/// A configuration of two services, `build_a` and `build_b`: each run writes its service's name to
/// `started`, then waits for the file `gate-<service>`.
const CLOUD_COPIES: &str = r#"import "afkd"; import "svc:interval"

// @MARKER@ — 二つの写し
build_a :: service(interval) {
  every     200ms
  instances n(1)
  work_dir  "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo build_a >> started; while [ ! -f gate-build_a ]; do sleep 0.1; done"
  }
}

build_b :: service(interval) {
  every     200ms
  instances n(1)
  work_dir  "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo build_b >> started; while [ ! -f gate-build_b ]; do sleep 0.1; done"
  }
}
"#;

/// A configuration whose `ticker` writes `ops-ticks`.
const CLOUD_OPS: &str = r#"import "afkd"; import "svc:interval"

// @MARKER@ — 運用
ticker :: service(interval) {
  every    300ms
  work_dir "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo 運用 >> ops-ticks"
  }
}
"#;

#[test]
fn a_machine_coming_up_lets_the_copy_it_wins_finish_here_and_keeps_the_rest_running() {
    // `vega` coming up beside `orbit` wins `build_a` alone.
    let both = ["orbit", "vega"];
    assert_eq!(
        won(&["build_a", "build_b"], "vega", &both),
        ["build_a"],
        "the fixture wants vega to win build_a alone"
    );
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let home = joined_home(server.base_url());
    let sent = |machines: &[&str]| {
        placed_frame(
            home.path(),
            &[
                (
                    "develop",
                    ("orbit", machines, &[]),
                    &[("daemon.afk", CLOUD_COPIES)],
                ),
                ("ops", ALONE, &[("daemon.afk", CLOUD_OPS)]),
            ],
        )
    };
    server.set(&sent(&["orbit"]));
    // Each stop the machine sends waits a second, as one can on a loaded machine, so the
    // leaving copy's row is read before its stop has landed.
    let daemon = start_daemon_with_env(home.path(), &[("AFKD_TEST_STOP_DELAY_MS", "1000")]);

    // The machine is `develop`'s only live one: both services run, each held at its gate.
    eventually_logged(home.path(), "both services run", || {
        let mut started = lines(home.path(), "started");
        started.sort();
        started == ["build_a", "build_b"]
    });
    eventually_logged(home.path(), "ops ticks", || {
        !lines(home.path(), "ops-ticks").is_empty()
    });

    // `vega` comes up in `develop` and wins `build_a`: the service placed there stops once its run
    // finished, and nothing else is read or restarted.
    let from = log(home.path()).len();
    server.set(&sent(&both));
    eventually_logged(home.path(), "vega coming up reloads develop", || {
        log_since(home.path(), from).contains("service `develop/build_a` removed from config")
    });
    let said = log_since(home.path(), from);
    assert_eq!(
        said.matches("configuration develop: config from").count(),
        1,
        "{said}"
    );
    assert!(!said.contains("configuration ops: config from"), "{said}");
    assert!(!said.contains("Service `develop/build_b`"), "{said}");
    assert!(!said.contains("Service `ops/"), "{said}");
    // The reload logs the service that left before the stop that follows it reaches it, so its row
    // says `stopping` only once that stop has landed.
    eventually_logged(home.path(), "the leaving service stops", || {
        status_row(home.path(), "develop/build_a").contains(" stopping ")
    });
    let staying = status_row(home.path(), "develop/build_b");
    assert!(staying.contains(" busy "), "{staying}");
    assert_eq!(runs_of(home.path(), "build_b"), 1, "build_b restarted");
    assert_eq!(runs_of(home.path(), "build_a"), 1, "build_a's run was cut");
    eventually_logged(home.path(), "afk cloud counts vega", || {
        cloud_rows(home.path())
            .contains("\nDaemon        runs develop  2 machines live, ops  1 machine live\n")
    });

    // Its run finished, the service placed on vega goes, and never runs here again.
    fs::write(home.path().join("gate-build_a"), "").expect("open build_a's gate");
    eventually_logged(home.path(), "build_a goes", || {
        !status_names(home.path()).contains(&"develop/build_a".to_owned())
    });
    let mut names = status_names(home.path());
    names.sort();
    assert_eq!(names, ["develop/build_b", "ops/ticker"], "{names:?}");
    assert!(
        status_row(home.path(), "develop/build_b").contains(" busy "),
        "{}",
        status_row(home.path(), "develop/build_b")
    );

    // The service that stayed runs on: once its build is let go, it runs again.
    fs::write(home.path().join("gate-build_b"), "").expect("open build_b's gate");
    eventually_logged(home.path(), "build_b runs again", || {
        runs_of(home.path(), "build_b") >= 2
    });
    std::thread::sleep(QUIET);
    assert_eq!(
        runs_of(home.path(), "build_a"),
        1,
        "build_a ran here after it was placed on vega"
    );
    let ticks = lines(home.path(), "ops-ticks").len();
    eventually_logged(home.path(), "ops ticks on", || {
        lines(home.path(), "ops-ticks").len() > ticks
    });

    drain(daemon);
}

/// A configuration of three builds, `build_a`, `build_b` and `lint`, each run writing its
/// service's name to `copies`, and a one-instance `triage` writing `triage-ticks`.
const CLOUD_SPREAD: &str = r#"import "afkd"; import "svc:interval"

// @MARKER@ — 二台に分ける
build_a :: service(interval) {
  every     200ms
  instances n(1)
  work_dir  "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo build_a >> copies"
  }
}

build_b :: service(interval) {
  every     200ms
  work_dir  "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo build_b >> copies"
  }
}

lint :: service(interval) {
  every     200ms
  work_dir  "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo lint >> copies"
  }
}

triage :: service(interval) {
  every    200ms
  work_dir "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo トリアージ >> triage-ticks"
  }
}
"#;

/// A configuration of each form of `instances`: a `pacer` on every machine, `on({"*": n(1)})`,
/// writing `pacer` to `pacer-ticks`, three `n(1)` services, `build_a`, `build_b` and `lint`, each
/// writing its name to `copies`, an `n(1)` `triage` writing `triage-ticks`, and a `pool` on every
/// machine behind `service(manual)`, which claims nothing.
const CLOUD_FORMS: &str = r#"import "afkd"; import "svc:interval"; import "svc:manual"

// @MARKER@ — 機械ごとと構成ごと
pacer :: service(interval) {
  every     200ms
  instances on({ "*": n(1) })
  work_dir  "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo pacer >> pacer-ticks"
  }
}

build_a :: service(interval) {
  every     200ms
  instances n(1)
  work_dir  "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo build_a >> copies"
  }
}

build_b :: service(interval) {
  every     200ms
  instances n(1)
  work_dir  "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo build_b >> copies"
  }
}

lint :: service(interval) {
  every     200ms
  instances n(1)
  work_dir  "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo lint >> copies"
  }
}

triage :: service(interval) {
  every     200ms
  instances n(1)
  work_dir  "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo トリアージ >> triage-ticks"
  }
}

pool :: service(manual) {
  instances on({ "*": n(1) })
  work_dir  "@HOME@"

  on_run proc(run: afkd.Run) {
    $ true
  }
}
"#;

/// The services of [`CLOUD_SPREAD`], [`CLOUD_FORMS`] and [`CLOUD_FOLLOW`] each placed on one live
/// machine, sorted.
const PLACED: [&str; 4] = ["build_a", "build_b", "lint", "triage"];

/// Each of `copies` as `afk status` names it in `develop`.
fn in_develop(copies: &[&str]) -> Vec<String> {
    copies
        .iter()
        .map(|copy| format!("develop/{copy}"))
        .collect()
}

#[test]
fn two_machines_in_one_configuration_each_run_their_own_copies() {
    // orbit and nova are live in `develop`, each with a server of its own that sends it its own
    // id.
    let live = ["orbit", "nova"];
    let machines: Vec<(&str, CloudLink, tempfile::TempDir)> = live
        .iter()
        .map(|&id| {
            let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
            let home = joined_home(server.base_url());
            server.set(&placed_frame(
                home.path(),
                &[("develop", (id, &live, &[]), &[("daemon.afk", CLOUD_FORMS)])],
            ));
            (id, server, home)
        })
        .collect();
    for id in live {
        assert!(
            !won(&PLACED, id, &live).is_empty(),
            "the fixture wants {id} to win a copy"
        );
    }
    let daemons: Vec<Daemon> = machines
        .iter()
        .map(|(_, _, home)| start_daemon(home.path()))
        .collect();

    // Each runs its own `pacer` and its own `pool`, and of the `n(1)` services the ones it wins.
    for (id, _, home) in &machines {
        let wins = won(&PLACED, id, &live);
        let triage = wins.contains(&"triage");
        eventually_logged(
            home.path(),
            &format!("{id} runs pacer and {wins:?}"),
            || {
                let copies = lines(home.path(), "copies");
                !lines(home.path(), "pacer-ticks").is_empty()
                    && wins
                        .iter()
                        .filter(|copy| **copy != "triage")
                        .all(|copy| copies.contains(&(*copy).to_owned()))
                    && (!triage || !lines(home.path(), "triage-ticks").is_empty())
            },
        );
    }
    std::thread::sleep(QUIET);
    for (id, _, home) in &machines {
        let wins = won(&PLACED, id, &live);
        let mut want = in_develop(&wins);
        want.extend(in_develop(&["pacer", "pool"]));
        want.sort();
        let mut names = status_names(home.path());
        names.sort();
        assert_eq!(names, want, "{id}");
        let copies = lines(home.path(), "copies");
        assert!(
            copies.iter().all(|copy| wins.contains(&copy.as_str())),
            "{id} ran a copy it does not win: {copies:?}"
        );
        if !wins.contains(&"triage") {
            assert_eq!(
                lines(home.path(), "triage-ticks"),
                Vec::<String>::new(),
                "triage ran on {id} too"
            );
        }
    }

    // `afk cloud` on each counts develop's live machines.
    for (_, _, home) in &machines {
        eventually_logged(home.path(), "afk cloud counts the live machines", || {
            cloud_rows(home.path()).contains("\nDaemon        runs develop  2 machines live\n")
        });
        assert_eq!(
            cloud_block(home.path())["live_machines"],
            serde_json::json!({ "develop": 2 })
        );
    }

    for daemon in daemons {
        drain(daemon);
    }
}

/// A configuration of the `n(1)` services of [`PLACED`]: each run writes its service's name to
/// `started`, then waits for the file `gate-<service>`.
const CLOUD_FOLLOW: &str = r#"import "afkd"; import "svc:interval"

// @MARKER@ — 生きている機械に付いていく
build_a :: service(interval) {
  every     200ms
  instances n(1)
  work_dir  "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo build_a >> started; while [ ! -f gate-build_a ]; do sleep 0.1; done"
  }
}

build_b :: service(interval) {
  every     200ms
  instances n(1)
  work_dir  "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo build_b >> started; while [ ! -f gate-build_b ]; do sleep 0.1; done"
  }
}

lint :: service(interval) {
  every     200ms
  instances n(1)
  work_dir  "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo lint >> started; while [ ! -f gate-lint ]; do sleep 0.1; done"
  }
}

triage :: service(interval) {
  every     200ms
  instances n(1)
  work_dir  "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo triage >> started; while [ ! -f gate-triage ]; do sleep 0.1; done"
  }
}
"#;

/// The frame sending `machine` the configuration `develop` of [`CLOUD_FOLLOW`], its live
/// `machines` and the copies its other machines run, `elsewhere`.
fn following(home: &Path, machine: &str, machines: &[&str], elsewhere: &[&str]) -> String {
    placed_frame(
        home,
        &[(
            "develop",
            (machine, machines, elsewhere),
            &[("daemon.afk", CLOUD_FOLLOW)],
        )],
    )
}

/// The copies `started` under `home` names past its first `from` lines, each once, sorted.
fn started_since(home: &Path, from: usize) -> Vec<String> {
    let mut copies: Vec<String> = lines(home, "started").into_iter().skip(from).collect();
    copies.sort();
    copies.dedup();
    copies
}

/// Lets the held run of each of `copies` under `home` end.
fn open_gates(home: &Path, copies: &[&str]) {
    for copy in copies {
        fs::write(home.join(format!("gate-{copy}")), "").expect("open a gate");
    }
}

#[test]
fn a_copy_follows_the_live_machines_and_never_runs_on_two() {
    let both = ["orbit", "nova"];
    let (orbit_wins, nova_wins) = (won(&PLACED, "orbit", &both), won(&PLACED, "nova", &both));
    assert!(
        !orbit_wins.is_empty() && !nova_wins.is_empty(),
        "the fixture wants each machine to win a copy: {orbit_wins:?}, {nova_wins:?}"
    );
    let (orbit_server, nova_server) = (
        CloudLink::start(CREDENTIAL, NO_CONFIGURATION),
        CloudLink::start(CREDENTIAL, NO_CONFIGURATION),
    );
    let orbit = joined_home(orbit_server.base_url());
    let nova = joined_home(nova_server.base_url());

    // Both are live and no copy runs elsewhere: each runs the copies it wins, held at its gates.
    orbit_server.set(&following(orbit.path(), "orbit", &both, &[]));
    nova_server.set(&following(nova.path(), "nova", &both, &[]));
    let orbit_daemon = start_daemon(orbit.path());
    let nova_daemon = start_daemon(nova.path());
    for (home, wins) in [(&orbit, &orbit_wins), (&nova, &nova_wins)] {
        let want = in_develop(wins);
        eventually_logged(home.path(), "it runs the copies it wins", || {
            started_since(home.path(), 0) == *wins && sorted_status(home.path()) == want
        });
    }

    // nova is no longer live, but still runs its copies: orbit, sent them as run elsewhere,
    // starts none of them, and runs its own on unrestarted.
    let from = log(orbit.path()).len();
    orbit_server.set(&following(orbit.path(), "orbit", &["orbit"], &nova_wins));
    eventually_logged(orbit.path(), "the frame reloads develop", || {
        log_since(orbit.path(), from).contains("configuration develop: config from")
    });
    eventually_logged(orbit.path(), "afk cloud counts one live machine", || {
        cloud_rows(orbit.path()).contains("\nDaemon        runs develop  1 machine live\n")
    });
    std::thread::sleep(QUIET);
    assert_eq!(
        started_since(orbit.path(), 0),
        orbit_wins,
        "orbit started a copy nova runs"
    );
    assert_eq!(sorted_status(orbit.path()), in_develop(&orbit_wins));
    for copy in &orbit_wins {
        assert_eq!(runs_of(orbit.path(), copy), 1, "{copy} restarted on orbit");
    }

    // nova's runs end and it drains; once a frame drops its copies from `elsewhere`, orbit starts
    // them.
    open_gates(nova.path(), &nova_wins);
    drain(nova_daemon);
    orbit_server.set(&following(orbit.path(), "orbit", &["orbit"], &[]));
    eventually_logged(orbit.path(), "orbit starts nova's copies", || {
        started_since(orbit.path(), 0) == PLACED
    });
    for copy in &orbit_wins {
        assert_eq!(runs_of(orbit.path(), copy), 1, "{copy} restarted on orbit");
    }

    // nova comes back. It is sent both machines and every copy as run elsewhere, since orbit runs
    // them all; orbit is sent both machines and nothing elsewhere. orbit lets the copies nova wins
    // finish their runs, keeps its own running, and nova starts nothing.
    let nova_from = lines(nova.path(), "started").len();
    nova_server.set(&following(nova.path(), "nova", &both, &PLACED));
    let nova_daemon = start_daemon(nova.path());
    orbit_server.set(&following(orbit.path(), "orbit", &both, &[]));
    for copy in &nova_wins {
        let name = format!("develop/{copy}");
        eventually_logged(orbit.path(), "a copy nova wins stops on orbit", || {
            status_row(orbit.path(), &name).contains(" stopping ")
        });
    }
    eventually_logged(nova.path(), "afk cloud counts two live machines", || {
        cloud_rows(nova.path()).contains("\nDaemon        runs develop  2 machines live\n")
    });
    std::thread::sleep(QUIET);
    for copy in PLACED {
        assert_eq!(
            runs_of(orbit.path(), copy),
            1,
            "{copy} was cut or restarted on orbit"
        );
    }
    assert_eq!(
        started_since(nova.path(), nova_from),
        Vec::<String>::new(),
        "nova started a copy orbit runs"
    );
    assert_eq!(sorted_status(nova.path()), Vec::<String>::new());

    // Once those runs end the copies go from orbit, and only then does nova's frame drop them
    // from `elsewhere`: nova starts exactly them.
    open_gates(orbit.path(), &nova_wins);
    eventually_logged(orbit.path(), "nova's copies go from orbit", || {
        sorted_status(orbit.path()) == in_develop(&orbit_wins)
    });
    nova_server.set(&following(nova.path(), "nova", &both, &orbit_wins));
    eventually_logged(nova.path(), "nova starts the copies it wins", || {
        sorted_status(nova.path()) == in_develop(&nova_wins)
            && started_since(nova.path(), nova_from) == nova_wins
    });
    std::thread::sleep(QUIET);
    assert_eq!(started_since(nova.path(), nova_from), nova_wins);
    for copy in PLACED {
        assert_eq!(runs_of(orbit.path(), copy), 1, "{copy} ran again on orbit");
    }

    open_gates(orbit.path(), &PLACED);
    drain(nova_daemon);
    drain(orbit_daemon);
}

/// A configuration of three `n(1)` services, `build_a`, `build_b` and `lint`, and a `pacer` on
/// every machine, `on({"*": n(1)})`: each build's run writes its service's name to `started`, then
/// writes `beat` to `beats-<service>` every tenth of a second until the file `gate-<service>`
/// exists, so a run still in flight is one whose file grows; the `pacer` writes `pacer` to
/// `pacer-ticks`.
const CLOUD_CUT: &str = r#"import "afkd"; import "svc:interval"

// @MARKER@ — 切れたリンクの機械は持ち場を手放す
build_a :: service(interval) {
  every     200ms
  instances n(1)
  work_dir  "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo build_a >> started; while [ ! -f gate-build_a ]; do echo beat >> beats-build_a; sleep 0.1; done"
  }
}

build_b :: service(interval) {
  every     200ms
  instances n(1)
  work_dir  "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo build_b >> started; while [ ! -f gate-build_b ]; do echo beat >> beats-build_b; sleep 0.1; done"
  }
}

lint :: service(interval) {
  every     200ms
  instances n(1)
  work_dir  "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo lint >> started; while [ ! -f gate-lint ]; do echo beat >> beats-lint; sleep 0.1; done"
  }
}

pacer :: service(interval) {
  every     200ms
  instances on({ "*": n(1) })
  work_dir  "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo pacer >> pacer-ticks"
  }
}
"#;

/// The `n(1)` services of [`CLOUD_CUT`].
const CUT_COPIES: [&str; 3] = ["build_a", "build_b", "lint"];

/// The frame sending `machine` the configuration `develop` of [`CLOUD_CUT`], its live `machines`
/// and no copy run elsewhere.
fn cutting(home: &Path, machine: &str, machines: &[&str]) -> String {
    placed_frame(
        home,
        &[(
            "develop",
            (machine, machines, &[]),
            &[("daemon.afk", CLOUD_CUT)],
        )],
    )
}

/// The file under `home` that the link clock of the daemon started with
/// `AFKD_TEST_LINK_CLOCK` reads, the milliseconds past its start.
fn link_clock_file(home: &Path) -> PathBuf {
    home.join("link-clock")
}

/// Sets the link clock of the daemon under `home` to `minutes` past its start, in one move, so
/// the daemon never reads half a number.
fn link_clock_at(home: &Path, minutes: u64) {
    let staged = home.join("link-clock.new");
    fs::write(&staged, (minutes * 60_000).to_string()).expect("write the link clock");
    fs::rename(&staged, link_clock_file(home)).expect("move the link clock in");
}

/// Starts a daemon under `home` whose link clock is the one [`link_clock_at`] sets.
fn start_daemon_with_link_clock(home: &Path) -> Daemon {
    let file = link_clock_file(home).display().to_string();
    start_daemon_with_env(home, &[("AFKD_TEST_LINK_CLOCK", &file)])
}

/// The services `afk status` names of a machine that runs `copies` of `develop` and its
/// `pacer`, sorted.
fn develop_runs(copies: &[&str]) -> Vec<String> {
    let mut want = in_develop(copies);
    want.push("develop/pacer".to_owned());
    want.sort();
    want
}

/// How many `beat`s the run of `copy` under `home` wrote so far.
fn beats(home: &Path, copy: &str) -> usize {
    lines(home, &format!("beats-{copy}")).len()
}

/// Whether the run of `copy` under `home` still writes its beats.
fn beating(home: &Path, copy: &str) -> bool {
    let before = beats(home, copy);
    std::thread::sleep(Duration::from_millis(400));
    beats(home, copy) > before
}

/// Waits until the `pacer` under `home` ticked again.
fn pacer_ticks(home: &Path) {
    let before = lines(home, "pacer-ticks").len();
    eventually_logged(home, "the pacer ticks", || {
        lines(home, "pacer-ticks").len() > before
    });
}

#[test]
fn a_machine_cut_off_stops_its_placed_services_before_they_move() {
    let both = ["orbit", "nova"];
    let (orbit_wins, nova_wins) = (
        won(&CUT_COPIES, "orbit", &both),
        won(&CUT_COPIES, "nova", &both),
    );
    assert!(
        !orbit_wins.is_empty() && !nova_wins.is_empty(),
        "the fixture wants each machine to win a copy: {orbit_wins:?}, {nova_wins:?}"
    );
    let (orbit_server, nova_server) = (
        CloudLink::start(CREDENTIAL, NO_CONFIGURATION),
        CloudLink::start(CREDENTIAL, NO_CONFIGURATION),
    );
    let orbit = joined_home(orbit_server.base_url());
    let nova = joined_home(nova_server.base_url());
    orbit_server.set(&cutting(orbit.path(), "orbit", &both));
    nova_server.set(&cutting(nova.path(), "nova", &both));
    let orbit_daemon = start_daemon_with_link_clock(orbit.path());
    let nova_daemon = start_daemon(nova.path());

    // Each runs the copies it wins and its `pacer`.
    for (home, wins) in [(&orbit, &orbit_wins), (&nova, &nova_wins)] {
        let want = develop_runs(wins);
        eventually_logged(home.path(), "it runs its copies and its pacer", || {
            started_since(home.path(), 0) == *wins && sorted_status(home.path()) == want
        });
        pacer_ticks(home.path());
    }

    // orbit's server cannot be reached. Seven minutes on, its copies run on, none stopping.
    orbit_server.unreachable(true);
    eventually_logged(orbit.path(), "orbit's link waits", || {
        cloud_block(orbit.path())["link"] == "waiting"
    });
    link_clock_at(orbit.path(), 7);
    std::thread::sleep(Duration::from_millis(2500));
    for copy in &orbit_wins {
        let row = status_row(orbit.path(), &format!("develop/{copy}"));
        assert!(!row.is_empty() && !row.contains(" stopping "), "{row}");
        assert!(beating(orbit.path(), copy), "{copy}'s run ended");
    }
    pacer_ticks(orbit.path());

    // At eight each is stopping, its run held, and the `pacer` ticks on.
    link_clock_at(orbit.path(), 8);
    for copy in &orbit_wins {
        let name = format!("develop/{copy}");
        eventually_logged(orbit.path(), "a copy stops at eight minutes", || {
            status_row(orbit.path(), &name).contains(" stopping ")
        });
        assert!(beating(orbit.path(), copy), "{copy}'s run was cut short");
        assert_eq!(runs_of(orbit.path(), copy), 1, "{copy} ran again");
    }
    pacer_ticks(orbit.path());

    // At nine none is left in `afk status` and no run of them still beats; `pacer` ticks on.
    link_clock_at(orbit.path(), 9);
    eventually_logged(orbit.path(), "the copies go at nine minutes", || {
        sorted_status(orbit.path()) == ["develop/pacer"]
    });
    for copy in &orbit_wins {
        assert!(!beating(orbit.path(), copy), "{copy}'s run is still there");
    }
    pacer_ticks(orbit.path());

    // nova, linked all along, ran its copies and its `pacer` throughout.
    assert_eq!(sorted_status(nova.path()), develop_runs(&nova_wins));
    for copy in &nova_wins {
        assert!(beating(nova.path(), copy), "{copy}'s run on nova ended");
    }
    pacer_ticks(nova.path());

    // The link is back, and the next frame starts the copies orbit wins again.
    let from = lines(orbit.path(), "started").len();
    orbit_server.unreachable(false);
    eventually_logged(orbit.path(), "orbit starts its copies again", || {
        started_since(orbit.path(), from) == orbit_wins
            && sorted_status(orbit.path()) == develop_runs(&orbit_wins)
    });
    pacer_ticks(orbit.path());

    open_gates(orbit.path(), &orbit_wins);
    open_gates(nova.path(), &nova_wins);
    drain(nova_daemon);
    drain(orbit_daemon);
}

#[test]
fn a_machine_alone_in_its_configuration_keeps_every_copy_through_a_cut_link() {
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let home = joined_home(server.base_url());
    server.set(&cutting(home.path(), "orbit", &["orbit"]));
    let daemon = start_daemon_with_link_clock(home.path());
    let want = develop_runs(&CUT_COPIES);
    eventually_logged(home.path(), "orbit runs every copy and its pacer", || {
        started_since(home.path(), 0) == CUT_COPIES && sorted_status(home.path()) == want
    });

    // Cut for nine minutes, it still runs every copy, each on its first run, and the `pacer`.
    server.unreachable(true);
    eventually_logged(home.path(), "orbit's link waits", || {
        cloud_block(home.path())["link"] == "waiting"
    });
    link_clock_at(home.path(), 9);
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(sorted_status(home.path()), want);
    for copy in CUT_COPIES {
        assert!(beating(home.path(), copy), "{copy}'s run ended");
        assert_eq!(runs_of(home.path(), copy), 1, "{copy} ran again");
        assert!(
            !status_row(home.path(), &format!("develop/{copy}")).contains(" stopping "),
            "{copy} is stopping"
        );
    }
    pacer_ticks(home.path());

    open_gates(home.path(), &CUT_COPIES);
    drain(daemon);
}

/// A configuration of an `n(2)` `pool` whose every copy stays busy: each copy's run writes
/// `pool.<copy>` to `started`, then waits for the file `gate-pool.<copy>`.
const CLOUD_POOL: &str = r#"import "afkd"; import "svc:interval"

// @MARKER@ — 構成に一つの池
pool :: service(interval) {
  every     200ms
  instances n(2)
  work_dir  "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo pool.$AFKD_INSTANCE >> started; while [ ! -f gate-pool.$AFKD_INSTANCE ]; do sleep 0.1; done"
  }
}
"#;

#[test]
fn an_n_pool_grows_only_where_the_server_asks_and_never_past_its_n() {
    // orbit and nova are live in `develop`, each with a server of its own that sends it its own
    // id and nothing run elsewhere.
    let members = ["orbit", "nova"];
    let machines: Vec<(&str, CloudLink, tempfile::TempDir)> = members
        .iter()
        .map(|&id| {
            let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
            let home = joined_home(server.base_url());
            server.set(&placed_frame(
                home.path(),
                &[(
                    "develop",
                    (id, &members, &[]),
                    &[("daemon.afk", CLOUD_POOL)],
                )],
            ));
            (id, server, home)
        })
        .collect();
    let holder = winner("pool.0", &members);
    let at = |machine: &str| {
        let (_, server, home) = machines
            .iter()
            .find(|(id, _, _)| *id == machine)
            .expect("a machine");
        (server, home.path())
    };
    let other = members
        .iter()
        .copied()
        .find(|id| *id != holder)
        .expect("another machine");
    let ((held_server, held), (other_server, free)) = (at(holder), at(other));
    let daemons: Vec<Daemon> = machines
        .iter()
        .map(|(_, _, home)| start_daemon(home.path()))
        .collect();

    // The line of `develop`'s `instance` in the last lines frame `server` was sent, `null` for
    // none.
    let line = |server: &CloudLink, instance: &str| {
        server
            .lines()
            .last()
            .map_or(serde_json::Value::Null, |frame| line_of(frame, instance))
    };
    // The instances of `develop` the last lines frame `server` was sent lists, sorted.
    let listed = |server: &CloudLink| {
        let mut names = lined(server).remove("develop").unwrap_or_default();
        names.sort();
        names
    };

    // Only the machine that holds `pool.0` starts it, which its lines list running and marked with
    // the pool's N; the other starts and lists nothing.
    eventually_logged(held, "the machine that holds pool.0 runs it", || {
        started_since(held, 0) == ["pool.0"] && sorted_status(held) == in_develop(&["pool.0"])
    });
    eventually_sent(
        held,
        held_server,
        "pool.0 is listed running, marked",
        || {
            let line = line(held_server, "pool.0");
            line["state"] == "running" && line["pool"] == 2
        },
    );
    assert_eq!(listed(held_server), ["pool.0"]);

    // Every copy is busy and the pool never grows itself: after a quiet stretch neither machine
    // has started another copy or lists one.
    std::thread::sleep(QUIET);
    for (home, server, copies) in [
        (held, held_server, vec!["pool.0"]),
        (free, other_server, vec![]),
    ] {
        assert_eq!(started_since(home, 0), copies, "{}", log(home));
        assert_eq!(sorted_status(home), in_develop(&copies), "{}", log(home));
        assert_eq!(listed(server), copies);
    }

    // The server asks the other machine for `pool.1`: it starts there, though it does not hold
    // `pool.0`, and lists only that copy, marked.
    other_server.push(&service_frame(1, "develop", "pool.1", "start"));
    assert_eq!(
        answer_to(free, other_server, 1),
        answered(1, "done", "armed")
    );
    eventually_logged(free, "the other machine runs pool.1", || {
        started_since(free, 0) == ["pool.1"] && sorted_status(free) == in_develop(&["pool.1"])
    });
    eventually_sent(
        free,
        other_server,
        "pool.1 is listed running, marked",
        || {
            let line = line(other_server, "pool.1");
            line["state"] == "running" && line["pool"] == 2
        },
    );
    assert_eq!(listed(other_server), ["pool.1"]);

    // Nothing asks for another: neither machine starts a `pool.2`.
    std::thread::sleep(QUIET);
    assert_eq!(started_since(held, 0), ["pool.0"], "{}", log(held));
    assert_eq!(started_since(free, 0), ["pool.1"], "{}", log(free));
    assert_eq!(listed(held_server), ["pool.0"]);
    assert_eq!(listed(other_server), ["pool.1"]);

    // An ask for `pool.2`, past the pool's N of 2, starts nothing on either machine.
    other_server.push(&service_frame(3, "develop", "pool.2", "start"));
    assert_eq!(
        answer_to(free, other_server, 3),
        answered(
            3,
            "refused",
            "this machine runs no copy of develop's pool.2"
        )
    );
    std::thread::sleep(QUIET);
    assert_eq!(started_since(held, 0), ["pool.0"], "{}", log(held));
    assert_eq!(started_since(free, 0), ["pool.1"], "{}", log(free));
    assert_eq!(listed(other_server), ["pool.1"]);

    // The server asks the other machine to stop it. The stop lands while the run is held at its
    // gate, which the row's `stopping` shows, so the run finishes first, the copy leaves the
    // machine's status and lines only then, and it does not run again.
    other_server.push(&service_frame(2, "develop", "pool.1", "stop"));
    eventually_logged(free, "pool.1 stops, its run held", || {
        status_row(free, "develop/pool.1").contains(" stopping ")
    });
    open_gates(free, &["pool.1"]);
    assert_eq!(
        answer_to(free, other_server, 2),
        answered(2, "done", "stopped")
    );
    eventually_sent(
        free,
        other_server,
        "pool.1 leaves the other machine's status",
        || sorted_status(free).is_empty(),
    );
    eventually_sent(
        free,
        other_server,
        "pool.1 leaves the other machine's lines",
        || listed(other_server).is_empty(),
    );
    std::thread::sleep(QUIET);
    assert_eq!(
        lines(free, "started"),
        ["pool.1"],
        "pool.1 ran again: {}",
        log(free)
    );
    assert_eq!(sorted_status(free), Vec::<String>::new());
    assert_eq!(listed(held_server), ["pool.0"], "pool.0 was disturbed");
    assert_eq!(lines(held, "started"), ["pool.0"]);
    let said = log(free);
    for verb in ["start", "stop"] {
        let ask = format!(
            "cloud: {} asks to {verb} develop's pool.1",
            other_server.base_url()
        );
        assert!(said.contains(&ask), "no {ask:?} in\n{said}");
    }

    open_gates(held, &["pool.0"]);
    for daemon in daemons {
        drain(daemon);
    }
}

/// A configuration of one service of each kind of `instances`: `single`, an `n(1)`, `pacer` on
/// every machine, `on({"*": n(1)})`, and `crew`, a pool of up to two on the machines named
/// `alpha-…`. Each run writes its copy's name to `started`, then waits for the file
/// `gate-<copy>`, so every copy stays busy.
const CLOUD_NAMED: &str = r#"import "afkd"; import "svc:interval"

// @MARKER@ — 機械の名前で決まる
single :: service(interval) {
  every     200ms
  instances n(1)
  work_dir  "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo single >> started; while [ ! -f gate-single ]; do sleep 0.1; done"
  }
}

pacer :: service(interval) {
  every     200ms
  instances on({ "*": n(1) })
  work_dir  "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo pacer >> started; while [ ! -f gate-pacer ]; do sleep 0.1; done"
  }
}

crew :: service(interval) {
  every     200ms
  instances on({ "alpha-*": n(2) })
  work_dir  "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo crew.$AFKD_INSTANCE >> started; while [ ! -f gate-crew.$AFKD_INSTANCE ]; do sleep 0.1; done"
  }
}
"#;

#[test]
fn machines_named_by_pattern_run_n_and_on_pools() {
    // alpha-0001 and beta-0002 are live in `develop`, each with a server of its own that sends it
    // its own id, which is also its name in the organization.
    let live = ["alpha-0001", "beta-0002"];
    let machines: Vec<(&str, CloudLink, tempfile::TempDir)> = live
        .iter()
        .map(|&id| {
            let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
            let home = joined_home_as(server.base_url(), id);
            server.set(&placed_frame(
                home.path(),
                &[("develop", (id, &live, &[]), &[("daemon.afk", CLOUD_NAMED)])],
            ));
            (id, server, home)
        })
        .collect();
    let holder = winner("single", &live);
    let at = |machine: &str| {
        let (_, server, home) = machines
            .iter()
            .find(|(id, _, _)| *id == machine)
            .expect("a machine");
        (server, home.path())
    };
    let (alpha_server, alpha) = at("alpha-0001");
    let (beta_server, beta) = at("beta-0002");
    let daemons: Vec<Daemon> = machines
        .iter()
        .map(|(_, _, home)| start_daemon(home.path()))
        .collect();

    // `single` runs on its hash winner alone; `pacer` runs on both machines.
    let (held, free) = if holder == "alpha-0001" {
        (alpha, beta)
    } else {
        (beta, alpha)
    };
    eventually_logged(held, "the winner of single runs it", || {
        started_since(held, 0).contains(&"single".to_owned())
    });
    for home in [alpha, beta] {
        eventually_logged(home, "the machine runs pacer", || {
            started_since(home, 0).contains(&"pacer".to_owned())
        });
    }

    // On alpha, `crew.0` starts and, while it is busy, `crew.1`: the pool grows to its N of 2 and
    // no further.
    eventually_logged(alpha, "alpha runs crew.0 then crew.1", || {
        let crew: Vec<String> = lines(alpha, "started")
            .into_iter()
            .filter(|line| line.starts_with("crew."))
            .collect();
        crew == ["crew.0", "crew.1"]
    });
    std::thread::sleep(QUIET);
    let crew: Vec<String> = lines(alpha, "started")
        .into_iter()
        .filter(|line| line.starts_with("crew."))
        .collect();
    assert_eq!(
        crew,
        ["crew.0", "crew.1"],
        "crew grew past its N: {}",
        log(alpha)
    );

    // What each machine lists is what it runs: beta has no `crew`, nor starts one, and `single`
    // is the winner's alone.
    let running = |id: &str, mut names: Vec<&'static str>| -> Vec<&'static str> {
        if holder == id {
            names.push("single");
        }
        names.sort_unstable();
        names
    };
    let alpha_runs = running("alpha-0001", vec!["crew.0", "crew.1", "pacer"]);
    let beta_runs = running("beta-0002", vec!["pacer"]);
    assert_eq!(
        sorted_status(alpha),
        in_develop(&alpha_runs),
        "{}",
        log(alpha)
    );
    assert_eq!(sorted_status(beta), in_develop(&beta_runs), "{}", log(beta));
    assert!(
        !started_since(beta, 0)
            .iter()
            .any(|copy| copy.starts_with("crew")),
        "beta started a crew copy: {}",
        log(beta)
    );
    assert!(
        !started_since(free, 0).contains(&"single".to_owned()),
        "single ran on both machines: {}",
        log(free)
    );
    let listed = |server: &CloudLink| {
        let mut names = lined(server).remove("develop").unwrap_or_default();
        names.sort();
        names
    };
    assert_eq!(listed(alpha_server), alpha_runs);
    assert_eq!(listed(beta_server), beta_runs);

    open_gates(alpha, &["pacer", "crew.0", "crew.1", "single"]);
    open_gates(beta, &["pacer", "single"]);
    for daemon in daemons {
        drain(daemon);
    }
}

/// A configuration of two services of `each`: `team`, `each(["a", "b"])`, and `scout`, which
/// runs one copy of its list on the machines named `alpha-…` and none elsewhere. Each run writes
/// its copy's name to `started` and the copy's name, `run.instance` and `$AFKD_INSTANCE` to
/// `read`, then waits for the file `gate-<copy>`, so every copy stays busy.
const CLOUD_EACH: &str = r#"import "afkd"; import "svc:interval"

// @MARKER@ — 一覧の項目ごとの写し
team :: service(interval) {
  every     200ms
  instances each(["a", "b"])
  work_dir  "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c 'copy=$(basename $0); echo $copy >> started; echo $copy $1 $AFKD_INSTANCE >> read; while [ ! -f gate-$copy ]; do sleep 0.1; done' #{run.service} #{run.instance}
  }
}

scout :: service(interval) {
  every     200ms
  instances on({ "alpha-*": each(["a"]) })
  work_dir  "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c 'copy=$(basename $0); echo $copy >> started; echo $copy $1 $AFKD_INSTANCE >> read; while [ ! -f gate-$copy ]; do sleep 0.1; done' #{run.service} #{run.instance}
  }
}
"#;

#[test]
fn each_copies_run_on_one_machine_each_and_an_on_each_only_where_it_matches() {
    // alpha-0001 and beta-0002 are live in `develop`, each with a server of its own that sends it
    // its own id, which is also its name in the organization.
    let live = ["alpha-0001", "beta-0002"];
    let machines: Vec<(&str, CloudLink, tempfile::TempDir)> = live
        .iter()
        .map(|&id| {
            let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
            let home = joined_home_as(server.base_url(), id);
            server.set(&placed_frame(
                home.path(),
                &[("develop", (id, &live, &[]), &[("daemon.afk", CLOUD_EACH)])],
            ));
            (id, server, home)
        })
        .collect();
    let daemons: Vec<Daemon> = machines
        .iter()
        .map(|(_, _, home)| start_daemon(home.path()))
        .collect();

    // Each copy of `team` runs on the machine that wins it, and `scout`, on alpha alone.
    let team = ["team.0", "team.1"];
    let runs = |machine: &str| -> Vec<&'static str> {
        let mut names = won(&team, machine, &live);
        if machine == "alpha-0001" {
            names.push("scout");
        }
        names.sort_unstable();
        names
    };
    // What a copy writes to `read`: its name, its string as `run.instance` and as
    // `$AFKD_INSTANCE`.
    let read = |copies: &[&str]| -> Vec<String> {
        copies
            .iter()
            .map(|copy| match *copy {
                "team.0" => "team.0 a a",
                "team.1" => "team.1 b b",
                _ => "scout a a",
            })
            .map(str::to_owned)
            .collect()
    };
    let sorted_read = |home: &Path| {
        let mut read = lines(home, "read");
        read.sort();
        read
    };
    for (id, server, home) in &machines {
        let (home, copies) = (home.path(), runs(id));
        eventually_logged(home, "the machine runs its copies", || {
            started_since(home, 0) == copies
                && sorted_read(home) == read(&copies)
                && sorted_status(home) == in_develop(&copies)
        });
        eventually_sent(home, server, "the machine lists its copies", || {
            let mut listed = lined(server).remove("develop").unwrap_or_default();
            listed.sort();
            listed == copies
        });
    }

    // Nothing else starts: no copy on the machine that does not win it, no `scout` on beta, and no
    // copy twice.
    std::thread::sleep(QUIET);
    for (id, server, home) in &machines {
        let (home, copies) = (home.path(), runs(id));
        assert_eq!(started_since(home, 0), copies, "{}", log(home));
        assert_eq!(lines(home, "started").len(), copies.len(), "{}", log(home));
        assert_eq!(sorted_read(home), read(&copies), "{}", log(home));
        assert_eq!(sorted_status(home), in_develop(&copies), "{}", log(home));
        let mut listed = lined(server).remove("develop").unwrap_or_default();
        listed.sort();
        assert_eq!(listed, copies);

        // An `each` copy is no pool: its line carries no `pool` key.
        let frame = server.lines().pop().expect("a lines frame");
        for copy in &copies {
            assert_eq!(line_of(&frame, copy).get("pool"), None, "{copy}: {frame}");
        }
    }
    assert!(
        !started_since(machines[1].2.path(), 0).contains(&"scout".to_owned()),
        "beta started scout: {}",
        log(machines[1].2.path())
    );

    for (id, _, home) in &machines {
        open_gates(home.path(), &runs(id));
    }
    for daemon in daemons {
        drain(daemon);
    }
}

// --- a joined machine installs the plugins its configuration imports ---

/// A conf pack's `jobs.afk`: its `packer` writes `@TICKS@`.
const PACK_JOBS: &str = r#"import "afkd"; import "svc:interval"

// ジョブ — the pack's own service
packer :: service(interval) {
  every    300ms
  work_dir "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo パック >> @TICKS@"
  }
}
"#;

/// A configuration's `daemon.afk` importing the plugin `@PLUGIN@`, beside a `cloud_ticker`
/// writing `@TICKS@`.
const CLOUD_IMPORTING: &str = r#"import "afkd"; import "svc:interval"
import "@PLUGIN@"

// @MARKER@ — a configuration importing a plugin
cloud_ticker :: service(interval) {
  every    300ms
  work_dir "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo 監視 >> @TICKS@"
  }
}
"#;

/// The conf pack `@acme/<leaf>` at `version`, as its author publishes it: a git repository at
/// `<root>/<leaf>`, whose service writes `ticks` under `home`. Returns the repository.
fn pack_source(root: &Path, home: &Path, leaf: &str, version: &str, ticks: &str) -> PathBuf {
    let source = root.join(leaf);
    fs::create_dir_all(&source).expect("mk the pack's source");
    fs::write(
        source.join("afkd-plugin.toml"),
        pack_manifest(leaf, version),
    )
    .expect("write the pack's manifest");
    let jobs = PACK_JOBS
        .replace("@HOME@", &home.display().to_string())
        .replace("@TICKS@", ticks);
    fs::write(source.join(format!("{leaf}.afk")), jobs).expect("write the pack's file");
    git_repo(&source);
    source
}

/// The manifest of the conf pack `@acme/<leaf>` at `version`.
fn pack_manifest(leaf: &str, version: &str) -> String {
    format!(
        "name = \"@acme/{leaf}\"\nversion = \"{version}\"\nproto = 2\nshape = \"conf-pack\"\n\
         source = \"https://github.com/acme/afkd-{leaf}\"\n"
    )
}

/// The plugin index listing each `(name, repository)`.
fn index_listing(plugins: &[(&str, &Path)]) -> String {
    let plugins: serde_json::Map<String, serde_json::Value> = plugins
        .iter()
        .map(|(name, repo)| {
            let source = format!("file://{}", repo.display());
            ((*name).to_owned(), serde_json::json!({ "source": source }))
        })
        .collect();
    serde_json::json!({ "index": 1, "plugins": plugins }).to_string()
}

/// The configuration `develop`, whose `daemon.afk` imports `plugin` and whose ticker writes
/// `ticks`.
fn importing(home: &Path, plugin: &str, ticks: &str) -> String {
    let daemon = CLOUD_IMPORTING
        .replace("@PLUGIN@", plugin)
        .replace("@TICKS@", ticks);
    frame(home, &[("develop", &[("daemon.afk", &daemon)])])
}

/// Starts a daemon under `home` reading its plugin index at `index`, and waits for its control
/// socket.
fn start_daemon_indexed(home: &Path, index: &str) -> Daemon {
    start_daemon_with_env(home, &[("AFKD_PLUGIN_INDEX_URL", index)])
}

/// The `cloud` block of the daemon's `status.json` under `home`.
///
/// Waits for the daemon's first write of the file, so a missing file is never read as a settled
/// `null` block. The write is atomic: once the file exists it parses.
fn cloud_block(home: &Path) -> serde_json::Value {
    let path = state_dir(home).join("status.json");
    assert!(
        wait_for(&path, BUDGET),
        "the daemon never wrote status.json"
    );
    let text = fs::read_to_string(&path).expect("read status.json");
    let status: serde_json::Value = serde_json::from_str(&text).expect("status.json parses");
    status["cloud"].clone()
}

/// The version the installed plugin `name`'s manifest under `home` declares.
fn installed_version(home: &Path, name: &str) -> Option<String> {
    let manifest = fs::read_to_string(manifest_path(home, name)).ok()?;
    manifest
        .lines()
        .find_map(|line| line.strip_prefix("version = "))
        .map(|version| version.trim_matches('"').to_owned())
}

/// What `afk cloud` prints under `home`: the stand-in has no route for the identity request and
/// answers it `[]`, which names no machine, so its rows are the ones a server that cannot be asked
/// leaves.
fn cloud_rows(home: &Path) -> String {
    let out = run_subcommand_args_with_env(
        home,
        &["cloud"],
        &[("NO_PROXY", "127.0.0.1"), ("no_proxy", "127.0.0.1")],
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The last report the machine sent `server`, as JSON; `null` before any.
fn last_report(server: &CloudLink) -> serde_json::Value {
    server.problems().pop().unwrap_or_default()
}

#[test]
fn a_save_importing_a_plugin_no_machine_has_installs_it_and_runs_it() {
    if !git_available() {
        eprintln!("SKIP: git is not on PATH");
        return;
    }
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let home = joined_home(server.base_url());
    let sources = tempfile::tempdir().expect("a sources dir");
    let jobs = pack_source(sources.path(), home.path(), "jobs", "1.2.0", "pack-ticks");
    let index = serve_index(&index_listing(&[("@acme/jobs", &jobs)]));
    server.set(&frame(
        home.path(),
        &[(
            "develop",
            &[("daemon.afk", CLOUD_DAEMON), ("jobs/jobs.afk", CLOUD_JOBS)],
        )],
    ));
    let daemon = start_daemon_indexed(home.path(), &index.url);
    eventually_logged(home.path(), "the configuration runs", || {
        !lines(home.path(), "cloud-ticks").is_empty()
    });

    // A save importing a plugin this machine lacks: it is installed, then the save runs.
    server.set(&importing(home.path(), "@acme/jobs", "cloud-ticks"));
    eventually_logged(home.path(), "the plugin's service runs", || {
        lines(home.path(), "pack-ticks").len() >= 2
    });
    assert_eq!(lines(home.path(), "pack-ticks")[0], "パック");
    let listed = run_subcommand_args(home.path(), &["plugins"]);
    let listed = String::from_utf8_lossy(&listed.stdout).into_owned();
    assert!(listed.contains("@acme/jobs"), "{listed}");
    assert_eq!(index.hits(), 1, "one lookup for one missing plugin");
    let log_text = log(home.path());
    for line in [
        "cloud: develop imports @acme/jobs, which is not installed; installing it",
        "cloud: installed @acme/jobs 1.2.0",
    ] {
        assert!(log_text.contains(line), "no `{line}` in\n{log_text}");
    }

    // The source moves on, and a later save imports the plugin still: the one installed is
    // left as it is, and the index is not asked again.
    fs::write(
        jobs.join("afkd-plugin.toml"),
        pack_manifest("jobs", "1.3.0"),
    )
    .expect("bump the pack");
    git_commit(&jobs, "1.3.0");
    server.set(&importing(home.path(), "@acme/jobs", "cloud-ticks-2"));
    eventually_logged(home.path(), "the later save runs", || {
        !lines(home.path(), "cloud-ticks-2").is_empty()
    });
    assert_eq!(index.hits(), 1, "an installed plugin is not fetched again");
    assert_eq!(
        installed_version(home.path(), "@acme/jobs").as_deref(),
        Some("1.2.0")
    );

    drain(daemon);
    assert_eq!(
        files_holding(home.path(), MARKER),
        Vec::<PathBuf>::new(),
        "a configuration file reached the disk"
    );
}

#[test]
fn a_machine_joining_a_configuration_whose_plugin_it_lacks_installs_it_first() {
    if !git_available() {
        eprintln!("SKIP: git is not on PATH");
        return;
    }
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let home = joined_home(server.base_url());
    let sources = tempfile::tempdir().expect("a sources dir");
    let jobs = pack_source(sources.path(), home.path(), "jobs", "1.2.0", "pack-ticks");
    let index = serve_index(&index_listing(&[("@acme/jobs", &jobs)]));
    // The very first frame the machine is sent imports the plugin.
    server.set(&importing(home.path(), "@acme/jobs", "cloud-ticks"));
    let daemon = start_daemon_indexed(home.path(), &index.url);

    eventually_logged(home.path(), "the plugin's service runs", || {
        !lines(home.path(), "pack-ticks").is_empty()
    });
    eventually_logged(home.path(), "the configuration's own service runs", || {
        !lines(home.path(), "cloud-ticks").is_empty()
    });
    assert_eq!(index.hits(), 1);
    let log_text = log(home.path());
    for line in [
        "cloud: develop imports @acme/jobs, which is not installed; installing it",
        "cloud: installed @acme/jobs 1.2.0",
    ] {
        assert!(log_text.contains(line), "no `{line}` in\n{log_text}");
    }
    eventually_logged(home.path(), "afk cloud names the configuration", || {
        cloud_rows(home.path()).contains("\nDaemon        runs develop  1 machine live\n")
    });
    drain(daemon);
}

/// A configuration importing the poller plugin `@acme/inbox`, whose `crew` is a pool of up to two
/// on every machine. Each run writes its copy's `run.instance` to `started`, then waits for the
/// file `gate`, so the base stays busy and the pool mints a second copy.
const CLOUD_POOL_ON_PLUGIN: &str = r#"import "afkd"

import "@acme/inbox"

// @MARKER@ — a pool on an installed plugin's trigger
crew :: service(inbox) {
  dir       "@HOME@/watched"
  every     100ms
  instances on({ "*": n(2) })
  work_dir  "@HOME@"

  on_run proc(run: afkd.Run, item: inbox.Item) {
    $ sh -c "echo #{run.instance} >> started; while [ ! -f gate ]; do sleep 0.05; done"
  }
}
"#;

#[test]
fn a_pool_grows_on_a_plugin_a_save_installed_after_the_daemon_started() {
    if !git_available() || !python3_available() {
        eprintln!("SKIP: git or python3 is not on PATH");
        return;
    }
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let home = joined_home(server.base_url());
    let sources = tempfile::tempdir().expect("a sources dir");
    let inbox = sources.path().join("inbox");
    write_poller_plugin(&inbox, "@acme/inbox", Duration::from_millis(50));
    git_repo(&inbox);
    let index = serve_index(&index_listing(&[("@acme/inbox", &inbox)]));
    fs::create_dir_all(home.path().join("watched")).expect("mk the watched dir");
    fs::write(home.path().join("watched").join("one.md"), "# one\n").expect("drop an item");

    // The daemon boots on a configuration that does not import the plugin.
    server.set(&frame(
        home.path(),
        &[(
            "develop",
            &[("daemon.afk", CLOUD_DAEMON), ("jobs/jobs.afk", CLOUD_JOBS)],
        )],
    ));
    let daemon = start_daemon_indexed(home.path(), &index.url);
    eventually_logged(home.path(), "the configuration runs", || {
        !lines(home.path(), "cloud-ticks").is_empty()
    });

    // A save importing it: the machine installs the plugin, and the pool on its trigger grows.
    server.set(&frame(
        home.path(),
        &[("develop", &[("daemon.afk", CLOUD_POOL_ON_PLUGIN)])],
    ));
    eventually_logged(home.path(), "both copies run", || {
        let started = lines(home.path(), "started");
        started.contains(&"0".to_owned()) && started.contains(&"1".to_owned())
    });
    let log_text = log(home.path());
    assert!(
        log_text.contains("cloud: installed @acme/inbox"),
        "{log_text}"
    );
    assert!(!log_text.contains("spawn failed"), "{log_text}");

    fs::write(home.path().join("gate"), "").expect("open the gate");
    drain(daemon);
}

#[test]
fn a_plugin_that_cannot_be_fetched_is_named_and_the_config_before_keeps_running() {
    if !git_available() {
        eprintln!("SKIP: git is not on PATH");
        return;
    }
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let home = joined_home(server.base_url());
    let sources = tempfile::tempdir().expect("a sources dir");
    let jobs = pack_source(sources.path(), home.path(), "jobs", "1.2.0", "pack-ticks");
    let notes = pack_source(sources.path(), home.path(), "notes", "0.4.0", "notes-ticks");
    // The index lists `@acme/jobs` alone.
    let first = serve_index(&index_listing(&[("@acme/jobs", &jobs)]));
    server.set(&frame(
        home.path(),
        &[(
            "develop",
            &[("daemon.afk", CLOUD_DAEMON), ("jobs/jobs.afk", CLOUD_JOBS)],
        )],
    ));
    let daemon = start_daemon_indexed(home.path(), &first.url);
    eventually_logged(home.path(), "the configuration runs", || {
        !lines(home.path(), "cloud-ticks").is_empty()
    });

    // A save imports `@acme/notes`, which the index does not list: the save is refused, named
    // with the plugin, and the config before it runs on.
    server.set(&importing(home.path(), "@acme/notes", "cloud-ticks-2"));
    let fault = format!(
        "develop's last save does not run, so it keeps running the one before: plugin \
         `@acme/notes` could not be installed: no plugin named `@acme/notes` is listed in the \
         index at {}",
        first.url
    );
    eventually_logged(home.path(), "status.json names the fault", || {
        cloud_block(home.path())["fault"] == fault.as_str()
    });
    let before = lines(home.path(), "cloud-ticks").len();
    eventually_logged(home.path(), "the config before keeps running", || {
        lines(home.path(), "cloud-ticks").len() > before + 1
    });
    assert!(
        lines(home.path(), "cloud-ticks-2").is_empty(),
        "the save ran"
    );
    assert!(
        log(home.path()).contains(&format!("cloud: {fault}")),
        "{}",
        log(home.path())
    );
    eventually_logged(home.path(), "afk cloud names the fault", || {
        cloud_rows(home.path()).contains(&format!(
            "\nDaemon        runs develop  1 machine live; {fault}\n"
        ))
    });
    // The server is told the plugin's refusal, as the line status.json holds says it, for the
    // machine's row, and status.json lists the same problems.
    let refusal = format!(
        "plugin `@acme/notes` could not be installed: no plugin named `@acme/notes` is listed in \
         the index at {}",
        first.url
    );
    eventually_logged(home.path(), "the server is told the plugin", || {
        last_report(&server)["problems"][0]["kind"] == "plugin"
    });
    let report = last_report(&server);
    assert_eq!(
        report["problems"].as_array().map(Vec::len),
        Some(1),
        "{report}"
    );
    let problem = &report["problems"][0];
    assert_eq!(problem["what"], "A plugin of develop cannot be installed");
    assert_eq!(problem["configuration"], "develop");
    assert_eq!(
        problem["lines"],
        serde_json::json!([refusal, "It keeps running the save before."])
    );
    assert!(fault.ends_with(&refusal), "{fault}");
    eventually_logged(home.path(), "status.json lists the same problems", || {
        cloud_block(home.path())["problems"] == report["problems"]
    });
    eventually_logged(home.path(), "afk cloud lists the problem", || {
        cloud_rows(home.path()).contains(&format!(
            "\nProblems, newest first:\n  {}  A plugin of develop cannot be installed\n    \
             {refusal}\n    It keeps running the save before.\n",
            minute_of(problem)
        ))
    });
    drain(daemon);

    // Restarted, against an index that lists it, the machine is sent the same configuration
    // and installs the plugin.
    let second = serve_index(&index_listing(&[
        ("@acme/jobs", &jobs),
        ("@acme/notes", &notes),
    ]));
    let daemon = start_daemon_indexed(home.path(), &second.url);
    eventually_logged(home.path(), "the plugin's service runs", || {
        !lines(home.path(), "notes-ticks").is_empty()
    });
    eventually_logged(home.path(), "the save runs", || {
        !lines(home.path(), "cloud-ticks-2").is_empty()
    });
    assert_eq!(second.hits(), 1);
    eventually_logged(home.path(), "the fault is gone", || {
        cloud_block(home.path())["fault"].is_null()
    });
    eventually_logged(home.path(), "the server is told it is gone", || {
        last_report(&server) == serde_json::json!({ "problems": [] })
    });
    drain(daemon);
}

#[test]
fn an_unpaid_frame_removes_the_plugin_it_installed_and_a_paid_one_installs_it_again() {
    if !git_available() {
        eprintln!("SKIP: git is not on PATH");
        return;
    }
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let home = joined_home(server.base_url());
    let sources = tempfile::tempdir().expect("a sources dir");
    let jobs = pack_source(sources.path(), home.path(), "jobs", "1.2.0", "pack-ticks");
    let index = serve_index(&index_listing(&[("@acme/jobs", &jobs)]));
    let develop = importing(home.path(), "@acme/jobs", "cloud-ticks");
    server.set(&develop);
    let daemon = start_daemon_indexed(home.path(), &index.url);
    eventually_logged(home.path(), "the plugin's service runs", || {
        !lines(home.path(), "pack-ticks").is_empty()
    });
    assert_eq!(
        installed_version(home.path(), "@acme/jobs").as_deref(),
        Some("1.2.0")
    );

    // Not paid for: once the configuration's runs end, the plugin installed for it goes.
    server.set(UNPAID);
    eventually_logged(
        home.path(),
        "the plugin is removed and the daemon says so",
        || {
            installed_version(home.path(), "@acme/jobs").is_none()
                && log(home.path())
                    .contains("cloud: removed @acme/jobs, installed for acme's configurations")
        },
    );
    assert!(
        status_names(home.path()).is_empty(),
        "the plugin went before its service"
    );
    let ticks = lines(home.path(), "pack-ticks").len();
    std::thread::sleep(QUIET);
    assert_eq!(
        lines(home.path(), "pack-ticks").len(),
        ticks,
        "the plugin's service ran while the organization was not paid for"
    );
    let listed = run_subcommand_args(home.path(), &["plugins"]);
    let listed = String::from_utf8_lossy(&listed.stdout).into_owned();
    assert!(!listed.contains("@acme/jobs"), "{listed}");

    // Paid again: the plugin is fetched anew, and its service runs again.
    server.set(&develop);
    eventually_logged(home.path(), "the plugin's service runs again", || {
        lines(home.path(), "pack-ticks").len() > ticks
    });
    assert_eq!(index.hits(), 2, "the removed plugin was looked up again");
    assert_eq!(
        installed_version(home.path(), "@acme/jobs").as_deref(),
        Some("1.2.0")
    );
    drain(daemon);
}

#[test]
fn an_unpaid_frame_after_a_restart_removes_the_plugin_installed_for_the_organization_and_keeps_the_operators(
) {
    if !git_available() {
        eprintln!("SKIP: git is not on PATH");
        return;
    }
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let home = joined_home(server.base_url());
    let sources = tempfile::tempdir().expect("a sources dir");
    let jobs = pack_source(sources.path(), home.path(), "jobs", "1.2.0", "pack-ticks");
    let notes = pack_source(sources.path(), home.path(), "notes", "0.4.0", "notes-ticks");
    let pack = notes.join("notes.afk");
    let text = fs::read_to_string(&pack).expect("read the notes pack");
    fs::write(&pack, text.replace("packer ::", "noter ::")).expect("rename its service");
    let index = serve_index(&index_listing(&[("@acme/jobs", &jobs)]));

    // The operator installs one of the two plugins the configuration imports by hand.
    let installed = run_subcommand_args(
        home.path(),
        &["install", notes.to_str().expect("a UTF-8 path")],
    );
    assert_eq!(
        installed.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&installed.stderr)
    );
    let develop = CLOUD_IMPORTING
        .replace(
            "import \"@PLUGIN@\"",
            "import \"@acme/jobs\"\nimport \"@acme/notes\"",
        )
        .replace("@TICKS@", "cloud-ticks");
    server.set(&frame(
        home.path(),
        &[("develop", &[("daemon.afk", &develop)])],
    ));
    let daemon = start_daemon_indexed(home.path(), &index.url);
    eventually_logged(home.path(), "both plugins' services run", || {
        !lines(home.path(), "pack-ticks").is_empty()
            && !lines(home.path(), "notes-ticks").is_empty()
    });
    assert_eq!(index.hits(), 1, "only the missing plugin is looked up");
    let log_text = log(home.path());
    let installing = "cloud: develop imports @acme/jobs, which is not installed; installing it";
    assert!(log_text.contains(installing), "{log_text}");
    let mark = |name: &str| {
        plugins_root(home.path())
            .join(name)
            .join(afkd_plugin_host::install::INSTALLED_FOR_FILENAME)
    };
    assert_eq!(
        fs::read_to_string(mark("@acme/jobs")).expect("the daemon's install is marked"),
        "acme\n"
    );
    assert!(
        !mark("@acme/notes").exists(),
        "the operator's install is marked"
    );

    // A new daemon process finds the plugin installed, and runs it without fetching it again.
    drain(daemon);
    let ticks = lines(home.path(), "pack-ticks").len();
    let daemon = start_daemon_indexed(home.path(), &index.url);
    eventually_logged(home.path(), "the restarted daemon runs the plugin", || {
        lines(home.path(), "pack-ticks").len() > ticks
    });
    assert_eq!(index.hits(), 1, "an installed plugin is not fetched again");

    // Not paid for: the plugin an earlier process installed for the organization goes, and the
    // one the operator installed stays.
    server.set(UNPAID);
    eventually_logged(
        home.path(),
        "the plugin is removed and the daemon says so",
        || {
            installed_version(home.path(), "@acme/jobs").is_none()
                && log(home.path())
                    .contains("cloud: removed @acme/jobs, installed for acme's configurations")
        },
    );
    let log_text = log(home.path());
    assert_eq!(
        installed_version(home.path(), "@acme/notes").as_deref(),
        Some("0.4.0")
    );
    for line in ["removed @acme/notes", "@acme/notes could not be removed"] {
        assert!(!log_text.contains(line), "`{line}` in\n{log_text}");
    }
    let listed = run_subcommand_args(home.path(), &["plugins"]);
    let listed = String::from_utf8_lossy(&listed.stdout).into_owned();
    assert!(!listed.contains("@acme/jobs"), "{listed}");
    assert!(listed.contains("@acme/notes"), "{listed}");

    drain(daemon);
    assert_eq!(
        files_holding(home.path(), MARKER),
        Vec::<PathBuf>::new(),
        "a configuration file reached the disk"
    );
}

#[test]
fn a_daemon_on_its_own_files_never_installs_an_imported_plugin() {
    if !git_available() {
        eprintln!("SKIP: git is not on PATH");
        return;
    }
    let home = dir_with_config(NEUTRAL);
    let sources = tempfile::tempdir().expect("a sources dir");
    let jobs = pack_source(sources.path(), home.path(), "jobs", "1.2.0", "pack-ticks");
    let index = serve_index(&index_listing(&[("@acme/jobs", &jobs)]));
    let daemon = start_daemon_indexed(home.path(), &index.url);

    // The operator's own config imports a plugin that is not installed: the reload is refused,
    // and nothing asks the index.
    let own = NEUTRAL.replacen("\n\n", "\nimport \"@acme/jobs\"\n\n", 1);
    fs::write(daemon_afk(home.path()), &own).expect("import the plugin");
    let reload = run_subcommand_args(home.path(), &["reload"]);
    let err = String::from_utf8_lossy(&reload.stderr).into_owned();
    assert_eq!(reload.status.code(), Some(1), "{err}");
    assert!(
        err.contains("plugin \"@acme/jobs\" is not installed"),
        "{err}"
    );
    drain(daemon);

    // Started on that config, the daemon is refused the same way.
    let refused = spawn_headless_with_env(
        home.path(),
        &[],
        &[("AFKD_PLUGIN_INDEX_URL", index.url.as_str())],
    );
    let out = wait_or_kill(refused, BUDGET);
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_ne!(out.status.code(), Some(0), "{err}");
    assert!(
        err.contains("plugin \"@acme/jobs\" is not installed"),
        "{err}"
    );

    assert_eq!(index.hits(), 0, "a daemon on its own files asked the index");
    let placed = fs::read_dir(plugins_root(home.path())).map_or(0, Iterator::count);
    assert_eq!(placed, 0, "a plugin was placed");
    assert_eq!(
        lines(home.path(), "pack-ticks"),
        Vec::<String>::new(),
        "the plugin's service ran"
    );
}

// --- two machines joined for real, one by the link and one with a key ---

/// orbit's credential, as its server mints one at its join by the link.
const ORBIT: &str = "afk_machine_b3JiaXQtam9pbmVkLWJ5LXRoZS1saW5r";

/// nova's credential, as its server mints one at its join with a key.
const NOVA: &str = "afk_machine_bm92YS1qb2luZWQtd2l0aC1hLWtleQ";

/// The organization's join key nova joins with.
const JOIN_KEY: &str = "afk_join_c2VjcmV0LWtleS1mb3ItdHg0Ng";

/// What a server answers a machine it removed, or whose key it revoked.
const REMOVED: &str = r#"{"error":"this machine was removed from its organization, or the key it joined with was revoked"}"#;

/// Runs `afk cloud ARGS` under `home`, joining at `server`.
fn cloud_at(home: &Path, args: &[&str], server: &str) -> Output {
    let words: Vec<&str> = std::iter::once("cloud")
        .chain(args.iter().copied())
        .collect();
    run_subcommand_args_with_env(
        home,
        &words,
        &[
            ("AFKD_CLOUD_URL", server),
            ("NO_PROXY", "127.0.0.1"),
            ("no_proxy", "127.0.0.1"),
        ],
    )
}

/// What `afk cloud` under `home` prints, and its exit code.
fn cloud_said(home: &Path) -> (String, Option<i32>, String) {
    let out = run_subcommand_args_with_env(
        home,
        &["cloud"],
        &[("NO_PROXY", "127.0.0.1"), ("no_proxy", "127.0.0.1")],
    );
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        out.status.code(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// The service rows `afk status` lists under `home`, sorted.
fn sorted_status(home: &Path) -> Vec<String> {
    let mut names = status_names(home);
    names.sort();
    names
}

/// A configuration of one service, `solo`, which starts with the daemon: each run writes `solo`
/// to `copies`.
const CLOUD_SOLO: &str = r#"import "afkd"; import "svc:interval"

// @MARKER@ — 一つだけ
solo :: service(interval) {
  every    200ms
  work_dir "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo solo >> copies"
  }
}
"#;

#[test]
fn a_configuration_dropped_before_its_services_armed_leaves_nothing_listed() {
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let home = joined_home(server.base_url());
    server.set(&frame(
        home.path(),
        &[("develop", &[("daemon.afk", CLOUD_SOLO)])],
    ));
    // Each `Start` the machine sends the supervisor is held back half a second, as one can be on
    // a loaded machine, so the configuration is dropped before `solo` has armed on every run.
    let daemon = start_daemon_with_env(home.path(), &[("AFKD_TEST_START_DELAY_MS", "500")]);
    eventually_logged(home.path(), "afk status lists develop/solo", || {
        sorted_status(home.path()) == ["develop/solo"]
    });

    // The server sends no configuration: the share is dropped and nothing of it is listed, then
    // or after the start that was held back has landed.
    server.set(NO_CONFIGURATION);
    eventually_logged(home.path(), "the machine runs nothing", || {
        sorted_status(home.path()).is_empty()
    });
    let ran = lines(home.path(), "copies").len();
    std::thread::sleep(QUIET + Duration::from_secs(1));
    assert_eq!(
        sorted_status(home.path()),
        Vec::<String>::new(),
        "a service of the dropped configuration is listed again\n{}",
        log(home.path())
    );
    assert_eq!(
        lines(home.path(), "copies").len(),
        ran,
        "the dropped configuration's service ran on\n{}",
        log(home.path())
    );

    drain(daemon);
}

/// The instances of each configuration the last lines frame `server` was sent names.
fn lined(server: &CloudLink) -> BTreeMap<String, Vec<String>> {
    let Some(last) = server.lines().pop() else {
        return BTreeMap::new();
    };
    last["instances"]
        .as_object()
        .expect("a lines frame holds an object")
        .iter()
        .map(|(configuration, instances)| {
            let names = instances
                .as_object()
                .expect("a configuration's lines are an object")
                .keys()
                .cloned()
                .collect();
            (configuration.clone(), names)
        })
        .collect()
}

#[test]
fn two_machines_joined_by_the_link_and_by_a_key_run_their_configurations_from_the_server() {
    // Each machine has a server of its own, which answers its join and its question of who it
    // is, and sends it its place in `develop`; orbit is in `ops` too.
    let orbit_server = CloudLink::start(ORBIT, NO_CONFIGURATION);
    orbit_server.route(
        "POST",
        "/api/device/code",
        200,
        r#"{"device_code":"ZGV2aWNlLWNvZGU","user_code":"WDJB-MJHT","verification_uri":"{{BASE}}/device","verification_uri_complete":"{{BASE}}/device?code=WDJB-MJHT","expires_in":900,"interval":1}"#,
    );
    orbit_server.route(
        "POST",
        "/api/device/token",
        200,
        &format!(
            r#"{{"access_token":"{ORBIT}","token_type":"Bearer","organization":"acme","machine":"orbit"}}"#
        ),
    );
    orbit_server.route(
        "GET",
        "/api/machine",
        200,
        r#"{"organization":"acme","machine":"orbit","configurations":["develop","ops"]}"#,
    );
    orbit_server.route("DELETE", "/api/machine", 204, "");
    let nova_server = CloudLink::start(NOVA, NO_CONFIGURATION);
    nova_server.route(
        "POST",
        "/api/machines",
        201,
        &format!(r#"{{"credential":"{NOVA}","organization":"acme","machine":"nova"}}"#),
    );
    nova_server.route(
        "GET",
        "/api/machine",
        200,
        r#"{"organization":"acme","machine":"nova","configurations":["develop"]}"#,
    );
    let (orbit, nova) = (own_home(), own_home());
    let orbit_files = snapshot(&config_dir(orbit.path()));
    // ops's builder alone first, so it holds ops's lane of one before its tester asks for it.
    let ops = laned("ops", "");
    // Both are live in `develop`, which places each service on one of them.
    let live = ["orbit", "nova"];
    let (orbit_at, nova_at): (Placing<'_>, Placing<'_>) =
        (("orbit", &live, &[]), ("nova", &live, &[]));
    let orbit_frame = |develop: &str, ops: Option<&str>| {
        let develop_files = [("daemon.afk", develop)];
        let ops_files = ops.map(|ops| [("daemon.afk", ops)]);
        let mut configurations: Vec<Placed<'_>> = vec![("develop", orbit_at, &develop_files)];
        if let Some(ops_files) = &ops_files {
            configurations.push(("ops", ALONE, ops_files));
        }
        placed_frame(orbit.path(), &configurations)
    };
    let nova_frame = |develop: &str| {
        placed_frame(
            nova.path(),
            &[("develop", nova_at, &[("daemon.afk", develop)])],
        )
    };
    // Each runs of develop the services it wins.
    let (orbit_wins, nova_wins) = (won(&PLACED, "orbit", &live), won(&PLACED, "nova", &live));
    assert!(
        orbit_wins.iter().any(|copy| *copy != "triage") && !nova_wins.is_empty(),
        "the fixture wants orbit to win a build and nova a service: {orbit_wins:?}, \
         {nova_wins:?}"
    );
    let (orbit_develop, nova_develop) = (in_develop(&orbit_wins), in_develop(&nova_wins));
    let mut orbit_runs = orbit_develop.clone();
    orbit_runs.push("ops/builder".to_owned());
    orbit_server.set(&orbit_frame(CLOUD_SPREAD, Some(&ops)));
    nova_server.set(&nova_frame(CLOUD_SPREAD));

    // Both run their own files until they join.
    let orbit_daemon = start_daemon(orbit.path());
    let mut nova_daemon = start_daemon(nova.path());
    for home in [&orbit, &nova] {
        eventually_logged(home.path(), "the machine's own ticker runs", || {
            !lines(home.path(), "ticks").is_empty()
        });
    }

    // orbit joins by the link, nova with a key, each at its server; each daemon stops its own
    // services and links.
    let base = orbit_server.base_url();
    let joined = cloud_at(orbit.path(), &["join"], base);
    let said = String::from_utf8_lossy(&joined.stdout);
    assert_eq!(joined.status.code(), Some(0), "{said}");
    assert!(
        said.contains(&format!(
            "{base}/device?code=WDJB-MJHT\nCheck that the page shows the code WDJB-MJHT. Waiting…\norbit joined acme."
        )),
        "{said}"
    );
    let asked: Vec<String> = orbit_server
        .requests()
        .iter()
        .map(|request| request.path().to_owned())
        .collect();
    assert_eq!(asked, ["/api/device/code", "/api/device/token"]);
    let joined = cloud_at(
        nova.path(),
        &["join", "--key", JOIN_KEY],
        nova_server.base_url(),
    );
    let said = String::from_utf8_lossy(&joined.stdout);
    assert_eq!(joined.status.code(), Some(0), "{said}");
    assert!(said.starts_with("nova joined acme."), "{said}");
    let key_join = &nova_server.requests()[0];
    assert_eq!(
        (key_join.path(), key_join.header("authorization")),
        ("/api/machines", Some(format!("Bearer {JOIN_KEY}").as_str()))
    );

    // Each runs the copies of develop it wins from memory, orbit beside them ops.
    eventually_logged(orbit.path(), "orbit runs its copies and ops", || {
        sorted_status(orbit.path()) == orbit_runs
    });
    eventually_logged(nova.path(), "nova runs its copies", || {
        sorted_status(nova.path()) == nova_develop
    });
    for (home, wins) in [(&orbit, &orbit_wins), (&nova, &nova_wins)] {
        eventually_logged(home.path(), "its copies run", || {
            let copies = lines(home.path(), "copies");
            wins.iter().all(|copy| match *copy {
                "triage" => !lines(home.path(), "triage-ticks").is_empty(),
                build => copies.iter().any(|line| line == build),
            })
        });
    }
    let own_ticks: Vec<usize> = [&orbit, &nova]
        .iter()
        .map(|home| lines(home.path(), "ticks").len())
        .collect();

    // `afk cloud` names the organization, the configurations the server says it is in, and the
    // count of live machines of each its daemon runs.
    for (home, configurations, runs) in [
        (
            &orbit,
            "develop, ops",
            "runs develop  2 machines live, ops  1 machine live",
        ),
        (&nova, "develop", "runs develop  2 machines live"),
    ] {
        eventually_logged(home.path(), "afk cloud names what it runs", || {
            let (rows, code, _) = cloud_said(home.path());
            code == Some(0)
                && rows.contains("Organization    acme\n")
                && rows.contains(&format!("Configurations  {configurations}\n"))
                && rows.contains(&format!("Daemon          {runs}\n"))
        });
    }

    // Each instance's line names its machine: each server is sent its own machine's lines, and
    // no other's.
    let named = |wins: &[&str]| wins.iter().map(ToString::to_string).collect::<Vec<_>>();
    eventually("orbit's lines name its instances", || {
        lined(&orbit_server)
            == BTreeMap::from([
                ("develop".to_owned(), named(&orbit_wins)),
                ("ops".to_owned(), vec!["builder".to_owned()]),
            ])
    });
    eventually("nova's lines name its instances", || {
        lined(&nova_server) == BTreeMap::from([("develop".to_owned(), named(&nova_wins))])
    });

    // ops's builder holds its lane until the file `gate` is there.
    eventually_logged(orbit.path(), "ops's builder runs", || {
        runs_of(orbit.path(), "ops/builder") == 1
    });

    // A save in ops, which adds its tester, reaches orbit alone: orbit reloads ops, develop runs
    // on unread, and nova reloads nothing.
    let (orbit_log, nova_log) = (log(orbit.path()).len(), log(nova.path()).len());
    let saved_ops = laned("ops", LANED_TESTER);
    orbit_server.set(&orbit_frame(CLOUD_SPREAD, Some(&saved_ops)));
    // On orbit each configuration's queues hold its own runs: ops's tester waits on its lane of
    // one while its builder runs, and develop's copies run on beside them.
    eventually_logged(orbit.path(), "ops's tester waits for its lane", || {
        let row = status_row(orbit.path(), "ops/tester");
        row.contains("queued") && row.contains("ops/heavy")
    });
    assert_eq!(runs_of(orbit.path(), "ops/builder"), 1);
    assert_eq!(runs_of(orbit.path(), "ops/tester"), 0);
    let copies = lines(orbit.path(), "copies").len();
    eventually_logged(orbit.path(), "develop runs beside ops", || {
        lines(orbit.path(), "copies").len() > copies + 2
    });
    eventually("orbit's line says the tester waits", || {
        server_waits(&orbit_server, "ops", "tester")
    });
    let since = log_since(orbit.path(), orbit_log);
    assert!(since.contains("reload: configuration ops: "), "{since}");
    assert!(
        !since.contains("reload: configuration develop: "),
        "{since}"
    );
    let since = log_since(nova.path(), nova_log);
    assert!(!since.contains("reload: "), "nova reloaded: {since}");
    // A save in develop reaches both.
    let saved_develop = format!("{CLOUD_SPREAD}// 保存した\n");
    orbit_server.set(&orbit_frame(&saved_develop, Some(&saved_ops)));
    nova_server.set(&nova_frame(&saved_develop));
    for (home, from) in [(&orbit, orbit_log), (&nova, nova_log)] {
        eventually_logged(home.path(), "the develop save reloads it", || {
            log_since(home.path(), from).contains("reload: configuration develop: ")
        });
    }

    // Taken out of ops while ops's builder runs, orbit lets the run finish, then drops ops, and
    // runs develop on. The waiting tester stops at once, and a stopped orphan leaves the list.
    // Whether its stop lands before the reload sees it removed or after, it is dropped and
    // logged, only the reason differs.
    orbit_server.set(&orbit_frame(&saved_develop, None));
    eventually_logged(orbit.path(), "ops drains", || {
        log(orbit.path()).contains("service ops/tester: dropped (")
    });
    assert_eq!(
        status_row(orbit.path(), "ops/tester"),
        "",
        "the stopped tester is no longer listed"
    );
    assert!(
        status_row(orbit.path(), "ops/builder").contains("stopping"),
        "ops's builder finishes its run as it stops: {}",
        status_row(orbit.path(), "ops/builder")
    );
    fs::write(orbit.path().join("gate"), "").expect("open ops's gate");
    eventually_logged(orbit.path(), "ops goes once its run finished", || {
        sorted_status(orbit.path()) == orbit_develop
    });
    assert_eq!(
        runs_of(orbit.path(), "ops/tester"),
        0,
        "ops started nothing more"
    );
    let copies = lines(orbit.path(), "copies").len();
    eventually_logged(orbit.path(), "develop runs on", || {
        lines(orbit.path(), "copies").len() > copies
    });

    // A restarted machine fetches its configs again.
    let upgrades = nova_server.upgrades();
    drain(nova_daemon);
    nova_daemon = start_daemon(nova.path());
    eventually_logged(
        nova.path(),
        "the restarted nova runs its copies again",
        || nova_server.upgrades() > upgrades && sorted_status(nova.path()) == nova_develop,
    );
    // One that cannot reach its server runs nothing and says so, and runs again once it can.
    nova_server.unreachable(true);
    drain(nova_daemon);
    nova_daemon = start_daemon(nova.path());
    eventually_logged(nova.path(), "nova waits for its server", || {
        cloud_block(nova.path())["link"] == "waiting"
    });
    std::thread::sleep(QUIET);
    assert_eq!(sorted_status(nova.path()), Vec::<String>::new());
    let (rows, code, said) = cloud_said(nova.path());
    assert_eq!(code, Some(1), "{rows}{said}");
    assert!(
        rows.contains(&format!("waiting for {}", nova_server.base_url()))
            && rows.contains("): it runs nothing\n"),
        "{rows}"
    );
    nova_server.unreachable(false);
    eventually_logged(nova.path(), "nova runs once it reaches its server", || {
        sorted_status(nova.path()) == nova_develop
    });

    // A machine in no configuration runs nothing and says so.
    nova_server.set(NO_CONFIGURATION);
    eventually_logged(nova.path(), "nova runs nothing", || {
        sorted_status(nova.path()).is_empty()
    });
    eventually_logged(nova.path(), "afk cloud says nova is in none", || {
        cloud_said(nova.path())
            .0
            .contains("Daemon          in no configuration: it runs nothing\n")
    });

    // No file of a configuration's config was written on either machine, and neither ran its
    // own files while joined.
    for (home, ticks) in [&orbit, &nova].iter().zip(&own_ticks) {
        assert_eq!(files_holding(home.path(), MARKER), Vec::<PathBuf>::new());
        assert_eq!(
            lines(home.path(), "ticks").len(),
            *ticks,
            "it ran its own files"
        );
    }

    // orbit leaves: it tells its server, and runs its own files again, as they were.
    let left = cloud_at(orbit.path(), &["leave"], orbit_server.base_url());
    let said = String::from_utf8_lossy(&left.stdout);
    assert_eq!(left.status.code(), Some(0), "{said}");
    assert!(said.starts_with("orbit left acme"), "{said}");
    let leave = orbit_server.requests().pop().expect("a request");
    assert_eq!(
        (
            leave.method.as_str(),
            leave.path(),
            leave.header("authorization")
        ),
        (
            "DELETE",
            "/api/machine",
            Some(format!("Bearer {ORBIT}").as_str())
        )
    );
    eventually_logged(orbit.path(), "orbit's own ticker runs again", || {
        lines(orbit.path(), "ticks").len() > own_ticks[0]
    });

    // nova removed on its server is refused, runs nothing, and says so.
    nova_server.route("GET", "/api/machine", 401, REMOVED);
    nova_server.remove();
    eventually_logged(nova.path(), "nova's credential is refused", || {
        cloud_block(nova.path())["link"] == "refused"
    });
    assert_eq!(sorted_status(nova.path()), Vec::<String>::new());
    let (_, code, said) = cloud_said(nova.path());
    assert_eq!(code, Some(1));
    assert!(said.contains("nova was removed from acme"), "{said}");

    drain(orbit_daemon);
    drain(nova_daemon);
    assert_eq!(
        snapshot(&config_dir(orbit.path())),
        orbit_files,
        "orbit's own files are as they were"
    );
}

/// Whether the last lines frame `server` was sent says `configuration`'s `instance` waits.
fn server_waits(server: &CloudLink, configuration: &str, instance: &str) -> bool {
    server
        .lines()
        .last()
        .is_some_and(|frame| frame["instances"][configuration][instance]["state"] == "waiting")
}

/// A configuration's `jobs` package whose `writer` writes a line to `@CONF@-words` each run, and
/// one to `@CONF@-starts` each time it is armed.
const ARMED_JOBS: &str = r#"import "afkd"; import "svc:interval"

// @MARKER@ — 書き手
writer :: service(interval) {
  every    300ms
  work_dir "@HOME@"

  on_start proc() {
    $ sh -c "echo 起動 >> @CONF@-starts"
  }

  on_run proc(run: afkd.Run) {
    $ sh -c "echo ジョブ >> @CONF@-words"
  }
}
"#;

/// A configuration's `daemon.afk` that is its `jobs` package alone.
const JOBS_ALONE: &str = r#"import "jobs"

// @MARKER@ — 運用
"#;

/// The link's id of the server's calls in these tests, a link's UUID as the server mints them;
/// a call's id is this, a colon and its number.
const LINK_ID: &str = "5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f";

/// The service frame of the `n`th call, asking for `verb` of `configuration`'s `name`.
fn service_frame(n: u32, configuration: &str, name: &str, verb: &str) -> String {
    format!(
        r#"{{"service":{{"id":"{LINK_ID}:{n}","configuration":"{configuration}","name":"{name}","verb":"{verb}"}}}}"#
    )
}

/// The answer `server` was sent to the `n`th call, once it came, the daemon log under `home`
/// shown if it never does.
fn answer_to(home: &Path, server: &CloudLink, n: u32) -> serde_json::Value {
    let id = format!("{LINK_ID}:{n}");
    let find = || {
        server
            .answers()
            .into_iter()
            .find(|frame| frame["answer"]["id"] == id.as_str())
    };
    eventually_logged(home, &format!("an answer to {id}"), || find().is_some());
    find().expect("the answer")
}

/// The answer to the `n`th call that says `key`, `done` or `refused`, with `line`.
fn answered(n: u32, key: &str, line: &str) -> serde_json::Value {
    let mut said = serde_json::Map::new();
    said.insert("id".to_owned(), format!("{LINK_ID}:{n}").into());
    said.insert(key.to_owned(), line.into());
    serde_json::json!({ "answer": said })
}

#[test]
fn the_server_stops_starts_and_restarts_one_configurations_service_alone() {
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let dir = joined_home(server.base_url());
    let home = dir.path();
    let (develop_jobs, ops_jobs) = (
        ARMED_JOBS.replace("@CONF@", "develop"),
        ARMED_JOBS.replace("@CONF@", "ops"),
    );
    server.set(&frame(
        home,
        &[
            (
                "develop",
                &[
                    ("daemon.afk", CLOUD_DAEMON),
                    ("jobs/jobs.afk", &develop_jobs),
                ],
            ),
            (
                "ops",
                &[("daemon.afk", JOBS_ALONE), ("jobs/jobs.afk", &ops_jobs)],
            ),
        ],
    ));
    let daemon = start_daemon(home);
    eventually_logged(home, "both writers and the ticker run", || {
        ["develop-words", "ops-words", "cloud-ticks"]
            .iter()
            .all(|name| lines(home, name).len() >= 2)
    });
    assert_eq!(
        server.reads(),
        [Some(
            "service, queue_capacity, plugin_update, unpooled".to_owned()
        )],
        "the upgrade names the frames this afkd reads"
    );
    assert_eq!(lines(home, "develop-starts"), ["起動"]);
    assert_eq!(lines(home, "ops-starts"), ["起動"]);

    // A stop of `develop`'s writer parks it alone: `ops`'s writer and `develop`'s ticker run on.
    server.push(&service_frame(1, "develop", "jobs.writer", "stop"));
    assert_eq!(answer_to(home, &server, 1), answered(1, "done", "stopped"));
    eventually_logged(home, "develop's writer reads stopped", || {
        status_row(home, "develop/jobs.writer").contains(" stopped")
    });
    let (words, ops, ticks) = (
        lines(home, "develop-words").len(),
        lines(home, "ops-words").len(),
        lines(home, "cloud-ticks").len(),
    );
    std::thread::sleep(QUIET);
    assert_eq!(
        lines(home, "develop-words").len(),
        words,
        "the stopped writer ran"
    );
    eventually_logged(home, "ops's writer and develop's ticker run on", || {
        lines(home, "ops-words").len() > ops && lines(home, "cloud-ticks").len() > ticks
    });
    assert!(
        !status_row(home, "ops/jobs.writer").contains("stopped"),
        "{}",
        status_row(home, "ops/jobs.writer")
    );

    // A start arms it again: its `on_start` runs, and it writes again.
    server.push(&service_frame(2, "develop", "jobs.writer", "start"));
    assert_eq!(answer_to(home, &server, 2), answered(2, "done", "armed"));
    eventually_logged(home, "develop's writer writes again", || {
        lines(home, "develop-words").len() > words
    });
    assert_eq!(lines(home, "develop-starts"), ["起動", "起動"]);

    // A restart arms it once more, and leaves `ops`'s writer as it was.
    server.push(&service_frame(3, "develop", "jobs.writer", "restart"));
    assert_eq!(
        answer_to(home, &server, 3),
        answered(3, "done", "restarted")
    );
    // A restart is answered once the service is armed again, before its `on_start` has run.
    eventually_logged(home, "develop's writer ran on_start again", || {
        lines(home, "develop-starts").len() == 3
    });
    assert_eq!(lines(home, "develop-starts"), ["起動", "起動", "起動"]);
    assert_eq!(
        lines(home, "ops-starts"),
        ["起動"],
        "ops's writer restarted"
    );
    let words = lines(home, "develop-words").len();
    eventually_logged(home, "develop's writer writes on", || {
        lines(home, "develop-words").len() > words
    });

    // A configuration this machine does not run, and a service it runs no copy of, are refused,
    // and nothing stops.
    server.push(&service_frame(4, "nightly", "jobs.writer", "stop"));
    assert_eq!(
        answer_to(home, &server, 4),
        answered(4, "refused", "this machine does not run nightly")
    );
    server.push(&service_frame(5, "develop", "wrtier", "stop"));
    assert_eq!(
        answer_to(home, &server, 5),
        answered(
            5,
            "refused",
            "this machine runs no copy of develop's wrtier"
        )
    );
    let (words, ops) = (
        lines(home, "develop-words").len(),
        lines(home, "ops-words").len(),
    );
    eventually_logged(home, "both writers write on", || {
        lines(home, "develop-words").len() > words && lines(home, "ops-words").len() > ops
    });

    assert_eq!(server.upgrades(), 1, "a call dropped the link");
    let said = log(home);
    let asks = |verb: &str, of: &str| format!("cloud: {} asks to {verb} {of}", server.base_url());
    for line in [
        asks("stop", "develop's jobs.writer"),
        asks("start", "develop's jobs.writer"),
        asks("restart", "develop's jobs.writer"),
        asks("stop", "nightly's jobs.writer"),
        asks("stop", "develop's wrtier"),
    ] {
        assert!(said.contains(&line), "no {line:?} in\n{said}");
    }
    drain(daemon);
}

/// A frame of a kind this afkd does not read, as a later server might send one: the tail of an
/// instance's log.
const TAIL_LOG: &str = r#"{"tail_log":{"id":"5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f:2","configuration":"develop","instance":"jobs.writer"}}"#;

#[test]
fn a_frame_the_daemon_does_not_read_keeps_its_link() {
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let dir = joined_home(server.base_url());
    let home = dir.path();
    server.set(&frame(
        home,
        &[(
            "develop",
            &[("daemon.afk", CLOUD_DAEMON), ("jobs/jobs.afk", CLOUD_JOBS)],
        )],
    ));
    let daemon = start_daemon(home);
    eventually_logged(home, "the configuration runs", || {
        lines(home, "cloud-ticks").len() >= 2
    });

    server.push(TAIL_LOG);
    let ticks = lines(home, "cloud-ticks").len();
    std::thread::sleep(QUIET);
    assert_eq!(server.upgrades(), 1, "the frame dropped the link");
    eventually_logged(home, "the frame is passed over", || {
        log(home).contains(&format!(
            "cloud: {} sent a frame this daemon passes over (tail_log)",
            server.base_url()
        ))
    });
    eventually_logged(home, "the configuration runs on", || {
        lines(home, "cloud-ticks").len() > ticks
    });

    // A call after it is answered on the same link.
    server.push(&service_frame(3, "develop", "jobs.writer", "stop"));
    assert_eq!(answer_to(home, &server, 3), answered(3, "done", "stopped"));
    assert_eq!(server.upgrades(), 1, "the call dropped the link");
    drain(daemon);
}

/// The queue capacity frame of the `n`th call, asking to set `configuration`'s `queue` to admit
/// `capacity` runs at once.
fn capacity_frame(n: u32, configuration: &str, queue: &str, capacity: u32) -> String {
    format!(
        r#"{{"queue_capacity":{{"id":"{LINK_ID}:{n}","configuration":"{configuration}","queue":"{queue}","capacity":{capacity}}}}}"#
    )
}

/// The answer to the `n`th call that says its lane holds `capacity` now.
fn capacity_set(n: u32, capacity: u32) -> serde_json::Value {
    serde_json::json!({ "answer": {
        "id": format!("{LINK_ID}:{n}"),
        "done": format!("capacity {capacity}"),
        "capacity": capacity,
    }})
}

#[test]
fn the_server_sets_one_configurations_queue_capacity_and_no_other() {
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let dir = joined_home(server.base_url());
    let home = dir.path();
    // Each configuration's builder and tester take turns on its own `heavy` of one, and `develop`
    // declares a `light` no service waits on, which its save below drops.
    let develop = laned(
        "develop",
        &format!("{LANED_TESTER}\nlight :: queue {{ capacity 2 }}\n"),
    );
    let ops = laned("ops", LANED_TESTER);
    let assign = |develop: &str, ops: &str| {
        server.set(&frame(
            home,
            &[
                ("develop", &[("daemon.afk", develop)]),
                ("ops", &[("daemon.afk", ops)]),
            ],
        ));
    };
    assign(&develop, &ops);
    let daemon = start_daemon(home);
    let ran = |name: &str| {
        runs_of(home, &format!("{name}/builder")) + runs_of(home, &format!("{name}/tester"))
    };
    let queued = |name: &str| {
        ["builder", "tester"]
            .iter()
            .any(|service| status_row(home, &format!("{name}/{service}")).contains("queued"))
    };
    eventually_logged(home, "one run of each runs and the other waits", || {
        ["develop", "ops"]
            .iter()
            .all(|name| ran(name) == 1 && queued(name))
    });
    assert_eq!(
        server.reads(),
        [Some(
            "service, queue_capacity, plugin_update, unpooled".to_owned()
        )],
        "the upgrade names the frames this afkd reads"
    );
    let lane_table = |rows: &[(&str, &str)]| {
        rows.iter()
            .map(|(name, capacity)| ((*name).to_owned(), (*capacity).to_owned()))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        lanes(home),
        lane_table(&[
            ("develop/heavy", "1"),
            ("develop/light", "2"),
            ("ops/heavy", "1")
        ])
    );

    // `develop`'s `heavy` to 2: develop's waiting run starts at once, while ops's waits on.
    server.push(&capacity_frame(1, "develop", "heavy", 2));
    assert_eq!(answer_to(home, &server, 1), capacity_set(1, 2));
    eventually_logged(home, "develop's waiting run starts", || ran("develop") == 2);
    let set = lane_table(&[
        ("develop/heavy", "2"),
        ("develop/light", "2"),
        ("ops/heavy", "1"),
    ]);
    assert_eq!(lanes(home), set);
    let one = run_subcommand_args(home, &["queue", "develop/heavy"]);
    assert_eq!(String::from_utf8_lossy(&one.stdout).trim(), "2");
    std::thread::sleep(QUIET);
    assert_eq!(ran("ops"), 1, "ops's waiting run started");
    assert!(queued("ops"), "ops's second run no longer waits");

    // A configuration the machine does not run, a misspelt queue, and a capacity past the bound
    // are refused, and no lane moves.
    server.push(&capacity_frame(2, "nightly", "heavy", 2));
    assert_eq!(
        answer_to(home, &server, 2),
        answered(2, "refused", "this machine does not run nightly")
    );
    server.push(&capacity_frame(3, "develop", "hevy", 2));
    assert_eq!(
        answer_to(home, &server, 3),
        answered(3, "refused", "develop has no queue hevy on this machine")
    );
    server.push(&capacity_frame(4, "develop", "heavy", 33));
    assert_eq!(
        answer_to(home, &server, 4),
        answered(4, "refused", "capacity must be 0 to 32, not 33")
    );
    assert_eq!(lanes(home), set, "a refused frame moved a lane");

    // `develop`'s `light`, which no service waits on, is set as well.
    server.push(&capacity_frame(5, "develop", "light", 3));
    assert_eq!(answer_to(home, &server, 5), capacity_set(5, 3));
    let set = lane_table(&[
        ("develop/heavy", "2"),
        ("develop/light", "3"),
        ("ops/heavy", "1"),
    ]);
    assert_eq!(lanes(home), set);

    // A save in `ops` alone reads `ops` again and leaves `develop`'s lanes as the server set them.
    let from = log(home).len();
    assign(
        &develop,
        &laned("ops", &format!("{LANED_TESTER}\n// 運用 — saved again\n")),
    );
    eventually_logged(home, "the save reads ops again", || {
        log_since(home, from).contains("configuration ops: config from")
    });
    assert!(
        !log_since(home, from).contains("configuration develop: config from"),
        "{}",
        log_since(home, from)
    );
    assert_eq!(lanes(home), set);

    // A save in `develop` that drops its `light` reads it again, and its `heavy` goes back to the
    // declared capacity.
    let saved = laned(
        "develop",
        &format!("{LANED_TESTER}\n// 監視 — saved again\n"),
    );
    assign(
        &saved,
        &laned("ops", &format!("{LANED_TESTER}\n// 運用 — saved again\n")),
    );
    eventually_logged(home, "the save puts develop's lane back", || {
        log(home).contains("queue `develop/heavy` capacity back to the declared 1 (was 2)")
    });
    let declared = lane_table(&[("develop/heavy", "1"), ("ops/heavy", "1")]);
    assert_eq!(lanes(home), declared);

    // The queue the save dropped is no queue of `develop`'s any more, though the daemon keeps its
    // lane: a frame for it is refused, and nothing moves.
    server.push(&capacity_frame(6, "develop", "light", 4));
    assert_eq!(
        answer_to(home, &server, 6),
        answered(6, "refused", "develop has no queue light on this machine")
    );
    assert_eq!(lanes(home), declared, "a refused frame moved a lane");

    // `afk reload` reads every configuration again, which puts a lane the server set back too.
    server.push(&capacity_frame(7, "develop", "heavy", 3));
    assert_eq!(answer_to(home, &server, 7), capacity_set(7, 3));
    assert_eq!(
        lanes(home),
        lane_table(&[("develop/heavy", "3"), ("ops/heavy", "1")])
    );
    let reload = run_subcommand_args(home, &["reload"]);
    assert_eq!(
        reload.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&reload.stderr)
    );
    eventually_logged(home, "the reload puts develop's lane back", || {
        log(home).contains("queue `develop/heavy` capacity back to the declared 1 (was 3)")
    });
    assert_eq!(lanes(home), declared);

    assert_eq!(server.upgrades(), 1, "a call dropped the link");
    let said = log(home);
    let asks = |of: &str| format!("cloud: {} asks to set {of}", server.base_url());
    for line in [
        asks("develop's queue heavy to capacity 2"),
        asks("nightly's queue heavy to capacity 2"),
        asks("develop's queue hevy to capacity 2"),
        asks("develop's queue heavy to capacity 33"),
        asks("develop's queue light to capacity 3"),
        asks("develop's queue light to capacity 4"),
        asks("develop's queue heavy to capacity 3"),
        "control from the server: queue develop/heavy capacity 2".to_owned(),
        "control from the server: queue develop/light capacity 3".to_owned(),
        "control from the server: queue develop/heavy capacity 3".to_owned(),
    ] {
        assert!(said.contains(&line), "no {line:?} in\n{said}");
    }
    for never in [
        "control from the server: queue ops/",
        "control from the server: queue develop/light capacity 4",
    ] {
        assert!(!said.contains(never), "{never:?} in\n{said}");
    }
    fs::write(home.join("gate"), "").expect("open the gate");
    drain(daemon);
}

/// `develop`'s queues beside [`CLOUD_LANED`]'s `builder`: a `light` of one, and a `setter` that
/// stays parked until `afk start` arms it, when its `on_start` sets `heavy` to 1 from a body.
const SETTING_EXTRA: &str = r#"
light :: queue { capacity 1 }

// 設定 — sets develop's heavy from a body, once armed
setter :: service(manual) {
  autostart false
  work_dir  "@HOME@"

  on_start proc() {
    _ = afkd.set_capacity("heavy", 1)
  }

  on_run proc(run: afkd.Run) {
    $ true
  }
}
"#;

#[test]
fn a_joined_machine_sends_each_queues_capacity_whenever_it_changes() {
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let dir = joined_home(server.base_url());
    let home = dir.path();
    // `develop` declares `heavy` at 2, which its builder holds, and `light` at 1.
    let develop = laned("develop", SETTING_EXTRA)
        .replace(
            r#"import "svc:interval""#,
            r#"import "svc:interval"; import "svc:manual""#,
        )
        .replace(
            "heavy :: queue { capacity 1 }",
            "heavy :: queue { capacity 2 }",
        );
    let ops = laned("ops", "");
    let assign = |configurations: &[(&str, &str)]| {
        let files: Vec<(&str, Vec<(&str, &str)>)> = configurations
            .iter()
            .map(|(name, text)| (*name, vec![("daemon.afk", *text)]))
            .collect();
        let files: Vec<(&str, &[(&str, &str)])> = files
            .iter()
            .map(|(name, files)| (*name, files.as_slice()))
            .collect();
        server.set(&frame(home, &files));
    };
    let capacities = |configurations: &[(&str, &[(&str, u32)])]| {
        let held: serde_json::Map<String, serde_json::Value> = configurations
            .iter()
            .map(|(name, queues)| {
                let queues: serde_json::Map<String, serde_json::Value> = queues
                    .iter()
                    .map(|(queue, capacity)| ((*queue).to_owned(), (*capacity).into()))
                    .collect();
                ((*name).to_owned(), queues.into())
            })
            .collect();
        serde_json::json!({ "capacities": held })
    };
    let told = |want: &serde_json::Value| server.capacities().last() == Some(want);
    assign(&[("develop", &develop)]);
    let daemon = start_daemon(home);

    // The configuration applied: each queue once, under the name it is declared by.
    let applied = capacities(&[("develop", &[("heavy", 2), ("light", 1)])]);
    eventually_sent(home, &server, "the server is told develop's queues", || {
        told(&applied)
    });
    assert_eq!(
        server.capacities(),
        [capacities(&[]), applied.clone()],
        "the open says no configuration yet, then each queue is told once"
    );

    // A configuration added is a frame that holds its queue too.
    assign(&[("develop", &develop), ("ops", &ops)]);
    let both = capacities(&[
        ("develop", &[("heavy", 2), ("light", 1)]),
        ("ops", &[("heavy", 1)]),
    ]);
    eventually_sent(home, &server, "the server is told ops's queue", || {
        told(&both)
    });

    // A service's body sets `heavy` to 1.
    let out = run_subcommand_args(home, &["start", "develop/setter"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let held = capacities(&[
        ("develop", &[("heavy", 1), ("light", 1)]),
        ("ops", &[("heavy", 1)]),
    ]);
    eventually_sent(home, &server, "the server is told a body set heavy", || {
        told(&held)
    });
    assert_eq!(
        lanes(home)
            .iter()
            .find(|(name, _)| name == "develop/heavy")
            .map(|(_, capacity)| capacity.as_str()),
        Some("1")
    );

    // `afk queue` sets it to 3.
    let out = run_subcommand_args(home, &["queue", "develop/heavy", "3"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let raised = capacities(&[
        ("develop", &[("heavy", 3), ("light", 1)]),
        ("ops", &[("heavy", 1)]),
    ]);
    eventually_sent(
        home,
        &server,
        "the server is told afk queue set heavy",
        || told(&raised),
    );

    // A reload puts the declared capacity back.
    let out = run_subcommand_args(home, &["reload"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    eventually_logged(home, "the reload puts develop's lane back", || {
        log(home).contains("queue `develop/heavy` capacity back to the declared 2 (was 3)")
    });
    eventually_sent(
        home,
        &server,
        "the server is told the declared capacity",
        || told(&both),
    );

    std::thread::sleep(QUIET);
    assert_eq!(
        server.capacities(),
        [capacities(&[]), applied, both.clone(), held, raised, both],
        "each change was told once, in order"
    );
    assert_eq!(server.upgrades(), 1, "no change dropped the link");
    fs::write(home.join("gate"), "").expect("open the gate");
    drain(daemon);
}

// --- the server updates a plugin a configuration imports ---

/// A conf pack's `jobs.afk` whose `packer` runs one build at a time: it writes `started` to
/// `pack-log`, waits for the file `gate`, then writes `@WORD@`.
const PACK_LONG: &str = r#"import "afkd"; import "svc:interval"

// ジョブ — the pack's own build
packer :: service(interval) {
  every    200ms
  work_dir "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh -c "echo started >> pack-log; while [ ! -f gate ]; do sleep 0.1; done; echo @WORD@ >> pack-log"
  }
}
"#;

/// A configuration's `daemon.afk` importing `@acme/jobs`, beside a `cloud_ticker` that writes
/// `cloud-ticks` and says each start in `develop-starts`: its own files never change.
const CLOUD_STARTING: &str = r#"import "afkd"; import "svc:interval"
import "@acme/jobs"

// @MARKER@ — a configuration importing a plugin
cloud_ticker :: service(interval) {
  every    300ms
  work_dir "@HOME@"

  on_start proc() {
    $ sh -c "echo 起動 >> develop-starts"
  }

  on_run proc(run: afkd.Run) {
    $ sh -c "echo 監視 >> cloud-ticks"
  }
}
"#;

/// Writes the conf pack `@acme/jobs` at `version` into its repository `source`, its build
/// ending with `word`.
fn publish_long_pack(source: &Path, home: &Path, version: &str, word: &str) {
    fs::write(
        source.join("afkd-plugin.toml"),
        pack_manifest("jobs", version),
    )
    .expect("write the pack's manifest");
    let jobs = PACK_LONG
        .replace("@HOME@", &home.display().to_string())
        .replace("@WORD@", word);
    fs::write(source.join("jobs.afk"), jobs).expect("write the pack's file");
}

/// The plugin update frame of the `n`th call, asking to update `configuration`'s `plugin`.
fn plugin_update_frame(n: u32, configuration: &str, plugin: &str) -> String {
    format!(
        r#"{{"plugin_update":{{"id":"{LINK_ID}:{n}","configuration":"{configuration}","plugin":"{plugin}"}}}}"#
    )
}

#[test]
fn the_server_updates_a_configurations_plugin_and_a_running_build_finishes() {
    if !git_available() {
        eprintln!("SKIP: git is not on PATH");
        return;
    }
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let dir = joined_home(server.base_url());
    let home = dir.path();
    let sources = tempfile::tempdir().expect("a sources dir");
    let jobs = sources.path().join("jobs");
    fs::create_dir_all(&jobs).expect("mk the pack's source");
    publish_long_pack(&jobs, home, "1.2.0", "finished-1.2.0");
    git_repo(&jobs);
    let index = serve_index(&index_listing(&[("@acme/jobs", &jobs)]));
    // `develop` imports the plugin and `ops`, beside it, does not.
    let ops_jobs = ARMED_JOBS.replace("@CONF@", "ops");
    server.set(&frame(
        home,
        &[
            ("develop", &[("daemon.afk", CLOUD_STARTING)]),
            (
                "ops",
                &[("daemon.afk", JOBS_ALONE), ("jobs/jobs.afk", &ops_jobs)],
            ),
        ],
    ));
    let daemon = start_daemon_indexed(home, &index.url);
    eventually_logged(home, "the pack's build starts and ops writes", || {
        lines(home, "pack-log") == ["started"] && !lines(home, "ops-words").is_empty()
    });
    assert_eq!(lines(home, "develop-starts"), ["起動"]);
    assert_eq!(lines(home, "ops-starts"), ["起動"]);
    assert_eq!(
        server.reads(),
        [Some(
            "service, queue_capacity, plugin_update, unpooled".to_owned()
        )],
        "the upgrade names the frames this afkd reads"
    );
    let versions = |version: &str| serde_json::json!({"plugins": {"develop": {"@acme/jobs": version}, "ops": {}}});
    eventually_logged(home, "the server is told the version installed", || {
        server.plugins().last() == Some(&versions("1.2.0"))
    });
    assert_eq!(
        server.plugins(),
        [
            serde_json::json!({"plugins": {}}),
            serde_json::json!({"plugins": {"develop": {"@acme/jobs": null}, "ops": {}}}),
            versions("1.2.0"),
        ],
        "the open says no configuration yet, then the plugin is missing, then installed"
    );

    // Its source declares the version installed: nothing moves.
    server.push(&plugin_update_frame(1, "develop", "@acme/jobs"));
    assert_eq!(
        answer_to(home, &server, 1),
        serde_json::json!({"answer": {
            "id": format!("{LINK_ID}:1"),
            "done": "already current at 1.2.0",
            "version": "1.2.0",
        }})
    );

    // Its source raises its version: the plugin moves, and the build in flight keeps going.
    publish_long_pack(&jobs, home, "1.3.0", "finished-1.3.0");
    git_commit(&jobs, "1.3.0");
    server.push(&plugin_update_frame(2, "develop", "@acme/jobs"));
    assert_eq!(
        answer_to(home, &server, 2),
        serde_json::json!({"answer": {
            "id": format!("{LINK_ID}:2"),
            "done": "1.2.0 → 1.3.0",
            "from": "1.2.0",
            "version": "1.3.0",
        }})
    );
    assert_eq!(
        installed_version(home, "@acme/jobs").as_deref(),
        Some("1.3.0")
    );
    eventually_logged(home, "the server is told the version it moved to", || {
        server.plugins().last() == Some(&versions("1.3.0"))
    });
    std::thread::sleep(QUIET);
    assert_eq!(
        lines(home, "pack-log"),
        ["started"],
        "the build in flight was not cut short"
    );
    // It ends as it began, on the version it started with; then the service runs the new one.
    fs::write(home.join("gate"), "").expect("open the gate");
    eventually_logged(home, "the build finishes", || {
        lines(home, "pack-log").get(1).map(String::as_str) == Some("finished-1.2.0")
    });
    eventually_logged(home, "the new version runs", || {
        lines(home, "pack-log").contains(&"finished-1.3.0".to_owned())
    });
    // `develop`'s own service, whose files did not change, was restarted on the new plugin too;
    // `ops`, which does not import it, was not.
    eventually_logged(home, "develop's ticker starts again", || {
        lines(home, "develop-starts").len() == 2
    });
    assert_eq!(lines(home, "ops-starts"), ["起動"]);
    let log_text = log(home);
    for line in [
        format!(
            "cloud: {} asks to update develop's plugin @acme/jobs",
            server.base_url()
        ),
        "cloud: @acme/jobs is already current at 1.2.0".to_owned(),
        "cloud: updated @acme/jobs 1.2.0 → 1.3.0".to_owned(),
    ] {
        assert!(log_text.contains(&line), "no `{line}` in\n{log_text}");
    }

    // A new version that does not load the configuration is refused, named by its file and line,
    // and the one installed runs on.
    fs::write(
        jobs.join("afkd-plugin.toml"),
        pack_manifest("jobs", "1.4.0"),
    )
    .expect("bump the pack");
    fs::write(
        jobs.join("jobs.afk"),
        "import \"afkd\"\n\npacker :: service(\n",
    )
    .expect("break the pack");
    git_commit(&jobs, "1.4.0");
    server.push(&plugin_update_frame(3, "develop", "@acme/jobs"));
    // The file is named where it is placed, not where the update staged it.
    let placed = plugins_root(home).join("@acme/jobs/jobs.afk");
    assert_eq!(
        answer_to(home, &server, 3),
        answered(
            3,
            "refused",
            &format!(
                "1.4.0 does not load develop: {}:4:1: error: expected the kind, found the end of \
                 the file",
                placed.display()
            )
        )
    );
    assert_eq!(
        installed_version(home, "@acme/jobs").as_deref(),
        Some("1.3.0")
    );
    let ran = lines(home, "pack-log").len();
    eventually_logged(home, "the version installed runs on", || {
        lines(home, "pack-log").len() > ran + 1
    });
    assert_eq!(
        lines(home, "pack-log").last().map(String::as_str),
        Some("finished-1.3.0")
    );

    // A source that is gone cannot be fetched: refused, and the version installed stays.
    fs::remove_dir_all(&jobs).expect("remove the source");
    server.push(&plugin_update_frame(4, "develop", "@acme/jobs"));
    let gone = answer_to(home, &server, 4);
    assert!(
        gone["answer"]["refused"]
            .as_str()
            .is_some_and(|why| why.contains(&jobs.display().to_string())),
        "{gone}"
    );
    assert_eq!(
        installed_version(home, "@acme/jobs").as_deref(),
        Some("1.3.0")
    );

    // A plugin the configuration does not import, and a configuration the machine is not in.
    server.push(&plugin_update_frame(5, "develop", "@acme/notes"));
    server.push(&plugin_update_frame(6, "nightly", "@acme/jobs"));
    assert_eq!(
        answer_to(home, &server, 5),
        answered(5, "refused", "develop imports no plugin @acme/notes")
    );
    assert_eq!(
        answer_to(home, &server, 6),
        answered(6, "refused", "this machine is not in nightly")
    );
    assert_eq!(
        server.plugins().last(),
        Some(&versions("1.3.0")),
        "a refused update moves no version"
    );
    assert_eq!(
        (
            lines(home, "develop-starts").len(),
            lines(home, "ops-starts").len()
        ),
        (2, 1),
        "a refused update restarts nothing"
    );
    assert_eq!(
        index.hits(),
        1,
        "an update fetches the source the plugin came from"
    );
    drain(daemon);
}

// --- what is wrong on a joined machine goes to its server ---

/// The minute `problem` dates from, as `afk cloud` writes it.
fn minute_of(problem: &serde_json::Value) -> String {
    afkd_system::wallclock::utc_minute(problem["at_ms"].as_u64().expect("a problem's time"))
}

/// The problems of the last report the machine sent `server`, `[]` before any.
fn last_problems(server: &CloudLink) -> Vec<serde_json::Value> {
    last_report(server)["problems"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

/// A configuration's `daemon.afk` saved with two errors: its ticker's interval names nothing,
/// and its run calls a member `afkd` does not have.
const CLOUD_TWO_ERRORS: &str = r#"import "afkd"; import "svc:interval"

// @MARKER@ — 監視, saved broken
cloud_ticker :: service(interval) {
  every    soon
  work_dir "@HOME@"

  on_run proc(run: afkd.Run) {
    afkd.set_capacty("heavy", 2)
  }
}
"#;

/// The headline `afk validate` heads each finding of `text`, a whole config, with, as a home
/// holding it prints them.
fn validated(text: &str) -> String {
    let home = dir_with_config(text);
    let out = run_subcommand(home.path(), "validate");
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn a_config_error_shows_with_its_file_and_line_in_the_report_and_afkd_cloud_until_a_fixing_save() {
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let home = joined_home(server.base_url());
    let good = frame(
        home.path(),
        &[(
            "develop",
            &[("daemon.afk", CLOUD_DAEMON), ("jobs/jobs.afk", CLOUD_JOBS)],
        )],
    );
    server.set(&good);
    let daemon = start_daemon(home.path());
    eventually_logged(home.path(), "the configuration runs", || {
        !lines(home.path(), "cloud-ticks").is_empty()
    });
    eventually_logged(home.path(), "the server is told nothing is wrong", || {
        last_report(&server) == serde_json::json!({ "problems": [] })
    });

    // A save with two errors: the report heads each as `afk validate` heads it, and the
    // config before keeps running.
    server.set(&frame(
        home.path(),
        &[("develop", &[("daemon.afk", CLOUD_TWO_ERRORS)])],
    ));
    eventually_logged(
        home.path(),
        "the server is told the config's errors",
        || {
            last_problems(&server)
                .first()
                .is_some_and(|problem| problem["kind"] == "config")
        },
    );
    let problems = last_problems(&server);
    assert_eq!(problems.len(), 1, "{problems:#?}");
    let problem = &problems[0];
    assert_eq!(problem["what"], "The config of develop does not load");
    assert_eq!(problem["configuration"], "develop");
    let found: Vec<&str> = problem["lines"]
        .as_array()
        .expect("its lines")
        .iter()
        .filter_map(serde_json::Value::as_str)
        .collect();
    assert_eq!(found.len(), 3, "{found:#?}");
    assert!(found[0].starts_with("daemon.afk:5:"), "{found:#?}");
    assert!(found[1].starts_with("daemon.afk:9:"), "{found:#?}");
    assert_eq!(found[2], "It keeps running the save before.");
    let validate = validated(&fill(home.path(), CLOUD_TWO_ERRORS));
    for finding in &found[..2] {
        assert!(finding.contains(": error: "), "{finding}");
        assert!(
            validate.contains(finding),
            "afk validate heads no finding `{finding}`:\n{validate}"
        );
    }
    eventually_logged(home.path(), "status.json lists the same problems", || {
        cloud_block(home.path())["problems"] == serde_json::json!(problems)
    });
    let rows = cloud_rows(home.path());
    assert!(
        rows.contains(&format!(
            "\nProblems, newest first:\n  {}  The config of develop does not load\n    {}\n    \
             {}\n    It keeps running the save before.\n",
            minute_of(problem),
            found[0],
            found[1]
        )),
        "{rows}"
    );

    // A save that fixes it: the report is empty again, and so is `afk cloud`'s list.
    server.set(&good.replace("cloud-ticks", "cloud-ticks-2"));
    eventually_logged(home.path(), "the fixing save runs", || {
        !lines(home.path(), "cloud-ticks-2").is_empty()
    });
    eventually_logged(home.path(), "the server is told it is gone", || {
        last_report(&server) == serde_json::json!({ "problems": [] })
    });
    eventually_logged(home.path(), "afk cloud lists no problem", || {
        let rows = cloud_rows(home.path());
        rows.contains("\nDaemon ") && !rows.contains("Problems")
    });
    drain(daemon);
    assert_eq!(files_holding(home.path(), MARKER), Vec::<PathBuf>::new());
}

#[test]
fn an_installed_plugin_that_does_not_load_shows_until_a_save_loads_with_it_mended() {
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let home = joined_home(server.base_url());
    let saved = |ticks: &str| {
        frame(
            home.path(),
            &[(
                "develop",
                &[
                    ("daemon.afk", &CLOUD_DAEMON.replace("cloud-ticks", ticks)),
                    ("jobs/jobs.afk", CLOUD_JOBS),
                ],
            )],
        )
    };
    server.set(&saved("cloud-ticks"));
    let daemon = start_daemon(home.path());
    eventually_logged(home.path(), "the configuration runs", || {
        !lines(home.path(), "cloud-ticks").is_empty()
    });

    // An installed plugin's manifest stops parsing: the next save cannot load.
    let manifest = manifest_path(home.path(), "@acme/broken");
    fs::create_dir_all(manifest.parent().expect("its dir")).expect("mk the plugin's dir");
    fs::write(&manifest, "name = \"@acme/broken\nversion = \n").expect("plant a broken manifest");
    server.set(&saved("cloud-ticks-2"));
    let prefix = format!("plugin manifest: {}: ", manifest.display());
    eventually_logged(home.path(), "the server is told the manifest", || {
        last_problems(&server).first().is_some_and(|problem| {
            problem["kind"] == "config"
                && problem["lines"][0]
                    .as_str()
                    .is_some_and(|line| line.starts_with(&prefix))
        })
    });
    let problem = last_problems(&server)[0].clone();
    assert_eq!(problem["what"], "The config of develop does not load");
    assert!(
        cloud_rows(home.path()).contains(problem["lines"][0].as_str().expect("its line")),
        "{}",
        cloud_rows(home.path())
    );

    // The plugin mended, a save loads, and the problem goes.
    fs::remove_dir_all(manifest.parent().expect("its dir")).expect("remove the plugin");
    server.set(&saved("cloud-ticks-3"));
    eventually_logged(home.path(), "the save runs", || {
        !lines(home.path(), "cloud-ticks-3").is_empty()
    });
    eventually_logged(home.path(), "the server is told it is gone", || {
        last_report(&server) == serde_json::json!({ "problems": [] })
    });
    drain(daemon);
}

/// A configuration whose `flaky`, run by hand, adds the line its `run` names it by, its machine,
/// service and id, to [`FLAKY_RUNS`], prints a line, then fails until the file `cloud-fixed` is
/// there.
const CLOUD_FLAKY: &str = r##"import "afkd"; import "std:fs"; import "svc:interval"

// @MARKER@ — 失败 until cloud-fixed is there
flaky :: service(interval) {
  every    1h
  work_dir "@HOME@"

  on_run proc(run: afkd.Run) {
    match fs.append_file("@HOME@/cloud-runs", "#{run.machine} #{run.service} #{run.id}\n") {
      Ok() => { }
      Err(err) => fail(err.message)
    }
    $ sh -c "echo flaky-output-9c1e 監視; test -e cloud-fixed"
  }
}
"##;

/// The file each run of [`CLOUD_FLAKY`] adds its line to, in the home.
const FLAKY_RUNS: &str = "cloud-runs";

/// The machine, service and id of each run of [`CLOUD_FLAKY`] under `home`, oldest first, as
/// the runs wrote them.
fn flaky_runs(home: &Path) -> Vec<[String; 3]> {
    fs::read_to_string(home.join(FLAKY_RUNS))
        .expect("the runs wrote their lines")
        .lines()
        .map(|line| {
            let words: Vec<String> = line.split(' ').map(str::to_owned).collect();
            words
                .try_into()
                .unwrap_or_else(|words| panic!("a line is three words: {words:?}"))
        })
        .collect()
}

/// Asserts that `afk trace <service>/<id>`, from a line [`CLOUD_FLAKY`] wrote, finds the run.
fn traces(home: &Path, service: &str, id: &str) {
    let pair = format!("{service}/{id}");
    let trace = run_subcommand_args(home, &["trace", &pair]);
    assert_eq!(
        trace.status.code(),
        Some(0),
        "the written pair `{pair}` did not resolve: {}",
        String::from_utf8_lossy(&trace.stderr)
    );
    let tree = String::from_utf8_lossy(&trace.stdout);
    assert!(tree.contains("flaky-output-9c1e"), "{pair}: {tree}");
}

/// Runs `develop/flaky` by hand under `home`, as `afk run` does.
fn run_flaky(home: &Path) {
    let run = run_subcommand_args(home, &["run", "develop/flaky"]);
    assert_eq!(
        run.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
}

/// The run problem of `flaky` among `problems`, if there is one.
fn flaky_problem(problems: &[serde_json::Value]) -> Option<serde_json::Value> {
    problems
        .iter()
        .find(|problem| problem["kind"] == "run" && problem["instance"] == "flaky")
        .cloned()
}

#[test]
fn a_failed_run_shows_with_its_service_and_output_until_a_run_of_it_ends_ok() {
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let home = joined_home(server.base_url());
    server.set(&frame(
        home.path(),
        &[("develop", &[("daemon.afk", CLOUD_FLAKY)])],
    ));
    let daemon = start_daemon(home.path());
    eventually_sent(home.path(), &server, "flaky is listed", || {
        server
            .lines()
            .iter()
            .any(|frame| line_of(frame, "flaky")["state"] == "idle")
    });

    run_flaky(home.path());
    eventually_sent(
        home.path(),
        &server,
        "the server is told the failed run",
        || flaky_problem(&last_problems(&server)).is_some(),
    );
    let problem = flaky_problem(&last_problems(&server)).expect("just seen");
    assert_eq!(problem["what"], "flaky failed");
    assert_eq!(
        (&problem["configuration"], &problem["service"]),
        (&serde_json::json!("develop"), &serde_json::json!("flaky"))
    );
    assert!(
        problem["lines"]
            .as_array()
            .is_some_and(|lines| !lines.is_empty()),
        "{problem}"
    );
    let log = problem["log"].as_str().expect("the end of its output");
    assert!(log.contains("flaky-output-9c1e 監視"), "{log}");
    // The problem names the run as the run names itself: on the machine the organization
    // knows, and by the id `afk trace` takes.
    let [[machine, service, id]] = flaky_runs(home.path()).try_into().expect("one run");
    assert_eq!(
        (machine.as_str(), service.as_str()),
        ("orbit", "develop/flaky")
    );
    assert_eq!(problem["run"], serde_json::json!(id), "{problem}");
    traces(home.path(), &service, &id);
    eventually_logged(home.path(), "afk cloud lists it", || {
        cloud_rows(home.path()).contains(&format!("  {}  flaky failed\n", minute_of(&problem)))
    });
    // status.json lists it without its output.
    let listed = flaky_problem(
        cloud_block(home.path())["problems"]
            .as_array()
            .expect("a list"),
    )
    .expect("status.json lists it");
    assert!(listed.get("log").is_none(), "{listed}");

    // A second failure says so; a run that ends ok clears it.
    run_flaky(home.path());
    eventually_sent(
        home.path(),
        &server,
        "the server is told it failed twice",
        || {
            flaky_problem(&last_problems(&server))
                .is_some_and(|problem| problem["what"] == "flaky failed twice")
        },
    );
    let [_, [_, service, second]] = flaky_runs(home.path()).try_into().expect("two runs");
    let problem = flaky_problem(&last_problems(&server)).expect("just seen");
    assert_eq!(problem["run"], serde_json::json!(second), "{problem}");
    traces(home.path(), &service, &second);
    fs::write(home.path().join("cloud-fixed"), "").expect("fix the service");
    run_flaky(home.path());
    eventually_sent(
        home.path(),
        &server,
        "the server is told it is gone",
        || last_report(&server) == serde_json::json!({ "problems": [] }),
    );
    drain(daemon);
    assert_eq!(files_holding(home.path(), MARKER), Vec::<PathBuf>::new());
}

#[test]
fn a_disk_past_its_limit_shows_in_the_first_report_and_afkd_cloud() {
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let home = joined_home(server.base_url());
    let daemon = start_daemon_with_env(
        home.path(),
        &[("AFKD_TEST_DISK_USE", "1000000000 20000000000")],
    );
    eventually_logged(home.path(), "the machine reports", || {
        !server.problems().is_empty()
    });
    let first = server.problems()[0].clone();
    let line = format!(
        "{} has 1.0 GB left. A build stops when it runs out.",
        state_dir(home.path()).display()
    );
    assert_eq!(
        first["problems"],
        serde_json::json!([{
            "kind": "disk",
            "at_ms": first["problems"][0]["at_ms"],
            "what": "Disk is 95 % full",
            "lines": [line],
        }]),
        "{first}"
    );
    eventually_logged(home.path(), "afk cloud lists it", || {
        cloud_rows(home.path()).contains(&format!(
            "\nProblems, newest first:\n  {}  Disk is 95 % full\n    {line}\n",
            minute_of(&first["problems"][0])
        ))
    });
    drain(daemon);
}

#[test]
fn a_run_that_fails_while_the_link_is_down_reaches_the_server_once_it_is_back() {
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let home = joined_home(server.base_url());
    server.set(&frame(
        home.path(),
        &[("develop", &[("daemon.afk", CLOUD_FLAKY)])],
    ));
    let daemon = start_daemon(home.path());
    eventually_sent(home.path(), &server, "flaky is listed", || {
        server
            .lines()
            .iter()
            .any(|frame| line_of(frame, "flaky")["state"] == "idle")
    });

    // Cut off, the machine fails a run: nothing can tell the server.
    server.unreachable(true);
    eventually_logged(home.path(), "the link is waiting", || {
        cloud_block(home.path())["link"] == "waiting"
    });
    run_flaky(home.path());
    eventually_logged(home.path(), "the machine holds the failed run", || {
        cloud_block(home.path())["problems"]
            .as_array()
            .is_some_and(|problems| flaky_problem(problems).is_some())
    });
    let held = server.frames().len();
    assert!(
        flaky_problem(&last_problems(&server)).is_none(),
        "told while cut off"
    );

    // Back, the first report on the new link holds it, dated before the link came back.
    let back = now_ms();
    server.unreachable(false);
    eventually_sent(home.path(), &server, "a report on the new link", || {
        server.frames()[held..]
            .iter()
            .any(|text| text.starts_with("{\"problems\""))
    });
    let first: serde_json::Value = server.frames()[held..]
        .iter()
        .find(|text| text.starts_with("{\"problems\""))
        .map(|text| serde_json::from_str(text).expect("a report"))
        .expect("just seen");
    let problem = flaky_problem(first["problems"].as_array().expect("a list"))
        .expect("the first report on the new link holds the failed run");
    assert_eq!(problem["what"], "flaky failed");
    assert!(
        problem["at_ms"].as_u64().is_some_and(|at| at < back),
        "{problem} is dated before {back}"
    );
    drain(daemon);
}

// --- a run whose item its plugin parked is parked, not failed ---

/// `@acme/asker`, a provider whose main trigger kind claims units and passes `on_run` the
/// `Ticket` it claimed.
const ASKER_MANIFEST: &str = r#"name = "@acme/asker"
version = "0.1.0"
proto = 2
shape = "provider"
source = "https://example.com/afkd-asker"
exec = "afkd-asker"

[[handle]]
name = "Ticket"
field = [ { name = "title", type = "str" } ]

[[kind]]
name = "ticket"
role = "trigger"
main = true
claims = true

  [[kind.slot]]
  name = "on_run"
  param = [ { name = "run", type = "afkd.Run" }, { name = "ticket", type = "Ticket" } ]
"#;

/// `@acme/asker`'s executable, which logs every request to `calls.jsonl`. It asks for
/// `classify` in its `hello`, hands out `ASK-7` on its first poll and, once the test creates
/// `go8`, `ASK-8` on its second, and has nothing after. `classify` answers `park` when the
/// attempt's scratch directory holds `park`, and afkd's own verdict otherwise.
const ASKER_EXEC: &str = r#"#!/bin/sh
dir='@DIR@'
reply() { printf '%s\n' "$1"; }
field() { printf '%s\n' "$request" | sed -n "s/.*\"$1\":\"\([^\"]*\)\".*/\1/p"; }
while IFS= read -r request; do
  printf '%s\n' "$request" >> "$dir/calls.jsonl"
  call=$(printf '%s\n' "$request" | sed -n 's/^{"call":"\([a-z_]*\)".*/\1/p')
  case "$call" in
    hello) reply '{"ok":true,"proto":2,"calls":["classify"]}' ;;
    poll)
      n=$(( $(cat "$dir/polls" 2>/dev/null || echo 0) + 1 ))
      echo "$n" > "$dir/polls"
      case "$n" in
        1) reply '{"fire":true,"unit":{"id":"ASK-7","key":"ASK-7","env":{},"fields":{"title":"Ask — 質問 7"}}}' ;;
        2)
          while [ ! -e "$dir/go8" ]; do sleep 0.05; done
          reply '{"fire":true,"unit":{"id":"ASK-8","key":"ASK-8","env":{},"fields":{"title":"Ask — 質問 8"}}}' ;;
        *) reply '{"fire":false}' ;;
      esac ;;
    classify)
      if [ -e "$(field scratch)/park" ]; then
        reply '{"outcome":"park"}'
      else
        reply "{\"outcome\":\"$(field outcome)\"}"
      fi ;;
    *) reply '{"ok":true}' ;;
  esac
done
"#;

/// A configuration's `daemon.afk`: its `inbox` writes the `park` marker and fails for `ASK-7`,
/// as a run that asks a person does, and fails with no marker for any other unit.
const CLOUD_ASKING: &str = r#"import "afkd"
import "@acme/asker"

// @MARKER@ — 質問
inbox :: service(asker) {
  every        100ms
  max_attempts 1

  on_run proc(run: afkd.Run, ticket: asker.Ticket) {
    if ticket.id == "ASK-7" {
      $ touch "$AFKD_SCRATCH_DIR/park"
      fail("parked: waiting for an answer on #{ticket.id}")
    }
    fail("failed: nobody asked on #{ticket.id}")
  }
}
"#;

/// Installs `@acme/asker` under `home`, its child [`ASKER_EXEC`].
fn asker_provider(home: &Path) {
    let asker = plugins_root(home).join("@acme/asker");
    fs::create_dir_all(&asker).expect("mk the provider's dir");
    fs::write(asker.join("afkd-plugin.toml"), ASKER_MANIFEST).expect("the provider's manifest");
    write_executable(
        &asker.join("afkd-asker"),
        ASKER_EXEC.replace("@DIR@", &home.display().to_string()),
    );
}

/// Each run `afk runs` lists under `home`, newest first, as its service, its run and its
/// outcome.
fn listed_runs(home: &Path) -> Vec<[String; 3]> {
    let out = run_subcommand_args(home, &["runs"]);
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .skip(1)
        .filter_map(|line| {
            let words: Vec<&str> = line.split_whitespace().collect();
            Some([
                (*words.first()?).to_owned(),
                (*words.get(1)?).to_owned(),
                (*words.last()?).to_owned(),
            ])
        })
        .collect()
}

/// The `finish` requests the plugin was sent under `home`, each its unit's key and outcome.
fn finishes(home: &Path) -> Vec<(String, String)> {
    json_lines(home, "calls.jsonl")
        .iter()
        .filter(|call| call["call"] == "finish")
        .map(|call| {
            (
                call["key"].as_str().unwrap_or_default().to_owned(),
                call["outcome"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect()
}

/// The run problem of `inbox` among `problems`, if there is one.
fn inbox_problem(problems: &[serde_json::Value]) -> Option<serde_json::Value> {
    problems
        .iter()
        .find(|problem| problem["kind"] == "run" && problem["instance"] == "inbox")
        .cloned()
}

#[test]
fn a_run_whose_item_its_plugin_parked_is_parked_not_failed_in_status_problems_and_record() {
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let home = joined_home(server.base_url());
    asker_provider(home.path());
    server.set(&frame(
        home.path(),
        &[("develop", &[("daemon.afk", CLOUD_ASKING)])],
    ));
    let daemon = start_daemon(home.path());

    // ASK-7 asks and fails; its plugin parks it. The run counts apart from the failures.
    eventually_logged(home.path(), "ASK-7 is finished", || {
        finishes(home.path()).iter().any(|(key, _)| key == "ASK-7")
    });
    eventually_logged(home.path(), "the run reads parked in status", || {
        status_row(home.path(), "develop/inbox").contains("  parked 1")
    });
    let row = status_row(home.path(), "develop/inbox");
    assert!(row.contains("fail 0  parked 1"), "{row}");
    assert!(row.contains("last parked"), "{row}");

    // Nothing told the server of a problem with the service, and the record says parked.
    std::thread::sleep(QUIET);
    for report in server.problems() {
        assert!(
            report["problems"]
                .as_array()
                .is_some_and(|problems| inbox_problem(problems).is_none()),
            "a parked run reached the server as a problem: {report}"
        );
    }
    let [parked] = listed_runs(home.path())
        .try_into()
        .expect("ASK-7's is the only run so far");
    assert_eq!(parked[2], "parked", "{parked:?}");

    // ASK-8 fails with no marker: a failure, the first of its streak.
    fs::write(home.path().join("go8"), "").expect("let the plugin hand out ASK-8");
    eventually_sent(
        home.path(),
        &server,
        "the server is told ASK-8 failed",
        || inbox_problem(&last_problems(&server)).is_some(),
    );
    let problem = inbox_problem(&last_problems(&server)).expect("just seen");
    assert_eq!(problem["what"], "inbox failed", "{problem}");

    // The plugin was told each verdict: park for ASK-7, failed for ASK-8.
    assert_eq!(
        finishes(home.path()),
        [
            ("ASK-7".to_owned(), "park".to_owned()),
            ("ASK-8".to_owned(), "failed".to_owned())
        ]
    );
    let classified: Vec<(String, String)> = json_lines(home.path(), "calls.jsonl")
        .iter()
        .filter(|call| call["call"] == "classify")
        .map(|call| {
            (
                call["key"].as_str().unwrap_or_default().to_owned(),
                call["outcome"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        classified,
        [
            ("ASK-7".to_owned(), "failed".to_owned()),
            ("ASK-8".to_owned(), "failed".to_owned())
        ],
        "classify is asked once per run, with afkd's own verdict"
    );

    // The problem names ASK-8's run, and `afk runs` lists it failed beside ASK-7's, parked.
    let runs = listed_runs(home.path());
    let [failed, was_parked] = runs.as_slice() else {
        panic!("two runs: {runs:?}")
    };
    assert_eq!(
        (failed[2].as_str(), was_parked[2].as_str()),
        ("failed", "parked")
    );
    assert_eq!(problem["run"], serde_json::json!(failed[1]), "{problem}");

    // ASK-7's kept trace ends with its record of the run, `parked`.
    let trace = fs::read_to_string(
        runs_root(home.path())
            .join(&was_parked[0])
            .join(&was_parked[1])
            .join("trace.jsonl"),
    )
    .expect("a parked run's trace is kept");
    let ended = trace.lines().last().expect("a trace");
    assert!(
        ended.starts_with("{\"ev\":\"ended\",\"outcome\":\"parked\","),
        "{ended}"
    );
    drain(daemon);
    assert_eq!(files_holding(home.path(), MARKER), Vec::<PathBuf>::new());
}

// --- a sandboxed on_start in a configuration where the service has never run ---

/// A configuration's `daemon.afk`: `hold` is a service of the plugin trigger `@acme/steady`,
/// which never fires, whose `on_start` spawns in a jail.
const CLOUD_SANDBOXED: &str = r#"import "afkd"
import "@acme/steady"

// @MARKER@ — 檻
locked :: jail {
  network    []
  read_only  [ "/usr", "/etc" ]
}

hold :: service(steady) {
  every 100ms
  jail  locked

  on_start proc() {
    $ true
  }

  on_run proc(run: afkd.Run, tick: steady.Tick) {
  }
}
"#;

/// The jail of a service in a configuration binds the service's dir under
/// `runs/<configuration>`, which nothing has made yet when its `on_start` runs: afkd makes it
/// for the body, the service goes on to idle, and the dir goes away again with the default
/// `keep_runs`, the configuration's own `.work` staying. A restart starts it the same way.
#[test]
fn a_sandboxed_on_start_in_a_configuration_runs_where_the_service_has_never_run() {
    if !sandbox_confinement_usable() {
        return;
    }
    let server = CloudLink::start(CREDENTIAL, NO_CONFIGURATION);
    let home = joined_home(server.base_url());
    let home = home.path();
    steady_trigger(home);
    server.set(&frame(
        home,
        &[("develop", &[("daemon.afk", CLOUD_SANDBOXED)])],
    ));
    let daemon = start_daemon(home);

    let idle = || status_row(home, "develop/hold").contains("idle");
    let armed = || log(home).matches("service develop/hold: armed").count();
    eventually_logged(home, "develop's hold reads idle", idle);
    eventually_logged(home, "develop's hold's on_start finished", || armed() == 1);
    assert_eq!(armed(), 1, "{}", log(home));
    let said = log(home);
    assert!(!said.contains("on_start failed"), "{said}");
    assert!(!said.contains("bwrap"), "{said}");
    let runs = runs_root(home).join("develop");
    assert!(!runs.join("hold").exists(), "hold's dir is left behind");
    assert!(runs.join(".work").is_dir(), "the configuration's .work");

    server.push(&service_frame(1, "develop", "hold", "restart"));
    assert_eq!(
        answer_to(home, &server, 1),
        answered(1, "done", "restarted")
    );
    // The restart is answered before its `on_start` runs: wait for the re-arm's `armed` line,
    // which the daemon writes only after `on_start` ends, and then for the row, which folds
    // idle just after it.
    eventually_logged(home, "develop's hold's restarted on_start finished", || {
        armed() == 2
    });
    eventually_logged(home, "develop's hold reads idle again", idle);
    let said = log(home);
    assert!(!said.contains("on_start failed"), "{said}");
    assert!(!said.contains("bwrap"), "{said}");
    assert!(!runs.join("hold").exists(), "the restart left a dir behind");
    drain(daemon);
}
