//! End to end through the real binary: `afkd cloud`, `afkd cloud join` and `afkd cloud leave`
//! against a loopback stand-in for afkd's server, which answers the server's API. Each run is
//! under a temp `$HOME`, with `AFKD_CLOUD_URL` pointing at the loopback, so the credential file
//! lands in the test's own state directory.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::{Duration, Instant};

use crate::common::loopback::Loopback;
use crate::common::*;

/// The proxy settings every run takes: none for the loopback, whatever the host's environment
/// names.
const NO_PROXY: [(&str, &str); 2] = [("NO_PROXY", "127.0.0.1"), ("no_proxy", "127.0.0.1")];

/// A machine's credential, shaped as the server mints one.
const CREDENTIAL: &str = "afk_machine_Qm9vZ2xlIGlzIG5vdCBhIGNyZWRlbnRpYWwgYXQgYWxs";

/// The organization's join key, shaped as the keys page shows one.
const KEY: &str = "afk_join_c2VjcmV0LWtleS1mb3ItdHg0Ng";

/// What the server answers a machine asking who it is, in no configuration.
const IDENTITY: &str = r#"{"organization":"acme","machine":"orbit","configurations":[]}"#;

/// What the server answers a credential it no longer knows.
const REMOVED: &str = r#"{"error":"this machine was removed from its organization, or the key it joined with was revoked"}"#;

/// The line a join ends with, for the stand-in's organization and machine.
const JOINED: &str = "orbit joined acme. It runs nothing until it is put in a configuration.\n";

/// The line a leave ends with.
const LEFT: &str = "orbit left acme: afkd runs this machine's own files again.\n";

/// What a join says after its line when no daemon runs.
const NO_DAEMON_JOINED: &str = "no afkd daemon is running: it runs nothing when it starts\n";

/// What a leave says after its line when no daemon runs.
const NO_DAEMON_LEFT: &str = "no afkd daemon is running: its services start with it\n";

/// The tail of the warning a joined daemon gives at start when its config dir holds a config.
const NOT_RUN: &str = "is not run; afkd cloud leave goes back to it";

/// How long a daemon may take to bind, run, settle or drain.
const BUDGET: Duration = Duration::from_secs(20);

/// How long a daemon that runs nothing is watched for a run.
const QUIET: Duration = Duration::from_secs(3);

/// A machine's own files: `ticker` starts with the daemon and appends a line to `ticks` in the
/// home on every run; `spare`, `autostart false`, stays stopped. `@HOME@` is the home.
const FILES: &str = r#"import "afkd"; import "svc:interval"; import "svc:manual"

ticker :: service(interval) {
  every    300ms
  work_dir "@HOME@"

  on_run proc(run: afkd.Run) {
    $ sh tick.sh
  }
}

spare :: service(manual) {
  autostart false

  on_run proc(run: afkd.Run) {
    $ true
  }
}
"#;

/// The script `ticker` runs: one line more in `ticks` per run.
const TICK: &str = "echo チック >> ticks\n";

/// This machine's hostname, the name a join sends.
fn hostname() -> String {
    fs::read_to_string("/proc/sys/kernel/hostname")
        .expect("read the kernel's hostname")
        .trim()
        .to_owned()
}

/// The credential file under the temp `$HOME`.
fn credential_file(home: &Path) -> PathBuf {
    state_dir(home).join("cloud.json")
}

/// Runs `afkd cloud ARGS` under `home`, talking to `server`.
fn cloud(home: &Path, args: &[&str], server: &str) -> Output {
    let words: Vec<&str> = std::iter::once("cloud")
        .chain(args.iter().copied())
        .collect();
    let mut env = vec![("AFKD_CLOUD_URL", server)];
    env.extend(NO_PROXY);
    run_subcommand_args_with_env(home, &words, &env)
}

