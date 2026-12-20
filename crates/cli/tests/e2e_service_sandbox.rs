//! End-to-end tests for the service-level `jail NAME` setting, driven through the
//! real `afkd` binary (ADR-0015 §2, ADR-0011 §2).
//!
//! Two layers:
//!
//! - **Live (gated):** the setting genuinely confines `on_start` / `on_run` through the
//!   production `afkd` supervised-run lifecycle, and a confined line gets only the daemon's
//!   environment variables its sandbox passes on. Gated on `bwrap` + usable unprivileged
//!   user namespaces (skips loudly otherwise, exactly like
//!   `crates/cli/tests/live_bwrap_confinement.rs`); the always-on structural wiring test
//!   (`afkd_engine`'s `lifecycle_bodies_run_under_the_service_sandbox`) plus that confiner
//!   suite carry the non-gated proof.
//!
//! - **Booted (lightly gated):** the property over **empty** lifecycle bodies mints no
//!   run dir and writes no line of a tree. Nothing ever spawns inside the sandbox
//!   there, so no namespace is created and the gate is only `bwrap` on `PATH` — what
//!   the daemon itself fails closed on (`confinement::bwrap_available`) before it will
//!   boot a config applying a policy.
//!
//! Note: a confined spawn needs an **absolute** working dir — bwrap can only bind
//! absolute paths. A *relative* `work_dir` (or the default `.`) leaves a confined body
//! with no writable cwd inside the sandbox, so the live test sets an absolute `work_dir`
//! and binds it `read_write` in the policy, which is also what keeps the "`work_dir` is not
//! under a path the jail binds" warning (reference §8.2) quiet.

use std::time::Duration;

use crate::common::*;

// ── Live (gated): the property confines on_start / on_run ────────────────────

/// Skips-or-runs gate: `bwrap` present AND unprivileged user namespaces usable here
/// (a nested sandbox may deny `--unshare-net`/userns). Mirrors
/// `live_bwrap_confinement::can_run_live` — skips loudly rather than silently
/// passing or failing when the host cannot confine. The bind set **and the namespace
/// flags** mirror the real launch plan (the backend reconstructs the host's usrmerge
/// symlinks over `/usr`, and always unshares the pid namespace): a gate that probed
/// less than the real spawn needs would let a host that denies `CLONE_NEWPID` past
/// it, turning a legitimate skip into a red.
fn can_confine() -> bool {
    let ok = std::process::Command::new("bwrap")
        .args([
            "--ro-bind",
            "/usr",
            "/usr",
            "--symlink",
            "usr/bin",
            "/bin",
            "--symlink",
            "usr/lib",
            "/lib",
            "--symlink",
            "usr/lib",
            "/lib64",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--unshare-net",
            "--unshare-pid",
            "--unshare-user",
            "/usr/bin/true",
        ])
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        eprintln!(
            "SKIP e2e_service_sandbox live: `bwrap` + unprivileged user namespaces not \
             usable here. The structural wiring test \
             (afkd_engine's lifecycle_bodies_run_under_the_service_sandbox) + the \
             live confiner suite (live_bwrap_confinement) remain the proof."
        );
    }
    ok
}

/// A home whose `worker` confines all three slots through the whole-service `jail NAME`
/// property: each body writes a permitted marker into its read-write working dir and
/// attempts a blocked write to an out-of-grant absolute path, under `network []` +
/// `read_only [ "/usr", "/etc/ssl" ]` + `read_write [ <work> ]`. Driven to the drain
/// (which runs `on_stop`), returning the home and its `work` and `leakzone` dirs.
///
/// `work_dir` is **absolute** (a confined spawn needs an absolute cwd to bind — see
/// the module note), so this builds its home dir by hand rather than through
/// `dir_with_config` (which cannot know the temp path in time to bake it into the
/// config).
fn run_confined_lifecycle() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let home = tempfile::TempDir::new().expect("home dir");
    let afkd = config_dir(home.path());
    std::fs::create_dir_all(&afkd).expect("mk the config dir");
    // The service working dir (granted read-write) — absolute so the confiner can bind it.
    let work = home.path().join("work");
    std::fs::create_dir_all(&work).expect("mk work");
    // An out-of-grant zone: a sibling of the working dir, created on the host so a
    // leak would be visible, but never named in the policy and not bound — so every
    // confined write to it must fail.
    let leak = home.path().join("leakzone");
    std::fs::create_dir_all(&leak).expect("mk leakzone");

    // Each body writes a permitted marker into the working dir, then attempts a
    // blocked write to the out-of-grant zone (`|| true` so the command still exits 0,
    // isolating the assertion to the on-disk effect). The `on_run` once-guard keeps the
    // marker set idempotent across however many times the 200ms interval runs.
    let config = format!(
        r#"import "afkd"; import "svc:interval"

confined :: jail {{
  network    []
  read_only  [ "/usr", "/etc/ssl" ]
  read_write [ "{work}" ]
}}

worker :: service(interval) {{
  every    200ms
  work_dir "{work}"
  jail     confined

  on_start proc() {{
    $ touch on_start.ok; ( touch '{leak}/on_start.leak' ) 2>/dev/null || true
  }}

  on_run proc(run: afkd.Run) {{
    match sh("test ! -f on_run.ok") {{
      Ok(_) => {{
        $ touch on_run.ok; ( touch '{leak}/on_run.leak' ) 2>/dev/null || true
      }}
      Err(_) => {{ }}
    }}
  }}

  on_stop proc() {{
    $ touch on_stop.ok; ( touch '{leak}/on_stop.leak' ) 2>/dev/null || true
  }}
}}
"#,
        work = work.display(),
        leak = leak.display(),
    );
    std::fs::write(afkd.join("daemon.afk"), &config).expect("write config");

    // Wait until the on_run run produced `on_run.ok` (relative to the home cwd, it
    // lands in the absolute working dir), then quit — the graceful drain runs on_stop.
    let out = run_observing(home.path(), "work/on_run.ok");
    assert_eq!(
        out.status.code(),
        Some(0),
        "graceful drain exits 0; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    (home, work, leak)
}