/// Writes a credential file under `home`: a machine already in `acme` as `orbit`, joined at
/// `server`.
fn plant_membership(home: &Path, server: &str) {
    let file = credential_file(home);
    fs::create_dir_all(file.parent().expect("the state dir")).expect("mk the state dir");
    let body = serde_json::json!({
        "server": server,
        "organization": "acme",
        "machine": "orbit",
        "credential": CREDENTIAL,
    });
    fs::write(&file, body.to_string()).expect("plant the credential file");
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Every file under `dir` whose bytes hold `needle`.
fn files_holding(dir: &Path, needle: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return found;
    };
    for entry in entries {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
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

/// The whole warning a daemon joined to `acme` gives at start beside the files under `home`.
fn not_run_warning(home: &Path) -> String {
    format!(
        "warning: this machine is joined to acme: the config in {} {NOT_RUN}",
        config_dir(home).display()
    )
}

/// The lines of the current `daemon.log` under `home` that hold [`NOT_RUN`].
fn not_run_records(home: &Path) -> Vec<String> {
    fs::read_to_string(daemon_log(home))
        .expect("read daemon.log")
        .lines()
        .filter(|line| line.contains(NOT_RUN))
        .map(str::to_owned)
        .collect()
}

/// The line a verb or a joined daemon prints before it talks to the plain `http://` `server`.
fn plain_warning(server: &str) -> String {
    format!("afkd: AFKD_CLOUD_URL is {server}: the credential and the config travel unencrypted\n")
}

/// The URL of a port nothing listens on.
fn closed_server() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a probe port");
    let port = listener.local_addr().expect("probe address").port();
    drop(listener);
    format!("http://127.0.0.1:{port}")
}

#[test]
fn a_key_joins_and_cloud_names_the_organization_and_the_machine() {
    let home = dir_with_config(NEUTRAL);
    let server = Loopback::builder()
        .route(
            "POST",
            "/api/machines",
            201,
            &format!(r#"{{"credential":"{CREDENTIAL}","organization":"acme","machine":"orbit"}}"#),
        )
        .route("GET", "/api/machine", 200, IDENTITY)
        .start();

    let out = cloud(home.path(), &["join", "--key", KEY], server.base_url());
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), format!("{JOINED}{NO_DAEMON_JOINED}"));

    let sent = server.captured();
    assert_eq!(sent.len(), 1, "one request joins: {sent:?}");
    assert_eq!(
        (sent[0].method.as_str(), sent[0].path()),
        ("POST", "/api/machines")
    );
    assert_eq!(
        sent[0].header("authorization"),
        Some(format!("Bearer {KEY}").as_str())
    );
    assert_eq!(sent[0].body, format!("name={}", hostname()));

    // The credential is in the state directory, its owner's alone, and in no config file.
    let file = credential_file(home.path());
    let mode = fs::metadata(&file)
        .expect("the credential file")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    let kept: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&file).expect("read it")).expect("JSON");
    assert_eq!(kept["credential"], CREDENTIAL);
    assert_eq!(kept["organization"], "acme");
    assert_eq!(kept["machine"], "orbit");
    assert_eq!(kept["server"], server.base_url());
    assert_eq!(
        files_holding(&config_dir(home.path()), CREDENTIAL),
        Vec::<PathBuf>::new()
    );
    assert_eq!(
        files_holding(home.path(), KEY),
        Vec::<PathBuf>::new(),
        "the key is kept nowhere"
    );

    let out = cloud(home.path(), &[], server.base_url());
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(
        stdout(&out),
        format!(
            "Organization    acme\n\
             Machine         orbit\n\
             Configurations  none: it runs nothing until it is put in one\n\
             Server          {}\n\
             Daemon          not running\n",
            server.base_url()
        )
    );
    let asked = server.captured();
    assert_eq!(
        (asked[1].method.as_str(), asked[1].path()),
        ("GET", "/api/machine")
    );
    assert_eq!(
        asked[1].header("authorization"),
        Some(format!("Bearer {CREDENTIAL}").as_str())
    );
}

#[test]
fn the_link_joins_through_the_device_flow() {
    let home = dir_with_config(NEUTRAL);
    let server = Loopback::builder()
        .route(
            "POST",
            "/api/device/code",
            200,
            r#"{"device_code":"ZGV2aWNlLWNvZGU","user_code":"WDJB-MJHT",
                "verification_uri":"{{BASE}}/device",
                "verification_uri_complete":"{{BASE}}/device?code=WDJB-MJHT",
                "expires_in":900,"interval":1}"#,
        )
        .route(
            "POST",
            "/api/device/token",
            200,
            &format!(
                r#"{{"access_token":"{CREDENTIAL}","token_type":"Bearer",
                    "organization":"acme","machine":"orbit"}}"#
            ),
        )
        .start();

    let out = cloud(home.path(), &["join"], server.base_url());
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(
        stdout(&out),
        format!(
            "Open this link to join {} to an organization:\n  \
             {}/device?code=WDJB-MJHT\n\
             Check that the page shows the code WDJB-MJHT. Waiting…\n{JOINED}{NO_DAEMON_JOINED}",
            hostname(),
            server.base_url()
        )
    );

    let sent = server.captured();
    assert_eq!(sent.len(), 2, "a code, then one poll: {sent:?}");
    assert_eq!(sent[0].path(), "/api/device/code");
    assert_eq!(sent[0].body, format!("name={}", hostname()));
    assert_eq!(sent[1].path(), "/api/device/token");
    assert_eq!(
        sent[1].body,
        "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code\
         &device_code=ZGV2aWNlLWNvZGU"
    );
    assert!(
        sent.iter()
            .all(|request| request.header("authorization").is_none()),
        "the device flow sends no credential: {sent:?}"
    );
    let kept = fs::read_to_string(credential_file(home.path())).expect("the credential file");
    assert!(kept.contains(CREDENTIAL), "{kept}");
}

#[test]
fn a_second_join_is_refused_naming_the_organization() {
    let home = dir_with_config(NEUTRAL);
    let server = Loopback::builder().start();
    plant_membership(home.path(), server.base_url());
    let before = fs::read(credential_file(home.path())).expect("the planted file");

    for args in [&["join", "--key", KEY][..], &["join"]] {
        let out = cloud(home.path(), args, server.base_url());
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert_eq!(
            stderr(&out),
            "afkd cloud join: this machine is in acme already; leave it first: afkd cloud leave\n",
            "{args:?}"
        );
        assert_eq!(stdout(&out), "", "{args:?}");
    }
    assert!(server.captured().is_empty(), "nothing was sent");
    assert_eq!(
        fs::read(credential_file(home.path())).expect("kept"),
        before
    );
}

#[test]
fn a_removed_machine_is_told_so() {
    let home = dir_with_config(NEUTRAL);
    let server = Loopback::builder()
        .route("GET", "/api/machine", 401, REMOVED)
        .start();
    plant_membership(home.path(), server.base_url());

    let out = cloud(home.path(), &[], server.base_url());
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        stderr(&out),
        format!(
            "{}afkd cloud: orbit was removed from acme on {}, or the key it joined with was \
             revoked: it runs nothing. afkd cloud leave goes back to this machine's own files.\n",
            plain_warning(server.base_url()),
            server.base_url()
        )
    );
    assert!(
        credential_file(home.path()).exists(),
        "a removed machine stays joined locally"
    );

    // A server that cannot be reached still leaves what the file says on stdout.
    let gone = closed_server();
    plant_membership(home.path(), &gone);
    let out = cloud(home.path(), &[], server.base_url());
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        stdout(&out),
        "Organization  acme\nMachine       orbit\nDaemon        not running\n"
    );
    assert!(
        stderr(&out).starts_with(&format!(
            "{}afkd cloud: cannot reach {gone}: ",
            plain_warning(&gone)
        )),
        "{}",
        stderr(&out)
    );
}