/// The whole-service `jail NAME` property confines **`on_start` AND `on_run`**
/// behaviourally: each permitted write lands and each blocked one is denied — proven
/// on-disk, not asserted structurally.
#[test]
fn service_sandbox_property_confines_on_start_and_on_run() {
    if !can_confine() {
        return;
    }
    let (_home, work, leak) = run_confined_lifecycle();

    for slot in ["on_start", "on_run"] {
        assert!(
            work.join(format!("{slot}.ok")).exists(),
            "the confined `{slot}` body ran and its permitted write landed"
        );
        assert!(
            !leak.join(format!("{slot}.leak")).exists(),
            "an out-of-grant write leaked from `{slot}` — confinement breach"
        );
    }
}

/// A confined `$` line gets none of the daemon's environment variables but the ones its
/// sandbox stack passes on, beside what the config sets for the run, the service's `env` and
/// afkd's own `AFKD_SCRATCH_DIR`: nothing with no `env`, the daemon's `PATH` where `env`
/// lists it and not a listed name the daemon lacks, and in two sandboxes only the names both
/// list. The same run's unconfined line still gets the daemon's whole environment. The
/// daemon holds two names only one level each lists, so a leak of either would show.
#[test]
fn a_sandbox_passes_only_the_variables_it_names() {
    if !can_confine() {
        return;
    }
    let home = tempfile::TempDir::new().expect("home dir");
    let afkd = config_dir(home.path());
    std::fs::create_dir_all(&afkd).expect("mk the config dir");
    let work = home.path().join("work — 作業");
    std::fs::create_dir_all(&work).expect("mk work");
    assert_eq!(std::env::var_os("AFKD_E2E_UNSET"), None, "nothing sets it");
    let config = format!(
        r#"import "afkd"; import "svc:interval"

JAIL_RO :: [ "/usr", "/etc/ssl" ]
WORK    :: "{work}"

bare :: jail {{
  network    []
  read_only  JAIL_RO
  read_write WORK
}}

pathed :: jail {{
  network    []
  read_only  JAIL_RO
  read_write WORK
  env        [ "PATH", "AFKD_E2E_UNSET" ]
}}

outer :: jail {{
  network    []
  read_only  JAIL_RO
  read_write WORK
  env        [ "PATH", "AFKD_E2E_OUTER_ONLY" ]
}}

inner :: jail {{
  network []
  env       [ "PATH", "AFKD_E2E_INNER_ONLY" ]
}}

printer :: service(interval) {{
  every    200ms
  work_dir WORK
  env {{ DEPLOY_REGION: "大阪 — ✓" }}

  on_run proc(run: afkd.Run) {{
    match sh("test ! -f done.marker") {{
      Ok(_) => {{
        $ /usr/bin/env -0 > open.env
        jailed bare {{
          $ /usr/bin/env -0 > bare.env
        }}
        jailed pathed {{
          $ /usr/bin/env -0 > pathed.env
        }}
        jailed outer {{
          jailed inner {{
            $ /usr/bin/env -0 > nested.env
          }}
        }}
        $ touch done.marker
      }}
      Err(_) => {{ }}
    }}
  }}
}}
"#,
        work = work.display(),
    );
    std::fs::write(afkd.join("daemon.afk"), &config).expect("write config");

    let out = run_observing_with_env(
        home.path(),
        &[
            ("AFKD_E2E_OUTER_ONLY", "outer — 外"),
            ("AFKD_E2E_INNER_ONLY", "inner — 内"),
        ],
        "work — 作業/done.marker",
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "graceful drain exits 0; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // What each line's shell sets for itself is not the daemon's, so it is set aside.
    let read = |name: &str| -> std::collections::BTreeMap<String, String> {
        let bytes = std::fs::read(work.join(name)).expect("the line wrote its environment");
        String::from_utf8(bytes)
            .expect("UTF-8 variables")
            .split_terminator('\0')
            .map(|pair| pair.split_once('=').expect("NAME=value"))
            .filter(|(key, _)| !["PWD", "OLDPWD", "SHLVL", "_"].contains(key))
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect()
    };
    let open = read("open.env");
    for (name, value) in [
        ("AFKD_E2E_OUTER_ONLY", "outer — 外"),
        ("AFKD_E2E_INNER_ONLY", "inner — 内"),
        ("DEPLOY_REGION", "大阪 — ✓"),
    ] {
        // Names only: the daemon's own environment may hold a credential.
        assert_eq!(
            open.get(name).map(String::as_str),
            Some(value),
            "{:?}",
            open.keys().collect::<Vec<_>>()
        );
    }
    let scratch = open
        .get("AFKD_SCRATCH_DIR")
        .expect("the run's scratch dir")
        .clone();
    let config_set = [
        ("AFKD_SCRATCH_DIR", scratch.as_str()),
        ("DEPLOY_REGION", "大阪 — ✓"),
    ];
    let path = std::env::var("PATH").expect("the daemon's PATH");
    for (file, daemon) in [
        ("bare.env", &[][..]),
        ("pathed.env", &[("PATH", path.as_str())][..]),
        ("nested.env", &[("PATH", path.as_str())][..]),
    ] {
        let expected: std::collections::BTreeMap<String, String> = config_set
            .iter()
            .chain(daemon)
            .map(|&(name, value)| (name.to_owned(), value.to_owned()))
            .collect();
        let got = read(file);
        // Names first, so a leak shows which of the daemon's variables leaked and never
        // their values, which may be a credential.
        assert_eq!(
            got.keys().collect::<Vec<_>>(),
            expected.keys().collect::<Vec<_>>(),
            "{file}"
        );
        assert_eq!(got, expected, "{file}");
    }
}

/// Whether a sandbox with a network list can start here, which a service's own sandbox
/// needs for every line it confines, the guard and the marker included. Mirrors
/// `e2e_sandbox_network::can_run`: skips loudly when this run is itself inside a sandbox
/// with a list, or when the launcher cannot raise its walls.
fn can_list() -> bool {
    if std::env::var_os("AFKD_SANDBOX_PROXY").is_some() {
        eprintln!(
            "SKIP e2e_service_sandbox listed: this run is inside a sandbox with a network \
             list, where a nested one fails closed by design."
        );
        return false;
    }
    let check = std::process::Command::new(env!("CARGO_BIN_EXE_afkd"))
        .args(["jail-net", "--check"])
        .output()
        .expect("the afkd binary runs");
    if !check.status.success() {
        eprintln!(
            "SKIP e2e_service_sandbox listed: the launcher cannot raise its walls here: {}",
            String::from_utf8_lossy(&check.stderr).trim()
        );
        return false;
    }
    true
}

/// A home with a work dir and, beside it, a read-only file holding unicode text that
/// neither the work dir nor the run's scratch dir holds: only a sandbox that binds the
/// file's dir reaches it. Returns the home, the work dir, the file's dir and the file.
fn home_with_an_outer_only_file() -> (
    tempfile::TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
) {
    let home = tempfile::TempDir::new().expect("home dir");
    std::fs::create_dir_all(config_dir(home.path())).expect("mk the config dir");
    let work = home.path().join("work — 作業");
    std::fs::create_dir_all(&work).expect("mk work");
    let outer = home.path().join("outer only — 外側");
    std::fs::create_dir_all(&outer).expect("mk the outer dir");
    let file = outer.join("note — メモ.txt");
    std::fs::write(&file, OUTER_NOTE).expect("write the note");
    (home, work, outer, file)
}

/// What the file only the outer sandbox binds holds.
const OUTER_NOTE: &str = "外側だけが束ねる — only the outer sandbox binds this\n";

/// A sandbox nested in another that names no path keeps the outer one's paths, as one that
/// sets no `env` keeps the outer one's names: the inner line runs a program under `/usr`
/// and reads a file only the outer binds, though the inner one only sets `network [ ]`.
#[test]
fn a_nested_sandbox_naming_no_path_keeps_the_outer_paths() {
    if !can_confine() {
        return;
    }
    let (home, work, outer, file) = home_with_an_outer_only_file();
    let config = format!(
        r#"import "afkd"; import "svc:interval"

WORK :: "{work}"

repo_like :: jail {{
  network    "index.crates.io:443"
  read_only  [ "/usr", "/etc/ssl", "{outer}" ]
  read_write WORK
}}

offline :: jail {{
  network [ ]
}}

reader :: service(interval) {{
  every    200ms
  work_dir WORK

  on_run proc(run: afkd.Run) {{
    match sh("test ! -f done.marker") {{
      Ok(_) => {{
        jailed repo_like {{
          jailed offline {{
            $ /usr/bin/cat '{file}' > nested.out
          }}
        }}
        $ touch done.marker
      }}
      Err(_) => {{ }}
    }}
  }}
}}
"#,
        work = work.display(),
        outer = outer.display(),
        file = file.display(),
    );
    std::fs::write(config_dir(home.path()).join("daemon.afk"), &config).expect("write config");

    let out = run_observing(home.path(), "work — 作業/done.marker");
    assert_eq!(
        out.status.code(),
        Some(0),
        "graceful drain exits 0; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(work.join("nested.out")).expect("the inner line read the file"),
        OUTER_NOTE
    );
}

/// The reference's nested example (§8.2) runs as written but for `cargo`, which is not
/// under `/usr` on every host: `repo_jail` is the service's sandbox and `no_network` nests
/// in it, naming no path, so the inner line still finds the program under `/usr` and the
/// file only `repo_jail` binds.
#[test]
fn the_reference_nested_sandbox_example_runs() {
    if !can_confine() || !can_list() {
        return;
    }
    let (home, work, outer, file) = home_with_an_outer_only_file();
    let config = format!(
        r#"import "afkd"; import "svc:interval"

WORK :: "{work}"

repo_jail :: jail {{
  network    "static.crates.io:443", "index.crates.io:443"
  read_write WORK
  read_only  "/usr/", "/etc/ssl/", "{outer}"
  env        "HOME", "PATH"
}}

no_network :: jail {{
  network [ ]
}}

ship :: service(interval) {{
  every    200ms
  work_dir WORK
  jail     repo_jail

  on_run proc(run: afkd.Run) {{
    match sh("test ! -f done.marker") {{
      Ok(_) => {{
        jailed no_network {{
          $ /usr/bin/cat '{file}' > offline.out
        }}
        $ touch done.marker
      }}
      Err(_) => {{ }}
    }}
  }}
}}
"#,
        work = work.display(),
        outer = outer.display(),
        file = file.display(),
    );
    std::fs::write(config_dir(home.path()).join("daemon.afk"), &config).expect("write config");

    let out = run_observing(home.path(), "work — 作業/done.marker");
    assert_eq!(
        out.status.code(),
        Some(0),
        "graceful drain exits 0; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(work.join("offline.out")).expect("the inner line read the file"),
        OUTER_NOTE
    );
}

/// A `jailed` block used as a value gives its last line, and confines only what is inside it:
/// the block writes a file under the jail's read-write dir and reads it back, its value is
/// held by a local that the unconfined `echo` after the block prints, and the run tree shows
/// a `Sandbox` node that holds the one command inside the block and not the `echo`.
#[test]
fn a_jailed_block_gives_its_value_and_its_node_holds_only_its_command() {
    if !can_confine() {
        return;
    }
    let home = tempfile::TempDir::new().expect("home dir");
    std::fs::create_dir_all(config_dir(home.path())).expect("mk the config dir");
    let work = home.path().join("work — 作業");
    std::fs::create_dir_all(&work).expect("mk work");
    let payload = "レポート — ✓ ünï";
    let config = format!(
        r##"import "afkd"; import "std:fs"; import "svc:interval"

WORK :: "{work}"

build_jail :: jail {{
  network    []
  read_only  [ "/usr", "/etc/ssl" ]
  read_write WORK
}}

builder :: service(interval) {{
  every     200ms
  keep_runs Always
  work_dir  WORK

  on_run proc(run: afkd.Run) {{
    match sh("test ! -f done.marker") {{
      Ok(_) => {{
        dir := WORK
        report := jailed build_jail {{
          $ printf '%s' '{payload}' > "#{{dir}}/report.txt"
          ok(fs.read_file("#{{dir}}/report.txt")) ?? ""
        }}
        $ echo #{{report}}
        $ touch done.marker
      }}
      Err(_) => {{ }}
    }}
  }}
}}
"##,
        work = work.display(),
    );
    std::fs::write(config_dir(home.path()).join("daemon.afk"), &config).expect("write config");

    let out = run_observing(home.path(), "work — 作業/done.marker");
    assert_eq!(
        out.status.code(),
        Some(0),
        "graceful drain exits 0; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(work.join("report.txt")).expect("the block wrote its report"),
        payload
    );

    // The value reached the line after the block, which prints it unconfined.
    let logs: String = run_logs(home.path(), "builder")
        .iter()
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .collect();
    assert!(
        logs.lines()
            .any(|line| line.contains("[echo]") && line.contains(payload)),
        "the echo after the block printed the block's value; run.log=\n{logs}"
    );

    // The run tree: one `Sandbox` node, holding the `printf` and nothing after the block.
    // One run's own trace, node ids being each run's own.
    let runs: Vec<Vec<serde_json::Value>> = run_traces(home.path(), "builder")
        .iter()
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .map(|body| {
            body.lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .filter(|event| event["ev"] == "opened")
                .collect()
        })
        .collect();
    let events = runs
        .iter()
        .find(|events| events.iter().any(|event| event["kind"] == "sandbox"))
        .expect("a run opened a Sandbox node");
    let sandbox = events
        .iter()
        .find(|event| event["kind"] == "sandbox")
        .expect("the block opened a Sandbox node");
    assert_eq!(sandbox["label"], "build_jail");
    let held: Vec<(&str, &str)> = events
        .iter()
        .filter(|event| event["parent"] == sandbox["id"])
        .map(|event| {
            (
                event["kind"].as_str().expect("a kind"),
                event["label"].as_str().expect("a label"),
            )
        })
        .collect();
    assert_eq!(held.len(), 1, "the node holds one command: {held:?}");
    assert!(
        held[0].0 == "cmd" && held[0].1.starts_with("printf"),
        "the node holds the block's `printf`: {held:?}"
    );
    let echo = events
        .iter()
        .find(|event| {
            event["kind"] == "cmd"
                && event["label"]
                    .as_str()
                    .is_some_and(|label| label.starts_with("echo"))
        })
        .expect("the echo after the block opened a node");
    assert_ne!(
        echo["parent"], sandbox["id"],
        "the echo after the block is not inside the Sandbox node"
    );
}

// ── Live (gated): a sandboxed on_start where the service has never run ───────

/// A service of the plugin trigger `@acme/steady`, which never fires, whose `on_start` spawns
/// in a jail: with no run of its own yet, the dir the jail binds is one afkd must make.
const STEADY_SANDBOXED: &str = r#"import "afkd"
import "@acme/steady"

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

/// The row `afk status` prints under `home` for the service `name`, empty for none.
fn status_row_of(home: &std::path::Path, name: &str) -> String {
    let out = run_subcommand_args(home, &["status"]);
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find(|line| line.split_whitespace().next() == Some(name))
        .unwrap_or_default()
        .to_owned()
}

/// Waits for `name` to read idle under `home`, which a service does once its `on_start` ran
/// clean, the daemon log shown if it never does.
fn wait_idle(home: &std::path::Path, name: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !status_row_of(home, name).contains("idle") {
        let said = std::fs::read_to_string(daemon_log(home)).unwrap_or_default();
        assert!(
            std::time::Instant::now() < deadline,
            "{name} never read idle: {:?}\n{said}",
            status_row_of(home, name)
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Waits for the daemon log to hold `service NAME: armed` exactly `times` times, the log shown
/// if it never does. The daemon writes the line only after the service's `on_start` has ended
/// clean, which makes it the edge that says a restart took effect: the row before it may still be
/// the old one.
fn wait_armed(home: &std::path::Path, name: &str, times: usize) {
    let line = format!("service {name}: armed");
    let armed = || {
        std::fs::read_to_string(daemon_log(home))
            .unwrap_or_default()
            .matches(&line)
            .count()
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while armed() < times {
        let said = std::fs::read_to_string(daemon_log(home)).unwrap_or_default();
        assert!(
            std::time::Instant::now() < deadline,
            "`{line}` never reached {times} lines:\n{said}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let said = std::fs::read_to_string(daemon_log(home)).unwrap_or_default();
    assert_eq!(
        said.matches(&line).count(),
        times,
        "`{line}` was written more than {times} times:\n{said}"
    );
}

/// The daemon log holds no `on_start` fault and no `bwrap` line.
fn assert_no_jail_crash(home: &std::path::Path) {
    let said = std::fs::read_to_string(daemon_log(home)).unwrap_or_default();
    assert!(!said.contains("on_start failed"), "{said}");
    assert!(!said.contains("bwrap"), "{said}");
}

/// A service whose trigger is a plugin makes no run dir of its own before its `on_start`, yet
/// its jail binds one: on a fresh home afkd makes it for the body, the service goes on to idle,
/// and with the default `keep_runs` the dir goes away again as a run's own does. A restart,
/// which finds the dir gone, starts it the same way.
#[test]
fn a_sandboxed_on_start_runs_where_the_service_has_never_run_and_leaves_no_dir() {
    if !sandbox_confinement_usable() {
        return;
    }
    let dir = dir_with_config(STEADY_SANDBOXED);
    let home = dir.path();
    steady_trigger(home);
    let daemon = spawn_headless(home, &[]);
    assert!(
        wait_for(&socket_path(home), Duration::from_secs(20)),
        "the daemon never bound its control socket"
    );

    wait_idle(home, "hold");
    wait_armed(home, "hold", 1);
    assert_no_jail_crash(home);
    assert!(
        !runs_root(home).join("hold").exists(),
        "a machine that keeps no runs is left the dir `on_start` ran in"
    );

    let out = run_subcommand_args(home, &["restart", "hold"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the restart; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The restart's `on_start` has ended once the second `armed` line is written. The row is
    // then waited for, never read once: a poll in flight reads `checking`.
    wait_armed(home, "hold", 2);
    wait_idle(home, "hold");
    assert_no_jail_crash(home);
    assert!(
        !runs_root(home).join("hold").exists(),
        "and the restart leaves none either"
    );

    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, Duration::from_secs(20));
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
}

// ── Booted (gated on `bwrap` on PATH): empty bodies mint nothing ─────────────

/// Skips-or-runs gate for the section below: `bwrap` merely **on `PATH`**, no exec.
/// Mirrors `afkd_app::confinement::bwrap_available`, which is the predicate the daemon
/// itself fails closed on (ADR-0011 §5) — a config applying a policy refuses to boot on
/// a host without the binary. Deliberately *not* [`can_confine`]: that execs a real
/// `--unshare-user` namespace, and these fixtures never spawn anything inside the
/// sandbox, so a host with unusable user namespaces still runs this test correctly.
fn bwrap_on_path() -> bool {
    let ok = cfg!(target_os = "linux")
        && std::env::var_os("PATH").is_some_and(|path| {
            std::env::split_paths(&path).any(|dir| dir.join("bwrap").is_file())
        });
    if !ok {
        eprintln!(
            "SKIP e2e_service_sandbox booted: no `bwrap` on PATH, so a config applying a \
             sandbox policy will not boot here. The hermetic app-crate test \
             (afkd_app::wrap_service_sandbox_leaves_an_empty_body_unwrapped, the one helper \
             every lifecycle body takes) remains the proof."
        );
    }
    ok
}

/// The whole-service `jail NAME` property over **empty** lifecycle bodies leaves
/// nothing on disk. Wrapping an empty `on_start`/`on_stop` in one sandbox scope would
/// make the body non-empty at the minting seam, so every arm and every stop would write
/// a run dir holding a one-node `trace.jsonl` and a `run.log` of its tree — a record of
/// nothing.
///
/// Three services, driven together so one daemon covers both halves: `boxed_none` never
/// runs, so *any* dir under it is lifecycle litter; `boxed_empty` runs an empty
/// `on_run proc(run: afkd.Run) { }` on a fast interval, so its dirs exist (a run is still a run)
/// but must be free of any line of a tree; `driver` is the unsandboxed sentinel that proves
/// the daemon actually booted and reached a run.
#[test]
fn service_sandbox_empty_bodies_mint_no_run_dir_and_write_no_tree_line() {
    if !bwrap_on_path() {
        return;
    }

    let dir = dir_with_config(
        r#"import "afkd"; import "svc:interval"; import "svc:manual"

locked :: jail {
  network []
}

boxed_none :: service(manual) {
  jail      locked
  keep_runs Always

  on_start proc() {
  }

  on_run proc(run: afkd.Run) {
    $ true
  }

  on_stop proc() {
  }
}

boxed_empty :: service(interval) {
  every     100ms
  jail      locked
  keep_runs Always

  on_run proc(run: afkd.Run) {
  }
}

driver :: service(interval) {
  every 100ms

  on_run proc(run: afkd.Run) {
    match sh("test ! -f done.marker") {
      Ok(_) => {
        $ touch done.marker
      }
      Err(_) => { }
    }
  }
}
"#,
    );

    let out = run_observing(dir.path(), DONE);
    assert_eq!(
        out.status.code(),
        Some(0),
        "graceful drain exits 0; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // The arm and the stop each call `run_body` for a body the property does not
    // wrap, so the service segment is never created at all.
    let runs = runs_root(dir.path());
    assert!(
        !runs.join("boxed_none").exists(),
        "a sandboxed service with empty lifecycle bodies mints no run dir; it holds {:?}",
        std::fs::read_dir(runs.join("boxed_none"))
            .map_or_default(|d| d.map(|e| e.unwrap().file_name()).collect::<Vec<_>>()),
    );

    // The runs of an empty `on_run proc(run: afkd.Run) { }` still mint their dirs (`run_once` is
    // untouched), but the body is empty all the way down: no line of the tree written into the
    // `run.log`, and no node opened — so the lazily-created `trace.jsonl` never appears.
    let logs = run_logs(dir.path(), "boxed_empty");
    assert!(
        !logs.is_empty(),
        "the 100ms interval ran at least once, so the run dirs are there to inspect",
    );
    for log in &logs {
        let body = std::fs::read_to_string(log).expect("read a run's run.log");
        assert!(
            !body.contains("[boxed_empty]"),
            "an empty `on_run proc(run: afkd.Run) {{ }}` under the property writes no line of its tree; {log:?} holds:\n{body}",
        );
    }
    assert!(
        run_traces(dir.path(), "boxed_empty").is_empty(),
        "…and opens no node, so no trace file is created: {:?}",
        run_traces(dir.path(), "boxed_empty"),
    );
}

/// A sandbox with a memory ceiling on a daemon that cannot make scopes — here one whose
/// service manager does not answer, its buses pointed at nothing — refuses its step rather than
/// run it uncapped, and the run's log says why. The refusal comes before any confinement, so
/// the gate is only the daemon booting a config applying a policy. The hermetic chokepoint test
/// (`afkd_system::subprocess`'s `an_explicit_ceiling_without_cgroups_fails_closed`) covers it
/// on every host.
#[test]
fn a_memory_sandbox_refuses_its_step_where_afkd_cannot_make_scopes() {
    if !bwrap_on_path() {
        return;
    }
    let dir = dir_with_config(
        r#"import "afkd"; import "svc:interval"

capped :: jail {
  network []
  memory  "64M"
  swap    "0"
}

hog :: service(interval) {
  every   100ms
  jail    capped

  on_run proc(run: afkd.Run) {
    $ echo "決して — never"; touch hog.ran
  }
}

driver :: service(interval) {
  every 100ms

  on_run proc(run: afkd.Run) {
    match sh("test ! -f done.marker") {
      Ok(_) => {
        $ touch done.marker
      }
      Err(_) => { }
    }
  }
}
"#,
    );
    let out = run_observing_with_env(
        dir.path(),
        &[
            ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent"),
            ("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nonexistent"),
        ],
        DONE,
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "graceful drain exits 0; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !dir.path().join("hog.ran").exists(),
        "the capped step never ran"
    );
    // The reason in the middle depends on the host the test runs on, so only the frame is
    // asserted: it is worded by the `cgroup` unit tests.
    let refusal_head = "a jail here sets a memory ceiling, but afkd cannot make cgroups:";
    let refusal_tail = "; refusing to spawn uncapped";
    // The log's tree says the step failed, under the step, and why as far as a line goes: it is
    // cut at 120 columns, an `…` at the cut.
    let logs = run_logs(dir.path(), "hog");
    let step = r#"$ echo "決して — never"; touch hog.ran"#;
    assert!(
        logs.iter().any(|log| {
            std::fs::read_to_string(log).is_ok_and(|body| {
                // The label is aligned to the longest service name, `driver`: padded, then
                // one space before the line.
                let pad = " ".repeat("driver".len() - "hog".len() + 1);
                let tree: Vec<&str> = body
                    .lines()
                    .filter_map(|line| line.split_once("[hog]"))
                    .filter_map(|(_, rest)| rest.strip_prefix(pad.as_str()))
                    .collect();
                tree.windows(3).any(|w| {
                    w[0] == "on_run"
                        && w[1] == format!("  {step}")
                        && w[2].starts_with("    ✗ echo ")
                        && w[2].contains(" failed: could not launch /bin/sh: a jail here")
                })
            })
        }),
        "a hog run's log names the failed step: {logs:?}"
    );
    // ...and its trace holds the refusal: whole, or cut where a host error is cut, at 200
    // characters, an `…` at the cut. The reason in the middle names this host's cgroup when
    // the test runs in a unit, which can be long enough to take the tail with it.
    let traces = run_traces(dir.path(), "hog");
    assert!(
        traces.iter().any(|trace| {
            std::fs::read_to_string(trace).is_ok_and(|body| {
                body.find(refusal_head).is_some_and(|at| {
                    let line = body[at..].lines().next().unwrap_or_default();
                    line.contains(refusal_tail) || line.contains("…")
                })
            })
        }),
        "a hog run's trace names the refusal: {traces:?}"
    );
}

// ── Live (no gate): the built-in jail `unconfined` needs no backend ──────────

/// A variable only the daemon's environment holds, which an unconfined line and agent see.
const DAEMON_ONLY: &str = "外 — daemon only ✓ ünï";

/// A directory holding a stub `claude` that answers `--version`, writes the value of
/// `$AFKD_DAEMON_ONLY` to `out` and prints a successful run's envelope. It uses shell
/// builtins only, so it runs with its own directory as the whole `PATH`.
fn stub_claude_recording_the_daemons_variable(out: &std::path::Path) -> tempfile::TempDir {
    let dir = tempfile::TempDir::new().expect("tempdir for a stub claude");
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo "afkd-stub-claude 0.0.0"; exit 0; fi
printf '%s' "$AFKD_DAEMON_ONLY" > '{out}'
printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"result":"done","num_turns":1}}'
"#,
        out = out.display()
    );
    write_executable(&dir.path().join("claude"), script);
    dir
}

/// Whether no `bwrap` is reachable on `path`.
fn no_bwrap_on(path: &std::path::Path) -> bool {
    std::env::split_paths(path.as_os_str()).all(|dir| !dir.join("bwrap").exists())
}

/// A service whose `jail` is the built-in `unconfined` runs on a host with no `bwrap` on the
/// `PATH` (reference §8.3): its agent and its `$` line both see a variable only the daemon's
/// environment holds, the daemon drains clean and logs no refusal, and the run tree holds a
/// `Sandbox` node labelled `unconfined`. A script's `jailed unconfined { … }` block does the
/// same under `afkd FILE`.
#[test]
fn the_built_in_jail_unconfined_runs_with_no_backend() {
    let home = tempfile::TempDir::new().expect("home dir");
    let home = home.path();
    std::fs::create_dir_all(config_dir(home)).expect("mk the config dir");
    let work = home.join("work — 作業");
    std::fs::create_dir_all(&work).expect("mk work");

    // The service: an agent send and a `$` line each record the daemon-only variable.
    let agent_out = work.join("agent.out");
    let shell_out = work.join("shell.out");
    let stub = stub_claude_recording_the_daemons_variable(&agent_out);
    assert!(
        no_bwrap_on(stub.path()),
        "a `bwrap` is reachable on the PATH"
    );
    let config = format!(
        r#"import "afkd"; import "svc:interval"; import "ai:claude"

helper :: agent(claude) {{ timeout 5m }}

worker :: service(interval) {{
  every     200ms
  keep_runs Always
  work_dir  "{work}"
  jail      unconfined

  on_run proc(run: afkd.Run) {{
    _ = ask helper("fix the ünï 日本 test")
    $ printf '%s' "$AFKD_DAEMON_ONLY" > shell.out
  }}
}}
"#,
        work = work.display(),
    );
    std::fs::write(daemon_afk(home), &config).expect("write config");
    let path = stub.path().to_str().expect("a UTF-8 path");
    let daemon = spawn_headless_with_env(
        home,
        &[],
        &[("PATH", path), ("AFKD_DAEMON_ONLY", DAEMON_ONLY)],
    );
    let wrote = wait_for(&shell_out, Duration::from_secs(20));
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, Duration::from_secs(20));
    let said = std::fs::read_to_string(daemon_log(home)).unwrap_or_default();
    assert!(wrote, "no run wrote its line; log=\n{said}");
    assert_eq!(
        out.status.code(),
        Some(0),
        "graceful drain exits 0; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    for file in [&agent_out, &shell_out] {
        assert_eq!(
            std::fs::read_to_string(file).unwrap_or_default(),
            DAEMON_ONLY,
            "{}; log=\n{said}",
            file.display()
        );
    }
    assert!(!said.contains("bwrap"), "{said}");
    assert!(!said.to_lowercase().contains("refus"), "{said}");

    // A run's trace opened a `Sandbox` node labelled `unconfined`.
    let opened_unconfined = run_traces(home, "worker")
        .iter()
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .flat_map(|body| body.lines().map(str::to_owned).collect::<Vec<_>>())
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(&line).ok())
        .any(|event| {
            event["ev"] == "opened" && event["kind"] == "sandbox" && event["label"] == "unconfined"
        });
    assert!(
        opened_unconfined,
        "no run opened an `unconfined` Sandbox node"
    );

    // The script: `main` sends to the agent and runs the same line inside the block.
    let script_agent_out = work.join("script-agent.out");
    let script_shell_out = work.join("script-shell.out");
    let script_stub = stub_claude_recording_the_daemons_variable(&script_agent_out);
    assert!(
        no_bwrap_on(script_stub.path()),
        "a `bwrap` is reachable on the PATH"
    );
    let script = work.join("unconfined.afk");
    std::fs::write(
        &script,
        r#"import "afkd"; import "ai:claude"

helper :: agent(claude) { timeout 5m }

main :: proc() {
  jailed unconfined {
    _ = ask helper("fix the ünï 日本 test")
    $ printf '%s' "$AFKD_DAEMON_ONLY" > script-shell.out
  }
}
"#,
    )
    .expect("write the script");
    let mut cmd = std::process::Command::new(afk_path());
    clear_layout_env(&mut cmd)
        .current_dir(&work)
        .envs(home_env(home))
        .env("PATH", script_stub.path())
        .env("AFKD_DAEMON_ONLY", DAEMON_ONLY)
        .arg(&script)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let out = wait_or_kill(
        Daemon::new(cmd.spawn().expect("spawn the script")),
        Duration::from_secs(60),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "the script; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    for file in [&script_agent_out, &script_shell_out] {
        assert_eq!(
            std::fs::read_to_string(file).unwrap_or_default(),
            DAEMON_ONLY,
            "{}; stderr=\n{}",
            file.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