#[test]
fn leave_deletes_the_credential() {
    // The server lets the machine go, or no longer has it: either way it has left.
    for (status, body) in [(204, ""), (401, REMOVED)] {
        let home = dir_with_config(NEUTRAL);
        let server = Loopback::builder()
            .route("DELETE", "/api/machine", status, body)
            .start();
        plant_membership(home.path(), server.base_url());

        let out = cloud(home.path(), &["leave"], server.base_url());
        assert_eq!(out.status.code(), Some(0), "{status}: {}", stderr(&out));
        assert_eq!(stdout(&out), format!("{LEFT}{NO_DAEMON_LEFT}"), "{status}");
        assert!(
            !credential_file(home.path()).exists(),
            "{status}: the file is gone"
        );
        let sent = server.captured();
        assert_eq!(sent.len(), 1, "{status}: {sent:?}");
        assert_eq!(
            (sent[0].method.as_str(), sent[0].path()),
            ("DELETE", "/api/machine")
        );
        assert_eq!(
            sent[0].header("authorization"),
            Some(format!("Bearer {CREDENTIAL}").as_str())
        );
    }

    // A server that cannot be reached keeps the machine in, so it and the page agree.
    let home = dir_with_config(NEUTRAL);
    let gone = closed_server();
    plant_membership(home.path(), &gone);
    let out = cloud(home.path(), &["leave"], &gone);
    assert_eq!(out.status.code(), Some(1));
    let said = stderr(&out);
    assert!(
        said.starts_with(&format!(
            "{}afkd cloud leave: cannot reach {gone}: ",
            plain_warning(&gone)
        )) && said.ends_with("; this machine is still in acme\n"),
        "{said}"
    );
    assert!(
        credential_file(home.path()).exists(),
        "the credential is kept"
    );

    // A file that does not read names no credential to leave with, so it goes.
    fs::write(credential_file(home.path()), "{").expect("break the file");
    let out = cloud(home.path(), &["leave"], &gone);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(
        stdout(&out),
        format!(
            "removed {}, which could not be read; the organization's page may still list this \
             machine\n{NO_DAEMON_LEFT}",
            credential_file(home.path()).display()
        )
    );
    assert!(!credential_file(home.path()).exists());
}

#[test]
fn a_machine_in_no_organization_runs_its_own_files() {
    let home = dir_with_config(NEUTRAL);
    let server = Loopback::builder().start();

    let out = cloud(home.path(), &[], server.base_url());
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(
        stdout(&out),
        format!(
            "This machine is in no organization: afkd runs its own files, {}\n",
            daemon_afk(home.path()).display()
        )
    );

    let out = cloud(home.path(), &["leave"], server.base_url());
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        stderr(&out),
        "afkd cloud leave: this machine is in no organization; afkd runs its own files\n"
    );
    assert!(server.captured().is_empty(), "nothing was sent");

    // A credential file that does not read is never taken for no file.
    fs::create_dir_all(state_dir(home.path())).expect("mk the state dir");
    fs::write(credential_file(home.path()), "{").expect("plant a broken file");
    let out = cloud(home.path(), &[], server.base_url());
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).starts_with(&format!(
            "afkd cloud: afkd's credential file {} does not parse: ",
            credential_file(home.path()).display()
        )),
        "{}",
        stderr(&out)
    );
}

/// A home whose config dir holds [`FILES`], with the script `ticker` runs beside it.
fn home_with_files() -> tempfile::TempDir {
    let home = dir_with_config(NEUTRAL);
    let files = FILES.replace("@HOME@", &home.path().display().to_string());
    fs::write(daemon_afk(home.path()), files).expect("write the machine's files");
    fs::write(home.path().join("tick.sh"), TICK).expect("write the tick script");
    home
}

/// How many runs of `ticker` have finished, by the lines in `ticks`.
fn ticks(home: &Path) -> usize {
    fs::read_to_string(home.join("ticks")).map_or(0, |text| text.lines().count())
}

/// Waits until `ticker` has run more than `past` times.
fn ticks_past(home: &Path, past: usize) -> bool {
    let deadline = Instant::now() + BUDGET;
    while Instant::now() < deadline {
        if ticks(home) > past {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// Every file under `dir`, with its bytes.
fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(dir).expect("read the config dir") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            files.extend(snapshot(&path));
        } else {
            files.insert(path.clone(), fs::read(&path).expect("read a config file"));
        }
    }
    files
}

/// The service rows `afkd status` prints, each `(name, state)`.
fn status_rows(home: &Path) -> Vec<(String, String)> {
    let out = run_subcommand_args(home, &["status"]);
    stdout(&out)
        .lines()
        .skip(1)
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            Some((words.next()?.to_owned(), words.next()?.to_owned()))
        })
        .collect()
}

/// Waits until `afkd status` lists exactly `want`, by name and state; the rows it last read
/// when it never does.
fn status_settles(home: &Path, want: &[(&str, &str)]) -> Result<(), Vec<(String, String)>> {
    let deadline = Instant::now() + BUDGET;
    loop {
        let rows = status_rows(home);
        let same = rows.len() == want.len()
            && rows
                .iter()
                .zip(want)
                .all(|((name, state), (want_name, want_state))| {
                    name == want_name && state == want_state
                });
        if same {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(rows);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The `cloud` block of the daemon's `status.json` under `home`, `None` when it has none.
///
/// Waits for the daemon's first write of the file, which can come after its socket appears, and
/// never takes a missing file for a missing block.
fn cloud_block(home: &Path) -> Option<serde_json::Value> {
    let path = state_dir(home).join("status.json");
    assert!(
        wait_for(&path, BUDGET),
        "the daemon never wrote status.json"
    );
    let text = fs::read_to_string(&path).expect("read status.json");
    let status: serde_json::Value = serde_json::from_str(&text).expect("status.json parses");
    status.get("cloud").cloned()
}

/// Waits until the `cloud` block under `home` is one `want` takes; the block it last read when
/// it never is.
fn cloud_settles(
    home: &Path,
    want: impl Fn(&Option<serde_json::Value>) -> bool,
) -> Result<Option<serde_json::Value>, Option<serde_json::Value>> {
    let deadline = Instant::now() + BUDGET;
    loop {
        let block = cloud_block(home);
        if want(&block) {
            return Ok(block);
        }
        if Instant::now() >= deadline {
            return Err(block);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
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
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    out
}

/// The stand-in for the server: a key joins as `orbit` of `acme`, and the machine leaves.
fn joining_server() -> Loopback {
    Loopback::builder()
        .route(
            "POST",
            "/api/machines",
            201,
            &format!(r#"{{"credential":"{CREDENTIAL}","organization":"acme","machine":"orbit"}}"#),
        )
        .route("DELETE", "/api/machine", 204, "")
        .start()
}

#[test]
fn join_and_leave_switch_a_running_daemon_and_leave_its_files_as_they_were() {
    let home = home_with_files();
    let files = snapshot(&config_dir(home.path()));
    let daemon = start_daemon(home.path());
    assert!(ticks_past(home.path(), 1), "ticker never ran");
    assert_eq!(cloud_block(home.path()), None, "a machine of its own");
    let server = joining_server();

    // The join stops the running service and reloads into running nothing. The parked one
    // has nothing to stop.
    let out = cloud(home.path(), &["join", "--key", KEY], server.base_url());
    let said = stdout(&out);
    assert_eq!(out.status.code(), Some(0), "{said}{}", stderr(&out));
    let lines: Vec<&str> = said.lines().collect();
    assert_eq!(lines[0], JOINED.trim_end());
    assert_eq!(lines[1], "ticker: stopped", "{said}");
    assert!(lines[2].starts_with("Config reloaded · "), "{said}");
    assert_eq!(lines.len(), 3, "{said}");
    assert_eq!(status_settles(home.path(), &[]), Ok(()));
    let block = cloud_settles(home.path(), Option::is_some)
        .ok()
        .flatten()
        .expect("no cloud block after the join");
    assert_eq!(block["server"], server.base_url(), "{block}");
    let after_join = ticks(home.path());
    std::thread::sleep(QUIET);
    assert_eq!(
        ticks(home.path()),
        after_join,
        "a joined daemon started a run"
    );

    // The leave reloads the files, the reload arms what starts with the daemon as it adds it
    // back, and the leave reports that arm.
    let out = cloud(home.path(), &["leave"], server.base_url());
    let said = stdout(&out);
    assert_eq!(out.status.code(), Some(0), "{said}{}", stderr(&out));
    let lines: Vec<&str> = said.lines().collect();
    assert_eq!(lines[0], LEFT.trim_end());
    assert!(lines[1].starts_with("Config reloaded · "), "{said}");
    assert_eq!(
        lines[2..],
        [
            "ticker: armed",
            "spare stays stopped (autostart false): afkd start spare arms it"
        ],
        "{said}"
    );
    assert!(
        ticks_past(home.path(), after_join),
        "ticker never ran again"
    );
    assert_eq!(
        cloud_settles(home.path(), Option::is_none),
        Ok(None),
        "a leave drops the block"
    );
    // Both are back, the parked one stopped; the rows list in the order the reload added them.
    let mut rows = status_rows(home.path());
    rows.sort();
    assert_eq!(
        rows.iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>(),
        ["spare", "ticker"],
        "{rows:?}"
    );
    assert_eq!(rows[0].1, "stopped", "{rows:?}");
    assert_ne!(rows[1].1, "stopped", "{rows:?}");

    let out = drain(daemon);
    assert_eq!(
        snapshot(&config_dir(home.path())),
        files,
        "the machine's files are as they were"
    );
    // A daemon that started unjoined never warns, not even on the reload the join sends.
    assert!(!stdout(&out).contains(NOT_RUN), "{}", stdout(&out));
    assert_eq!(not_run_records(home.path()), Vec::<String>::new());
}

#[test]
fn a_joined_daemon_beside_its_files_warns_once_naming_the_organization_and_the_directory() {
    let home = home_with_files();
    plant_membership(home.path(), &closed_server());

    let daemon = start_daemon(home.path());
    // A reload is no start: it does not warn again.
    let out = run_subcommand_args(home.path(), &["reload"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let out = drain(daemon);

    let records = not_run_records(home.path());
    assert_eq!(records.len(), 1, "{records:?}");
    assert!(
        records[0].ends_with(&not_run_warning(home.path())),
        "{records:?}"
    );
    // The terminal sees it once, and never doubled onto stderr.
    assert_eq!(
        stdout(&out).matches(&not_run_warning(home.path())).count(),
        1,
        "{}",
        stdout(&out)
    );
    assert!(!stderr(&out).contains(NOT_RUN), "{}", stderr(&out));
}

#[test]
fn commands_that_do_not_start_the_daemon_say_nothing_of_the_files() {
    let home = home_with_files();
    plant_membership(home.path(), &closed_server());
    let script = home.path().join("hello.afk");
    fs::write(
        &script,
        "import \"std:io\"\n\nmain :: proc() {\n  io.println(\"hi ✓\")\n}\n",
    )
    .expect("write the script");

    let out = run_subcommand_args(home.path(), &[script.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "hi ✓\n");
    assert!(!stderr(&out).contains(NOT_RUN), "{}", stderr(&out));

    let config = daemon_afk(home.path());
    let dir = config_dir(home.path());
    for args in [
        vec!["validate", config.to_str().unwrap()],
        vec!["fmt", "--check", dir.to_str().unwrap()],
    ] {
        let out = run_subcommand_args(home.path(), &args);
        assert!(
            !stdout(&out).contains(NOT_RUN) && !stderr(&out).contains(NOT_RUN),
            "{args:?}: {}{}",
            stdout(&out),
            stderr(&out)
        );
    }
    assert!(!daemon_log(home.path()).exists(), "a daemon started");
}

#[test]
fn a_joined_daemon_starts_running_nothing() {
    let home = home_with_files();
    let files = snapshot(&config_dir(home.path()));
    let server = joining_server();
    plant_membership(home.path(), server.base_url());

    let daemon = start_daemon(home.path());
    assert_eq!(status_settles(home.path(), &[]), Ok(()));
    std::thread::sleep(QUIET);
    assert_eq!(
        ticks(home.path()),
        0,
        "a joined daemon ran the machine's files"
    );

    // A daemon that never ran the files takes them on the leave.
    let out = cloud(home.path(), &["leave"], server.base_url());
    let said = stdout(&out);
    assert_eq!(out.status.code(), Some(0), "{said}{}", stderr(&out));
    assert!(said.contains("\nticker: armed\n"), "{said}");
    assert!(ticks_past(home.path(), 0), "ticker never ran");

    let out = drain(daemon);
    assert!(
        stdout(&out).starts_with(
            "afkd: orbit is joined to acme: it runs none of this machine's files (afkd cloud \
             shows its configurations)\n"
        ),
        "{}",
        stdout(&out)
    );
    assert_eq!(snapshot(&config_dir(home.path())), files);

    // A daemon joined is refused the files a path names.
    plant_membership(home.path(), server.base_url());
    let out = run_subcommand_args(home.path(), &[daemon_afk(home.path()).to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        stderr(&out),
        "afkd: this machine is joined to acme and runs none of its files; afkd cloud leave \
         first\n"
    );
}

#[test]
fn a_joined_daemon_on_a_full_stdout_drains_to_exit_0() {
    let home = home_with_files();
    plant_membership(home.path(), &closed_server());

    let daemon = spawn_headless_with_stdout(home.path(), &[], full_stdout());
    assert!(
        wait_for(&socket_path(home.path()), BUDGET),
        "the daemon never bound its control socket"
    );
    let out = drain(daemon);
    assert!(
        !stderr(&out).contains("cannot write to stdout"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn a_machine_that_cannot_reach_its_server_says_it_is_waiting_and_runs_nothing() {
    let home = home_with_files();
    let gone = closed_server();
    plant_membership(home.path(), &gone);

    let daemon = start_daemon(home.path());
    let block = cloud_settles(home.path(), |block| {
        block
            .as_ref()
            .is_some_and(|block| block["link"] == "waiting")
    })
    .expect("the link never waited")
    .expect("a cloud block");
    assert_eq!(block["server"], gone.as_str(), "{block}");
    assert_eq!(block["configurations"], serde_json::json!([]), "{block}");
    assert_eq!(block["assigned"], false, "{block}");
    let reason = block["reason"].as_str().expect("a reason");
    assert!(!reason.is_empty(), "{block}");
    assert!(block["since_ms"].is_u64(), "{block}");

    // `afkd cloud` cannot ask the server either, and says what its daemon is doing.
    let out = cloud(home.path(), &[], &gone);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        stdout(&out),
        format!(
            "Organization  acme\n\
             Machine       orbit\n\
             Daemon        waiting for {gone} ({reason}): it runs nothing\n"
        )
    );
    assert!(
        stderr(&out).starts_with(&format!(
            "{}afkd cloud: cannot reach {gone}: ",
            plain_warning(&gone)
        )),
        "{}",
        stderr(&out)
    );

    assert_eq!(status_settles(home.path(), &[]), Ok(()));
    std::thread::sleep(QUIET);
    assert_eq!(ticks(home.path()), 0, "a waiting machine ran its files");
    drain(daemon);
}

#[test]
fn the_cloud_helpers_wait_for_a_daemon_slow_to_write_its_status() {
    use std::os::unix::fs::FileTypeExt as _;

    let home = home_with_files();
    let gone = closed_server();
    plant_membership(home.path(), &gone);
    // A socket path that exists before the daemon binds makes `start_daemon` return before
    // `status.json` is written; the daemon removes this file when it binds the real socket.
    fs::write(socket_path(home.path()), "").expect("plant a file at the socket path");

    let daemon = start_daemon(home.path());
    let block = cloud_settles(home.path(), |block| {
        block
            .as_ref()
            .is_some_and(|block| block["link"] == "waiting")
    })
    .expect("the link never waited")
    .expect("a cloud block");
    assert_eq!(block["server"], gone.as_str(), "{block}");
    let kind = fs::metadata(socket_path(home.path()))
        .expect("the socket path exists")
        .file_type();
    assert!(
        kind.is_socket(),
        "the daemon never replaced the planted file"
    );
    drain(daemon);
}

#[test]
fn a_removed_machine_keeps_running_nothing() {
    // A machine with no files of its own: joined, it seeds none either.
    let home = tempfile::TempDir::new().expect("a temp home");
    let server = Loopback::builder()
        .route("GET", "/api/machine", 401, REMOVED)
        .start();
    plant_membership(home.path(), server.base_url());

    let daemon = start_daemon(home.path());
    let out = cloud(home.path(), &[], server.base_url());
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("was removed from acme"),
        "{}",
        stderr(&out)
    );

    let out = run_subcommand_args(home.path(), &["reload"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "Config reloaded · no changes\n");
    assert_eq!(status_settles(home.path(), &[]), Ok(()));
    let out = drain(daemon);
    assert!(
        !config_dir(home.path()).exists(),
        "a joined daemon seeded the config dir"
    );
    // With no config in its files there is nothing to warn of.
    assert!(!stdout(&out).contains(NOT_RUN), "{}", stdout(&out));
    assert_eq!(not_run_records(home.path()), Vec::<String>::new());
}

#[test]
fn a_plain_http_server_is_warned_of_once_and_another_scheme_refused() {
    const UNENCRYPTED: &str = "travel unencrypted";
    let home = dir_with_config(NEUTRAL);
    let server = Loopback::builder()
        .route(
            "POST",
            "/api/machines",
            201,
            &format!(r#"{{"credential":"{CREDENTIAL}","organization":"acme","machine":"orbit"}}"#),
        )
        .route("GET", "/api/machine", 200, IDENTITY)
        .start();
    let warning = plain_warning(server.base_url());

    // A join and `afkd cloud` each warn once, on stderr alone.
    let out = cloud(home.path(), &["join", "--key", KEY], server.base_url());
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stderr(&out), warning);
    let out = cloud(home.path(), &[], server.base_url());
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stderr(&out), warning);

    // A daemon that starts joined warns once.
    let daemon = start_daemon(home.path());
    let out = drain(daemon);
    assert_eq!(
        stderr(&out).matches(&warning).count(),
        1,
        "{}",
        stderr(&out)
    );

    // An https server says nothing of it, even when it cannot be reached.
    let gone = closed_server().replacen("http://", "https://", 1);
    let home = dir_with_config(NEUTRAL);
    let out = cloud(home.path(), &["join", "--key", KEY], &gone);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).starts_with(&format!("afkd cloud join: cannot reach {gone}: ")),
        "{}",
        stderr(&out)
    );
    assert!(!stderr(&out).contains(UNENCRYPTED), "{}", stderr(&out));
    plant_membership(home.path(), &gone);
    let out = cloud(home.path(), &[], &gone);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).starts_with(&format!("afkd cloud: cannot reach {gone}: ")),
        "{}",
        stderr(&out)
    );
    assert!(!stderr(&out).contains(UNENCRYPTED), "{}", stderr(&out));

    // Any other scheme is refused before anything is sent or kept.
    let home = dir_with_config(NEUTRAL);
    let idle = Loopback::builder().start();
    let ftp = "ftp://127.0.0.1:21";
    for args in [&["join", "--key", KEY][..], &["join"]] {
        let out = cloud(home.path(), args, ftp);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert_eq!(
            stderr(&out),
            format!(
                "afkd cloud join: AFKD_CLOUD_URL is {ftp}: afkd's server is an https:// or \
                 http:// address\n"
            ),
            "{args:?}"
        );
        assert_eq!(stdout(&out), "", "{args:?}");
        assert!(!credential_file(home.path()).exists(), "{args:?}");
    }
    assert!(idle.captured().is_empty(), "nothing was sent");
}

#[test]
fn an_unreadable_credential_refuses_to_start_and_to_reload() {
    let home = home_with_files();
    fs::create_dir_all(state_dir(home.path())).expect("mk the state dir");
    fs::write(credential_file(home.path()), "{").expect("plant a broken file");
    let refused = wait_or_kill(spawn_headless(home.path(), &[]), BUDGET);
    assert_eq!(refused.status.code(), Some(1));
    let said = stderr(&refused);
    assert!(
        said.starts_with(&format!(
            "afkd: afkd's credential file {} does not parse: ",
            credential_file(home.path()).display()
        )),
        "{said}"
    );
    assert_eq!(ticks(home.path()), 0);

    // A running daemon whose file stops reading keeps the files it runs.
    fs::remove_file(credential_file(home.path())).expect("remove the broken file");
    let daemon = start_daemon(home.path());
    assert!(ticks_past(home.path(), 0), "ticker never ran");
    fs::write(credential_file(home.path()), "{").expect("break the file");
    let out = run_subcommand_args(home.path(), &["reload"]);
    assert_eq!(out.status.code(), Some(1));
    let said = stderr(&out);
    assert!(
        said.starts_with(&format!(
            "Reload failed · afkd's credential file {} does not parse: ",
            credential_file(home.path()).display()
        )) && said.ends_with(" · previous config still active\n"),
        "{said}"
    );
    let now = ticks(home.path());
    assert!(ticks_past(home.path(), now), "ticker stopped running");
    drain(daemon);
}
