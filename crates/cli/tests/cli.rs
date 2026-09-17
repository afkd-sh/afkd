//! End-to-end tests of the `afkd` binary: every routing mode and every
//! run-mode configuration fault, asserting an output substring and the EXACT
//! process exit code (0 success / 1 failure / 2 usage), per ADR-0003.
//!
//! The boundary is mocked at the filesystem. Since ADR-0020 §2 the **default**
//! config is absolute (no longer a CWD-relative `afkd.conf`), and since ADR-0075 it
//! lives in afkd's config directory — `$HOME/.config/afkd/afkd.conf` — so a
//! no-`[PATH]` invocation must NOT depend on the developer's real `$HOME`: every such
//! test runs the binary with `HOME` pointed at a fresh temp home and every other
//! anchor cleared, seeded (or not) at `<home>/.config/afkd/afkd.conf`. Tests that operate
//! on a *specific* file instead pass the explicit positional `[PATH]` (ADR-0018),
//! which overrides the default and needs no `$HOME` control. No real worker is ever
//! contacted — the run mode only describes services and the fault paths never reach
//! the worker seam.

mod common;

use assert_cmd::Command;
use common::{bin_dir_with_stubs, Daemon};
use predicates::prelude::*;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};
use std::time::Duration;
use tempfile::TempDir;

/// The compile-time version string the binary prints (e.g. `0.1.0`).
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// A binary command whose working directory is `dir`. Used for the routing/info
/// paths (help, version, no-args, unrecognized) that never load a config, and for
/// explicit-`[PATH]` tests where the positional — not `$HOME` or the CWD —
/// selects the file.
fn cmd_in(dir: &TempDir) -> Command {
    let mut c = Command::cargo_bin("afkd").expect("binary builds");
    c.current_dir(dir.path());
    // ADR-0075: afkd resolves its directories from `$AFKD_HOME`, the two `$XDG_*_HOME`
    // vars, then `$HOME`, so a stray value for ANY of them in the developer's environment
    // would silently redirect config resolution — and, worse, have the suite write outside
    // its temp dirs. `cmd_in` pins all four off so no test reads the developer's real env;
    // a caller needing a default config sets `$HOME`/`$AFKD_HOME` explicitly.
    clear_anchors(&mut c);
    c.env_remove("HOME");
    c
}

/// Clear every anchor except `$HOME` (ADR-0075) — the one place the four variables are
/// listed on the `cli.rs` side, mirroring `common::clear_layout_env` for the e2e suites.
/// Every spawn in this file routes through it (or through a helper that does).
fn clear_anchors(cmd: &mut Command) -> &mut Command {
    cmd.env_remove("AFKD_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME")
}

/// afkd's **config** directory under a controlled `$HOME` — `<home>/.config/afkd`
/// (ADR-0075). Spelled once so the fixtures below do not each re-derive the layout.
fn config_dir_in(home: &Path) -> PathBuf {
    home.join(".config").join("afkd")
}

/// afkd's **state** directory under a controlled `$HOME` — `<home>/.local/state/afkd`,
/// the run corpus's parent included (ADR-0075 corrected).
fn state_dir_in(home: &Path) -> PathBuf {
    home.join(".local").join("state").join("afkd")
}

/// An empty directory — no configuration file present.
fn empty_dir() -> TempDir {
    TempDir::new().expect("tempdir")
}

/// A directory seeded with the named files (used to host an explicit-`[PATH]`
/// config file the test names on the command line).
fn dir_with(files: &[(&str, &str)]) -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    for (name, content) in files {
        std::fs::write(dir.path().join(name), content).expect("write seed file");
    }
    dir
}

/// A directory whose CWD-level `afkd.conf` holds `content`. Used only by tests
/// where the config is **never loaded** — the info paths (help/version/no-args,
/// which ignore any config) and the surplus-`[PATH]` usage refusals (which exit 2
/// at parse time, before any default is resolved). It proves a present-but-ignored
/// config does not perturb those paths; it is NOT the ADR-0020 §2 default (that is
/// `$HOME`-derived — see [`home_with_config`]).
fn dir_with_config(content: &str) -> TempDir {
    dir_with(&[("afkd.conf", content)])
}

/// A controlled **home** directory for the default-config tests: a fresh temp dir
/// whose `.config/afkd/afkd.conf` holds `content`. Pointing the binary's `HOME` at
/// this dir (via [`cmd_with_home`]) makes a no-`[PATH]` command resolve the
/// ADR-0020 §2 default to this seeded file — deterministic and independent of the
/// developer's real `$HOME`.
fn home_with_config(content: &str) -> TempDir {
    let home = TempDir::new().expect("tempdir");
    let conf = config_dir_in(home.path()).join("afkd.conf");
    std::fs::create_dir_all(conf.parent().expect("has parent")).expect("mk the config dir");
    std::fs::write(&conf, content).expect("write default config");
    home
}

/// The `$AFKD_HOME` counterpart of [`home_with_config`]: a fresh temp dir whose **flat**
/// `afkd.conf` holds `content` (ADR-0075 — the override names afkd's directory itself, so
/// both families collapse into it with no leaf and no dot-directory). Paired with
/// [`cmd_with_afkd_home`].
fn afkd_home_with_config(content: &str) -> TempDir {
    let home = TempDir::new().expect("tempdir");
    std::fs::write(home.path().join("afkd.conf"), content).expect("write default config");
    home
}

/// An empty controlled **home**: `$HOME/.config/afkd/` either absent or without an
/// `afkd.conf`, so a no-`[PATH]` command resolves the ADR-0020 §2 default and
/// then read-fails on it (exit 1) — the moved-default analogue of the old empty
/// working directory.
fn empty_home() -> TempDir {
    TempDir::new().expect("tempdir")
}

/// The default config path under an `$AFKD_HOME` directory — `<home>/afkd.conf`, flat
/// (ADR-0075: the override is used verbatim). The `cmd_with_afkd_home` counterpart of
/// [`default_conf_in`].
fn flat_conf_in(home: &TempDir) -> String {
    home.path().join("afkd.conf").display().to_string()
}

/// A binary command whose `HOME` is `home` (and whose CWD is also `home`, kept
/// neutral). A no-`[PATH]` invocation resolves its default config to
/// `<home>/.config/afkd/afkd.conf` (ADR-0020 §2, ADR-0075).
fn cmd_with_home(home: &TempDir) -> Command {
    let mut c = Command::cargo_bin("afkd").expect("binary builds");
    c.current_dir(home.path());
    c.env("HOME", home.path());
    // ADR-0075: `$AFKD_HOME` and each `$XDG_*_HOME` override `$HOME`, so a stray value in
    // the developer's environment would shadow the controlled `$HOME` this helper pins.
    // Remove them so the test resolves the seeded `<home>/.config/afkd/afkd.conf`.
    clear_anchors(&mut c);
    c
}

/// A binary command whose `$AFKD_HOME` is `home` and whose `$HOME` is **removed**
/// (ADR-0075): the `$HOME`-less escape hatch a no-`[PATH]` invocation resolves its
/// default config / bootstrap target from, flat in that one directory. CWD is kept
/// neutral at `home`.
fn cmd_with_afkd_home(home: &TempDir) -> Command {
    let mut c = Command::cargo_bin("afkd").expect("binary builds");
    c.current_dir(home.path());
    c.env("AFKD_HOME", home.path());
    c.env_remove("HOME");
    c.env_remove("XDG_CONFIG_HOME").env_remove("XDG_STATE_HOME");
    c
}

/// The default config path under a controlled home — `<home>/.config/afkd/afkd.conf`
/// — as a display string, for asserting it appears in a renderer's output.
fn default_conf_in(home: &TempDir) -> String {
    config_dir_in(home.path())
        .join("afkd.conf")
        .display()
        .to_string()
}

// --- routing modes ---------------------------------------------------------

#[test]
fn help_word_is_treated_as_a_config_path() {
    // ADR-0029: `help` is not a reserved word — only `-h`/`--help` ask for help, so
    // a bare `help` is the implicit run's config PATH. The run bootstraps, then faults
    // on the missing `help` file (exit 1) — NOT a usage refusal (exit 2). The missing
    // file is a *finding* on the aligned card now (`main config not found`), matching
    // `validate`. The fault fires before the run backend, so this needs no `-i`.
    cmd_with_home(&empty_home())
        .arg("help")
        .assert()
        .code(1)
        .stderr(predicate::str::contains("Main config not found"))
        .stdout(predicate::str::contains(": invalid — 1 error"));
}

#[test]
fn help_long_flag_prints_usage_and_succeeds() {
    // Running is the default action: the usage shows the bare `afkd [PATH]` (headless) run
    // line; the old `[options]` form is gone, and ADR-0060 [D3] removed the `-i` line (the
    // dashboard is the separate `afkd top` client). Exit code stays 0.
    cmd_in(&empty_dir())
        .arg("--help")
        .assert()
        .code(0)
        .stdout(predicate::str::contains("afkd [PATH]"))
        .stdout(predicate::str::contains("--interactive").not())
        .stdout(predicate::str::contains("afkd [PATH] [options]").not())
        .stdout(predicate::str::contains("afkd <command> [PATH]"))
        .stdout(predicate::str::contains("COMMANDS"))
        .stdout(predicate::str::contains("Supervise the services"))
        .stdout(predicate::str::contains("afkd top"))
        // The run listing is a documented command word, and the whole binary's help says
        // so — with the bound the code holds, interpolated rather than restated.
        .stdout(predicate::str::contains("runs [SERVICE]"))
        .stdout(predicate::str::contains(format!(
            "(the newest {} per service)",
            afkd_app::RUNS_LIMIT
        )))
        // ADR-0079 §2e: the queue verb is listed with **both** positionals shown optional —
        // it has three forms, and a row promising a required lane would misstate two of them.
        .stdout(predicate::str::contains("queue [NAME] [WIDTH]"))
        .stdout(predicate::str::contains("EXAMPLES"));
}

#[test]
fn help_short_flag_prints_usage_and_succeeds() {
    cmd_in(&empty_dir())
        .arg("-h")
        .assert()
        .code(0)
        .stdout(predicate::str::contains("afkd [PATH]"))
        .stdout(predicate::str::contains("--interactive").not())
        .stdout(predicate::str::contains("afkd [PATH] [options]").not());
}

#[test]
fn version_long_flag_prints_bare_version_and_succeeds() {
    cmd_in(&empty_dir())
        .arg("--version")
        .assert()
        .code(0)
        .stdout(predicate::str::contains(VERSION));
}

#[test]
fn version_short_flag_prints_bare_version_and_succeeds() {
    cmd_in(&empty_dir())
        .arg("-V")
        .assert()
        .code(0)
        .stdout(predicate::str::contains(VERSION));
}

/// Spawn a bare (headless) `afkd args…` against `home` — the server/daemon path (no
/// `-i`, no PTY). `HOME` is pinned to `home` and `AFKD_HOME` cleared; stdin is null,
/// stdout/stderr piped. The caller drives shutdown with [`kill_with`] and reaps via
/// [`reap`].
fn spawn_bare(home: &TempDir, args: &[&str]) -> Daemon {
    Daemon::new(
        StdCommand::new(bin_path())
            .current_dir(home.path())
            .env("HOME", home.path())
            .env_remove("AFKD_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_STATE_HOME")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn afkd"),
    )
}

/// Send `signum` to `child` — a best-effort `kill(2)` (e.g. `libc::SIGINT` /
/// `libc::SIGTERM` to drain the headless supervisor).
fn kill_with(child: &std::process::Child, signum: libc::c_int) {
    // SAFETY: `kill` with the just-spawned child's pid and a valid signal number.
    unsafe {
        libc::kill(child.id() as libc::pid_t, signum);
    }
}

/// Poll for `path` to exist, up to `budget`. Returns whether it appeared.
fn wait_path(path: &std::path::Path, budget: Duration) -> bool {
    let deadline = std::time::Instant::now() + budget;
    loop {
        if path.exists() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Wait for `child` to exit within `budget`, collecting its output; SIGKILL + panic
/// if it does not, so a stuck supervisor fails loudly instead of hanging the suite.
fn reap(child: Daemon, budget: Duration) -> std::process::Output {
    let child = child.into_child();
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(budget) {
        Ok(res) => res.expect("collect child output"),
        Err(_) => {
            let _ = StdCommand::new("kill")
                .arg("-9")
                .arg(pid.to_string())
                .status();
            panic!("afkd (pid {pid}) did not exit within {budget:?}");
        }
    }
}

#[test]
fn bare_run_supervises_headlessly_and_drains_on_sigint() {
    // Running is the default action again: a bare `afkd` (no `-i`) supervises the
    // services HEADLESSLY — the server/daemon path. The interval service fires and
    // touches its marker; a SIGINT then drains the supervisor gracefully (exit 0).
    let home = home_with_config(
        r#"service s { trigger interval { every 100ms } run { run_cmd "touch ran.marker" } }"#,
    );
    let child = spawn_bare(&home, &[]);
    let fired = wait_path(&home.path().join("ran.marker"), Duration::from_secs(10));
    kill_with(&child, libc::SIGINT);
    let out = reap(child, Duration::from_secs(10));
    assert!(
        fired,
        "the headless supervisor must fire the service; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "SIGINT drains gracefully → exit 0"
    );
}

#[test]
fn bare_run_drains_gracefully_on_sigterm() {
    // Headless daemon hardening: SIGTERM (what `systemctl stop` sends) drains the
    // supervisor gracefully, exactly like SIGINT — a stop is clean, not a hard kill.
    let home = home_with_config(
        r#"service s { trigger interval { every 100ms } run { run_cmd "touch ran.marker" } }"#,
    );
    let child = spawn_bare(&home, &[]);
    let fired = wait_path(&home.path().join("ran.marker"), Duration::from_secs(10));
    kill_with(&child, libc::SIGTERM);
    let out = reap(child, Duration::from_secs(10));
    assert!(
        fired,
        "the headless supervisor must fire before the stop; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "SIGTERM drains gracefully → exit 0"
    );
}

#[test]
fn a_second_headless_run_in_the_same_home_refuses() {
    // Headless daemon hardening (per-home single-instance lock, ADR-0059): two
    // supervisors in one home would double-fire every trigger, race the same claim
    // label, and clobber the shared status/journal, so the second refuses (exit 1) with
    // the single-instance message + the running pid while the first keeps running.
    let home = home_with_config(
        r#"service s { trigger interval { every 100ms } run { run_cmd "touch ran.marker" } }"#,
    );
    let first = spawn_bare(&home, &[]);
    // Wait until the first has acquired the lock and started supervising (a fire lands).
    let fired = wait_path(&home.path().join("ran.marker"), Duration::from_secs(10));
    let skills = config_dir_in(home.path()).join("skills");
    std::fs::create_dir_all(&skills).expect("plant the tier by hand");
    std::fs::remove_dir_all(&skills).expect("remove it again");
    // The second must refuse immediately rather than start a rival supervisor.
    let second = spawn_bare(&home, &[]);
    let second_out = reap(second, Duration::from_secs(10));
    kill_with(&first, libc::SIGINT);
    let first_out = reap(first, Duration::from_secs(10));
    assert!(
        fired,
        "the first supervisor ran; stderr=\n{}",
        String::from_utf8_lossy(&first_out.stderr)
    );
    assert_eq!(
        second_out.status.code(),
        Some(1),
        "the second refuses: exit 1"
    );
    assert!(
        String::from_utf8_lossy(&second_out.stderr)
            .contains("already running on this state directory"),
        "the second names the conflict; stderr=\n{}",
        String::from_utf8_lossy(&second_out.stderr)
    );
    // The lock is taken before the plan is printed, so a refused start emits its one-line
    // reason (on stderr) and NOTHING to stdout — no service plan, no `s - interval trigger`.
    assert!(
        second_out.stdout.is_empty(),
        "a refused start prints no service plan; stdout=\n{}",
        String::from_utf8_lossy(&second_out.stdout)
    );
    // The lock is now taken BEFORE `bootstrap_home`, so a refused second `afkd` mutates
    // NOTHING under the config dir: it never recreated the `skills/` tier removed above.
    // With the bug present (bootstrap-then-lock) the second's bootstrap would recreate it.
    assert!(
        !skills.exists(),
        "a refused start does not bootstrap `~/.config/afkd/skills`; it was removed and stays absent"
    );
    assert_eq!(
        first_out.status.code(),
        Some(0),
        "the first still drained cleanly on SIGINT"
    );
}

#[test]
fn bare_run_bootstraps_home_then_supervises() {
    // A bare `afkd` with an EMPTY home now bootstraps `~/.config/afkd/` (ADR-0020/0075) and then
    // supervises the seeded `welcome` service headlessly; a SIGINT drains it (exit 0).
    let home = empty_home();
    let child = spawn_bare(&home, &[]);
    // Bootstrap seeds the default config before the supervisor arms.
    let seeded = wait_path(
        &config_dir_in(home.path()).join("afkd.conf"),
        Duration::from_secs(10),
    );
    // Seeding happens during bootstrap, long BEFORE the headless supervisor installs its
    // signal handlers — a SIGINT sent on `seeded` alone races that install and, when it
    // lands first, kills the process by default disposition (exit code None), flaking in
    // slow CI. The per-home status snapshot (ADR-0059) is written only AFTER the signal
    // handlers install, so its appearance is the "signals are armed" barrier to sync on.
    let armed = wait_path(
        &state_dir_in(home.path()).join("status.json"),
        Duration::from_secs(10),
    );
    assert!(
        armed,
        "the supervisor armed (signal handlers installed) before the stop"
    );
    kill_with(&child, libc::SIGINT);
    let out = reap(child, Duration::from_secs(10));
    assert!(
        seeded,
        "a bare run seeds ~/.config/afkd/afkd.conf; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "SIGINT drains the seeded run → exit 0"
    );
    // The status file outlives the daemon by design (ADR-0059) — `afkd status` crosses
    // it against the run-lock to report "not running". A clean drain now stamps the exit
    // into it, so a raw read of the dead daemon's file is self-describing rather than
    // frozen mid-state with a live-looking pid. Read the post-drain file and prove the
    // `run_headless` join→map→mark_exited wiring stamped a graceful, non-zero exit.
    let status = std::fs::read_to_string(state_dir_in(home.path()).join("status.json"))
        .expect("the status snapshot survives the drain");
    // Parse the pretty-printed file structurally rather than scraping compact
    // substrings — a real end-to-end consumer reading the on-disk snapshot, and
    // formatting-proof (the file is now `to_string_pretty`).
    let v: serde_json::Value = serde_json::from_str(&status)
        .unwrap_or_else(|e| panic!("the pretty status.json parses ({e}); status=\n{status}"));
    assert_eq!(
        v["exit_reason"], "graceful",
        "the drained daemon stamps a graceful exit reason; status=\n{status}"
    );
    assert!(
        v["exited_ms"].as_u64().is_some_and(|ms| ms > 0),
        "the drained daemon stamps a non-zero exit instant; status=\n{status}"
    );
}

#[test]
fn path_run_supervises_the_named_config_headlessly() {
    // `afkd <path>` (no `-i`) supervises the NAMED config headlessly (ADR-0018): the
    // service fires, then a SIGINT drains it (exit 0).
    let dir = dir_with(&[(
        "other.conf",
        r#"service s { trigger interval { every 100ms } run { run_cmd "touch ran.marker" } }"#,
    )]);
    let child = spawn_bare(&dir, &["other.conf"]);
    let fired = wait_path(&dir.path().join("ran.marker"), Duration::from_secs(10));
    kill_with(&child, libc::SIGINT);
    let out = reap(child, Duration::from_secs(10));
    assert!(
        fired,
        "the named-config run fired; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(0), "SIGINT drains → exit 0");
}

#[test]
fn run_word_loads_a_config_named_run_and_faults() {
    // ADR-0029/ADR-0069: the `run` alias is gone — `run` is no longer a reserved word,
    // so `afkd run` hands `run` to the positional PATH and tries to load a config file
    // named `run`. With no such file the run bootstraps then faults through the aligned
    // findings card (exit 1), naming `run` as the path it tried — a legible
    // config-not-found banner, not a panic or a bare NotFound. This is the one
    // user-visible behaviour change of the alias removal.
    cmd_with_home(&empty_home())
        .arg("run")
        .assert()
        .code(1)
        .stderr(predicate::str::contains("Main config not found"))
        .stderr(predicate::str::contains("run"))
        .stdout(predicate::str::contains(": invalid — 1 error"));
}

#[test]
fn no_args_loads_and_faults_on_a_broken_default() {
    // `afkd` LOADS the default config, so a malformed default faults through the
    // aligned findings card (exit 1) — proving the run path reaches load. The fault
    // fires before the run backend, so no `-i`/PTY is needed. (`gibberish } {` is a
    // top-level desync the up-front collecting pass records, so it renders through
    // `main`'s report branch, on the same card `render::config_fault` would have used.)
    cmd_with_home(&home_with_config("gibberish } {"))
        .assert()
        .code(1)
        .stderr(predicate::str::contains("✗"))
        .stderr(predicate::str::contains(
            "Only a definition or a top-level directive may appear here",
        ))
        .stdout(predicate::str::contains(": invalid — 1 error"));
}

#[test]
fn no_args_with_no_home_anchor_fails_home_unset() {
    // The message names the three vars that could have anchored it, names the directory
    // it failed to resolve, and describes `$AFKD_HOME` as afkd's OWN directory — not as a
    // `$HOME` replacement, which is what it used to read as. Kept alongside
    // `no_path_command_with_home_unset_fails_exit_1_naming_home`, which reaches the same
    // banner: this drives a **bare** `afkd`, the path that bootstraps, and it leaves
    // `$HOME` set — so the failure is the missing *anchor*, not a missing `$HOME`.
    cmd_in(&empty_dir())
        .assert()
        .code(1)
        .stderr(predicate::str::contains("Could not load configuration:"))
        .stderr(predicate::str::contains(
            "$AFKD_HOME (afkd's own directory)",
        ))
        .stderr(predicate::str::contains("$XDG_CONFIG_HOME"))
        .stderr(predicate::str::contains("$HOME"))
        .stderr(predicate::str::contains(
            "afkd's config directory (~/.config/afkd)",
        ));
}

#[test]
fn unknown_word_runs_as_a_config_path() {
    // ADR-0029 (feedback §3): an unknown bare word is a positional PATH for the run. The
    // run bootstraps, then faults on the missing `./frobnicate` file (exit 1), NOT exit 2.
    // The missing file is a *finding* on the aligned card (`main config not found`).
    // Unknown *switches* still refuse — see `unrecognized_switch_refuses_and_exits_usage`.
    cmd_with_home(&empty_home())
        .arg("frobnicate")
        .assert()
        .code(1)
        .stderr(predicate::str::contains("Main config not found"))
        .stdout(predicate::str::contains(": invalid — 1 error"));
}

#[test]
fn unrecognized_switch_refuses_and_exits_usage() {
    cmd_in(&empty_dir())
        .arg("--bogus")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("refusing unrecognized input"))
        .stderr(predicate::str::contains("--bogus"));
}

#[test]
fn dash_i_is_refused_as_an_unrecognized_switch() {
    // ADR-0060 [D3] hard removal: `-i`/`--interactive` no longer selects a TUI backend
    // — the live dashboard is the separate `afkd top` client. The flag is now an
    // ordinary unknown switch, refused at exit 2 even with the implicit run (so it can
    // never be silently accepted). A bare `--interactive` refuses the same way.
    cmd_with_home(&home_with_config(r#"workflow w { run_cmd "true" }"#))
        .arg("-i")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("refusing unrecognized input"))
        .stderr(predicate::str::contains("-i"));
    cmd_with_home(&home_with_config(r#"workflow w { run_cmd "true" }"#))
        .arg("--interactive")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("refusing unrecognized input"))
        .stderr(predicate::str::contains("--interactive"));
}

// --- decision 6: info modes ignore a broken config -------------------------

#[test]
fn version_succeeds_even_with_a_broken_config_present() {
    cmd_in(&dir_with_config("this is { not ) valid config"))
        .arg("--version")
        .assert()
        .code(0)
        .stdout(predicate::str::contains(VERSION));
}

#[test]
fn help_succeeds_even_with_a_broken_config_present() {
    cmd_in(&dir_with_config("workflow w {"))
        .arg("--help")
        .assert()
        .code(0)
        .stdout(predicate::str::contains("afkd [PATH]"));
}

// --- validate mode (ADR-0010): offline load + construct, then report -------
//
// `validate` drives the SAME load + `build_services` path `run` reaches, minus
// the supervisor: it constructs the runtime, discards it, and reports. A clean
// config exits 0 with a confirmation line; a config fault renders the structured
// banner and exits 1; a usage problem exits 2. It must NOT enter the polling
// mode — it returns immediately (the no-hang property below).

#[test]
fn validate_on_a_valid_config_succeeds_with_confirmation() {
    // No `[PATH]` ⇒ the ADR-0020 §2 default: the binary resolves
    // `<HOME>/.config/afkd/afkd.conf`, which `home_with_config` seeded. The service uses the
    // PREFERRED `run` spelling so the config is genuinely clean.
    cmd_with_home(&home_with_config(
        r#"service watcher { trigger interval { every 1s } run { run_cmd "true" } }"#,
    ))
    .arg("validate")
    .assert()
    .code(0)
    .stdout(predicate::str::contains("afkd.conf"))
    .stdout(predicate::str::contains("valid"))
    // A clean config prints the verdict with no warning card.
    .stderr(predicate::str::contains("⚠").not());
}

#[test]
fn validate_with_an_explicit_path_validates_that_file() {
    // `validate PATH` validates the named file; the confirmation echoes it.
    cmd_in(&dir_with(&[(
        "other.conf",
        r#"service s { trigger interval { } run { } }"#,
    )]))
    .arg("validate")
    .arg("other.conf")
    .assert()
    .code(0)
    .stdout(predicate::str::contains("other.conf: valid"))
    // No warning card for a clean config.
    .stderr(predicate::str::contains("⚠").not());
}

#[test]
fn validate_drives_wire_time_construction_not_just_load() {
    // An unknown trigger kind is well-formed at the grammar level but fails in the
    // wiring pass — proving `validate` goes all the way through wire-time construction,
    // exactly what `run` would catch at start-up. It now renders as the aligned card:
    // the located `✗` finding to stderr, the `invalid` verdict to stdout, exit 1.
    cmd_with_home(&home_with_config("service s { trigger bogus { } run { } }"))
        .arg("validate")
        .assert()
        .code(1)
        .stderr(predicate::str::contains("✗"))
        .stderr(predicate::str::contains("Unknown trigger kind `bogus`"))
        .stdout(predicate::str::contains(": invalid — 1 error"));
}

#[test]
fn validate_on_a_malformed_config_renders_the_card_and_fails() {
    // A missing `}` is a fatal/structural fault: the aligned card shows exactly one
    // finding and the verdict flags `stopped early` (the count is not exhaustive), exit 1.
    cmd_with_home(&home_with_config("workflow w {\n  run_cmd \"true\"\n"))
        .arg("validate")
        .assert()
        .code(1)
        .stderr(predicate::str::contains("Unclosed block"))
        .stdout(predicate::str::contains(
            ": invalid — 1 error (stopped early; fix and re-run)",
        ));
}

#[test]
fn validate_with_missing_config_reports_read_error_and_fails() {
    // No `[PATH]`, controlled home with no `.config/afkd/afkd.conf` ⇒ the default
    // resolves but read-fails (ADR-0020 §2/§3: validate is read-only, no bootstrap).
    cmd_with_home(&empty_home())
        .arg("validate")
        .assert()
        .code(1)
        .stderr(predicate::str::contains("Main config not found"))
        .stdout(predicate::str::contains(": invalid — 1 error"));
}

#[test]
fn validate_with_surplus_argument_is_a_usage_refusal() {
    // A second positional past the one PATH is unrecognized input ⇒ exit 2.
    cmd_in(&dir_with_config(r#"service s { trigger interval { } }"#))
        .arg("validate")
        .arg("a.conf")
        .arg("b.conf")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("refusing unrecognized input"))
        .stderr(predicate::str::contains("b.conf"));
}

#[test]
fn validate_returns_immediately_without_polling() {
    // The load-bearing property: `validate` is `run` MINUS the supervisor, so it
    // must NOT block in the polling loop. We run it on a config with an interval
    // service and require it to terminate well within a short budget — a `run`
    // would block here until interrupted.
    let home = home_with_config(
        r#"service watcher { trigger interval { every 1s } run { run_cmd "true" } }"#,
    );
    let mut child = Daemon::new(
        StdCommand::new(bin_path())
            .current_dir(home.path())
            .env("HOME", home.path())
            .env_remove("AFKD_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_STATE_HOME")
            .arg("validate")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn afkd validate"),
    );

    // Poll for prompt exit; if it is still alive after the budget, it hung.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait().expect("poll child") {
            break status;
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            panic!("`validate` did not return promptly — it must not enter the polling mode");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(status.code(), Some(0), "a valid config validates clean");
}

#[test]
fn validate_rejects_the_retired_service_key_aliases() {
    // The `root`/`on_trigger` aliases were removed (no back-compat before 1.0): a config
    // using `root` now **fails** to load (exit 1), rendering an `unknown property` finding
    // to stderr with **no** did-you-mean (`root` is edit-distance 7 from `work_dir`, past
    // the suggestion bound of 2), so the fix column is absent. `root` sits as the last key
    // so its value's terminator does not manufacture a spurious separator fault, leaving
    // the unknown-property banner the sole finding.
    cmd_with_home(&home_with_config(
        r#"service watcher { trigger interval { every 1s } run { run_cmd "true" } root "/tmp" }"#,
    ))
    .arg("validate")
    .assert()
    .code(1)
    .stdout(predicate::str::contains("invalid"))
    .stderr(predicate::str::contains(
        "Unknown property `root` in service block",
    ))
    // No rename-bridging hint: the unknown-key finding carries no `→` fix column.
    .stderr(predicate::str::contains("→").not());
}

// --- doctor mode (ADR-0014 Slice A): validate + an (empty) readiness pass --
//
// `doctor` drives the SAME load + `build_services` front-half as `validate`
// (an invalid config short-circuits to the structured banner, exit 1), then
// reports host readiness. For Slice A the readiness pass is empty: a config that
// constructs is — vacuously — ready, so it exits 0 with the valid + readiness
// summary. Exit 3 (host not ready) is Slice B and never appears here.

#[test]
fn doctor_on_a_valid_config_succeeds_with_readiness_summary() {
    cmd_with_home(&home_with_config(
        r#"service watcher { trigger interval { every 1s } run { run_cmd "true" } }"#,
    ))
    .arg("doctor")
    .assert()
    .code(0)
    // `doctor` reports host readiness only — no `✓ valid` config verdict (that block
    // belongs to `validate`); a clean, warning-free run shows just the readiness line.
    .stdout(predicate::str::contains(": valid").not())
    .stdout(predicate::str::contains("✓ ready — 0 of 0 checks passed"));
}

#[test]
fn doctor_with_an_explicit_path_diagnoses_that_file() {
    // `doctor PATH` runs that file; unlike `validate` it emits no config verdict — only
    // the host readiness line (no `✓ valid`, no checked-files listing).
    cmd_in(&dir_with(&[(
        "other.conf",
        r#"service s { trigger interval { } run { run_cmd "true" } }"#,
    )]))
    .arg("doctor")
    .arg("other.conf")
    .assert()
    .code(0)
    .stdout(predicate::str::contains(": valid").not())
    .stdout(predicate::str::contains("✓ ready — 0 of 0 checks passed"));
}

#[test]
fn doctor_short_circuits_an_invalid_config_through_the_card() {
    // An unknown trigger kind constructs-fails in the wiring pass: `doctor`'s front-half
    // is `validate`'s, so it now surfaces the SAME aligned findings card `validate`
    // produces (not the old banner) and exits 1 — it never reaches the readiness pass
    // (ADR-0014 §3).
    let home = home_with_config(r#"service s { trigger bogus { } run { run_cmd "true" } }"#);
    let doctor = cmd_with_home(&home).arg("doctor").assert().code(1);
    let validate = cmd_with_home(&home).arg("validate").assert().code(1);
    let d = doctor.get_output();
    let v = validate.get_output();
    assert_eq!(
        d.stdout, v.stdout,
        "doctor's card stdout must equal validate's"
    );
    assert_eq!(
        d.stderr, v.stderr,
        "doctor's card stderr must equal validate's"
    );
    let stderr = String::from_utf8_lossy(&d.stderr);
    let stdout = String::from_utf8_lossy(&d.stdout);
    assert!(
        stderr.contains("✗"),
        "the card finding is on stderr: {stderr}"
    );
    assert!(
        stderr.contains("Unknown trigger kind"),
        "the finding names the fault: {stderr}"
    );
    assert!(
        stdout.contains(": invalid — 1 error"),
        "the invalid verdict is on stdout: {stdout}"
    );
    // No readiness block reaches stdout — no check glyph, no `ready` verdict.
    assert!(!stdout.contains("ready"), "no readiness block: {stdout}");
    assert!(!stdout.contains('✓'), "no ready glyph: {stdout}");
}

#[test]
fn doctor_with_missing_config_reports_read_error_and_fails() {
    // A missing main file is now a *finding* on the aligned card (identical to
    // `validate`), not the old banner: `main config not found` on stderr, the
    // `: invalid — 1 error` verdict on stdout, exit 1.
    cmd_with_home(&empty_home())
        .arg("doctor")
        .assert()
        .code(1)
        .stderr(predicate::str::contains("Main config not found"))
        .stdout(predicate::str::contains(": invalid — 1 error"));
}

#[test]
fn doctor_with_surplus_argument_is_a_usage_refusal() {
    // A second positional past the one PATH is unrecognized input ⇒ exit 2.
    cmd_in(&dir_with_config(r#"service s { trigger interval { } }"#))
        .arg("doctor")
        .arg("a.conf")
        .arg("b.conf")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("refusing unrecognized input"))
        .stderr(predicate::str::contains("b.conf"));
}

#[test]
fn doctor_exits_3_when_a_needed_tool_is_absent() {
    // A config wiring a `claude` agent declares an executable readiness probe for
    // `claude`. We run `doctor` with a PATH that does NOT contain `claude`, so the
    // probe resolves nothing ⇒ host not ready ⇒ exit 3 with the gap listed
    // (ADR-0014 §6/§8). The config itself is valid (it constructs), so this is the
    // host-not-ready exit, deliberately distinct from a config fault (exit 1).
    let empty = TempDir::new().expect("tempdir for an empty PATH");
    cmd_with_home(&home_with_config(
        r#"
        agent coder { worker claude { } }
        service s { trigger interval { } run { run_agent coder { prompt "hi" } } }
        "#,
    ))
    .env("PATH", empty.path())
    .arg("doctor")
    .assert()
    .code(3)
    // `doctor` shows no `✓ valid` config verdict — host readiness only.
    .stdout(predicate::str::contains(": valid").not())
    // The absent `claude` probe fails: its row flips to `✗` and the readiness line
    // says not ready (exit 3), naming the failing check.
    .stdout(predicate::str::contains("✗ claude"))
    .stdout(predicate::str::contains("✗ not ready"));
}

#[test]
fn doctor_prints_config_warnings_before_the_host_section() {
    // A config that is VALID but raises validation warnings prints ALL of them
    // (here an `UnknownModel` worker warning) as one block BEFORE the host readiness
    // section — and still no `✓ valid` verdict. The `claude` worker declares a `claude`
    // executable probe, so running under an empty PATH fails it (exit 3) and the host
    // section is non-trivial.
    //
    // The order claim is about interleaved streams (warnings on stderr, host rows on
    // stdout), so it must be proven on ONE combined stream. `assert_cmd` splits the two,
    // so this spawns `/bin/sh -c '<bin> doctor 2>&1'` to fold stderr into stdout; the
    // child inherits the empty PATH (the shell is found by its absolute path, not PATH).
    let home = home_with_config(
        r#"
        agent bot { worker claude { model fable } }
        service s { trigger interval { } run { run_agent bot { prompt "x" } } }
        "#,
    );
    let empty = TempDir::new().expect("tempdir for an empty PATH");
    let bin = assert_cmd::cargo::cargo_bin("afkd");
    let output = StdCommand::new("/bin/sh")
        .arg("-c")
        .arg(format!("'{}' doctor 2>&1", bin.display()))
        .current_dir(home.path())
        .env("HOME", home.path())
        .env_remove("AFKD_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME")
        .env("PATH", empty.path())
        .output()
        .expect("run doctor under a shell");
    assert_eq!(
        output.status.code(),
        Some(3),
        "config valid, host not ready ⇒ exit 3"
    );
    let combined = String::from_utf8_lossy(&output.stdout);
    // The unknown-model warning (naming `fable`) lands ABOVE the first host row (`claude`).
    let warn_at = combined
        .find("fable")
        .unwrap_or_else(|| panic!("the unknown-model warning prints: {combined}"));
    let host_at = combined
        .find("claude")
        .unwrap_or_else(|| panic!("the claude host row prints: {combined}"));
    assert!(
        warn_at < host_at,
        "validation warnings must precede the host section: {combined}"
    );
    // Still no config verdict under `doctor` (that block is `validate`'s).
    assert!(
        !combined.contains(": valid"),
        "no config verdict: {combined}"
    );
}

#[test]
fn doctor_exits_3_when_a_needed_tool_is_present_but_unrunnable() {
    // §6 "indeterminate counts as fail", guarded END-TO-END (not just at the unit
    // level): a `claude` that RESOLVES on PATH (a +x file) but is NOT a runnable
    // program (ENOEXEC garbage with no shebang) makes the benign probe spawn fail →
    // ProbeOutcome::Indeterminate → !is_ready() → exit 3. The config is valid (it
    // constructs), so this is the host-not-ready exit, distinct from a config fault.
    use std::os::unix::fs::PermissionsExt;
    let home = home_with_config(
        r#"
        agent coder { worker claude { } }
        service s { trigger interval { } run { run_agent coder { prompt "hi" } } }
        "#,
    );
    // A broken `claude` on PATH: resolvable (+x) but unrunnable (no valid format),
    // so the probe RESOLVES it then fails to RUN it ⇒ indeterminate, not absent.
    let bin_dir = TempDir::new().expect("tempdir for a broken claude on PATH");
    let broken = bin_dir.path().join("claude");
    std::fs::write(&broken, b"\x7fnot a runnable program").expect("write broken claude");
    std::fs::set_permissions(&broken, std::fs::Permissions::from_mode(0o755)).expect("mark +x");

    cmd_with_home(&home)
        .env("PATH", bin_dir.path())
        .arg("doctor")
        .assert()
        .code(3)
        // `doctor` shows no `✓ valid` config verdict — host readiness only.
        .stdout(predicate::str::contains(": valid").not())
        // Slice C (ADR-0014 §12): a probe that COULD NOT RUN still fails the gate
        // (its row flips to `✗`), but the readiness line keeps the distinct "could
        // not be determined" caveat — "investigate the probe" vs "provision a tool".
        // Both gate exit 3 (asserted by `.code(3)` above).
        .stdout(predicate::str::contains("✗ claude"))
        .stdout(predicate::str::contains("could not be determined"))
        .stdout(predicate::str::contains("✗ not ready"));
}

#[test]
fn doctor_on_a_ready_host_exits_0() {
    // An interval-only config declares no host need (triggers contribute none —
    // their only dependency is the network, out of scope). With nothing to probe
    // the host is vacuously ready ⇒ exit 0 with the ready summary. (The service
    // carries a `run` block so it is genuinely valid: `doctor` now shares `validate`'s
    // collecting front-half, which requires an action block.)
    cmd_with_home(&home_with_config(
        r#"service s { trigger interval { } run { run_cmd "true" } }"#,
    ))
    .arg("doctor")
    .assert()
    .code(0)
    // `doctor` shows no `✓ valid` config verdict — host readiness only.
    .stdout(predicate::str::contains(": valid").not())
    .stdout(predicate::str::contains("✓ ready — 0 of 0 checks passed"));
}

#[test]
fn doctor_confines_a_sandbox_that_names_the_run_scratch_dir() {
    // The regression this guards: `doctor`'s confinement dry-run used to compose with an
    // EMPTY run context, so every sandbox naming `@{run:scratch_dir}` — the exact line
    // the `SandboxOmitsScratch` lint asks the operator to add — failed to compose and
    // exited 3. It now composes against a stand-in context (ADR-0014 §7), so the backend
    // is asked the real question.
    //
    // The fixture uses the one-line list form on the sole `read_write` line, plus a
    // composite `@{run:scratch_dir}/plugins` carve-out. A second, literal-only sandbox
    // rides along so the row wording is proven for BOTH shapes through the real
    // renderer, on namespaced names like a real config's. (The two-line spelling of
    // the same grant is covered by `doctor_confines_the_shipped_example_sandboxes`.)
    let home = TempDir::new().expect("tempdir");
    let conf = config_dir_in(home.path()).join("afkd.conf");
    std::fs::create_dir_all(conf.parent().expect("has parent")).expect("mk the config dir");
    std::fs::write(
        &conf,
        format!(
            r#"
            sandbox ops::scratch {{
              network none
              read_write "@{{run:scratch_dir}}" "{root}/out"
              read_only "/usr" "/etc" "@{{run:scratch_dir}}/plugins"
            }}
            sandbox ops::repo_only {{
              network none
              read_only "/usr" "/etc"
              read_write "{root}/out"
            }}
            service ops::writer {{
              work_dir "{root}"
              trigger interval {{ every 1h }}
              run {{ in_sandbox ops::scratch {{ run_cmd "true" }} }}
            }}
            service ops::reader {{
              work_dir "{root}"
              trigger interval {{ every 1h }}
              run {{ in_sandbox ops::repo_only {{ run_cmd "true" }} }}
            }}
            "#,
            root = home.path().display(),
        ),
    )
    .expect("write the config");

    // A pinned, empty `TMPDIR`: the stand-in scratch dir is derived from it, so an empty
    // dir afterwards is the proof that `doctor` created nothing (ADR-0014 §4).
    let tmp = TempDir::new().expect("tempdir for TMPDIR");
    let output = cmd_with_home(&home)
        .env("TMPDIR", tmp.path())
        .arg("doctor")
        .output()
        .expect("run doctor");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    // Backend-independent (this is the regression itself): the policy composed, so no
    // probe was left undetermined by an unresolved run-context key.
    assert!(
        !combined.contains("could not be composed"),
        "the deferred path must compose against the stand-in: {combined}"
    );
    assert!(
        !combined.contains("could not be determined"),
        "no probe is indeterminate: {combined}"
    );
    // Nothing was written: the stand-in is a path, never a directory the probe creates.
    let left_behind: Vec<PathBuf> = std::fs::read_dir(tmp.path())
        .expect("read TMPDIR")
        .map(|e| e.expect("dir entry").path())
        .collect();
    assert!(
        left_behind.is_empty(),
        "doctor wrote into TMPDIR: {left_behind:?}"
    );

    let row = |target: &str| -> String {
        combined
            .lines()
            .find(|l| l.contains("sandbox") && l.contains(target))
            .unwrap_or_else(|| panic!("a row for {target}: {combined}"))
            .to_string()
    };
    if common::bwrap_available() {
        assert_eq!(
            output.status.code(),
            Some(0),
            "host ready ⇒ exit 0: {combined}"
        );
        // The disclosure lands ONLY on the policy that named a run path; the literal-only
        // policy's row reads exactly as it did before this change.
        assert!(
            row("ops::scratch")
                .ends_with("→ confinable on this host (run paths checked against a stand-in)"),
            "the run-path row discloses the stand-in: {}",
            row("ops::scratch")
        );
        assert!(
            row("ops::repo_only").ends_with("→ confinable on this host"),
            "the literal-only row is unchanged: {}",
            row("ops::repo_only")
        );
        assert!(
            combined.contains("✓ ready — 2 of 2 checks passed"),
            "both sandboxes pass: {combined}"
        );
    } else {
        // No confinement backend here: still fail-closed (ADR-0011 §5), unchanged by the
        // stand-in — the probe reached the backend question and answered it.
        assert_eq!(
            output.status.code(),
            Some(3),
            "no backend ⇒ exit 3: {combined}"
        );
        assert!(
            row("ops::scratch").contains("no confinement backend"),
            "{combined}"
        );
    }
}

#[test]
fn doctor_reads_a_bare_local_in_sandbox_exactly_as_the_qualified_spelling() {
    // The regression: `doctor`'s readiness probe walks `in_sandbox NAME` steps and
    // resolves each against a registry keyed on the **qualified** definition name, so a
    // bare local reference used to find nothing — and `doctor` reported the config
    // needed no confinement backend at all (`0 of 0`), green-lighting a service whose
    // confined step could not start. Now the name is resolved and stamped at load, so
    // both spellings name the same policy.
    //
    // Asserted as a PARITY test over one fixture rather than two hand-written expected
    // strings: the two configs differ only in how the reference is spelled, so every
    // check line `doctor` prints — and its exit code — must be byte-identical, whatever
    // this host's confinement backend answers.
    let doctor_output = |reference: &str| -> (Option<i32>, String) {
        let home = TempDir::new().expect("tempdir");
        let conf = config_dir_in(home.path()).join("afkd.conf");
        std::fs::create_dir_all(conf.parent().expect("has parent")).expect("mk the config dir");
        std::fs::write(
            &conf,
            format!(
                r#"
                sandbox ops::scratch {{
                  network none
                  read_write "@{{run:scratch_dir}}" "{root}/out"
                  read_only "/usr" "/etc"
                }}
                service ops::writer {{
                  work_dir "{root}"
                  trigger interval {{ every 1h }}
                  run {{ in_sandbox {reference} {{ run_cmd "true" }} }}
                }}
                "#,
                root = home.path().display(),
            ),
        )
        .expect("write the config");
        let output = cmd_with_home(&home).arg("doctor").output().expect("doctor");
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        // The temp home's path is in the config but never in a check row; keep the
        // comparison honest by holding only the check lines.
        let checks: String = combined
            .lines()
            .filter(|l| l.contains("sandbox") || l.contains("ready"))
            .collect::<Vec<_>>()
            .join("\n");
        (output.status.code(), checks)
    };

    let (bare_code, bare_checks) = doctor_output("scratch");
    let (qualified_code, qualified_checks) = doctor_output("ops::scratch");
    assert_eq!(
        bare_checks, qualified_checks,
        "bare vs qualified must read alike"
    );
    assert_eq!(bare_code, qualified_code);
    // …and the shared reading is a real check, not a shared `0 of 0` blind spot. The
    // *verdict* is left to the host's backend (`1 of 1` here, `0 of 1` where nothing
    // can confine); what this pins is that the bare reference is probed at all, under
    // the policy's resolved name.
    assert!(
        !bare_checks.contains("0 of 0"),
        "the bare reference must be probed: {bare_checks}"
    );
    assert!(
        bare_checks.contains("sandbox") && bare_checks.contains("ops::scratch"),
        "the row names the resolved policy: {bare_checks}"
    );
}

/// The three shipped examples whose `sandbox repo-only` writes `read_write` on two
/// lines — a literal tree, then the per-run scratch dir. The same set the in-src
/// `every_two_line_sandbox_example_grants_both_lines` asserts the composition for,
/// so both halves of the criterion cover the same files.
const TWO_LINE_SANDBOX_EXAMPLES: [&str; 3] = [
    "afkd.conf",
    "gallery/06-sandbox.conf",
    "gallery/24-constants.conf",
];

#[test]
fn doctor_confines_the_shipped_example_sandboxes() {
    // Their scratch line used to be inert; now that a list key folds, all three
    // compose a real `@{run:scratch_dir}` grant — and `doctor` must still report
    // them confinable, against the stand-in run context (ADR-0014 §7).
    //
    // The ROW is the assertion, never the exit code: `examples/afkd.conf` exits 3 on
    // unrelated checks (a `codex` not on PATH, unbundled skills). Nor is the spacing
    // matched — the check-name column is padded to the longest name in *that* config.
    let examples = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples");
    for file in TWO_LINE_SANDBOX_EXAMPLES {
        let home = empty_home();
        // A pinned, empty `TMPDIR`: the stand-in scratch dir is derived from it.
        let tmp = TempDir::new().expect("tempdir for TMPDIR");
        let output = cmd_with_home(&home)
            .env("TMPDIR", tmp.path())
            .arg("doctor")
            .arg(format!("{examples}/{file}"))
            .output()
            .expect("run doctor");
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let row = combined
            .lines()
            .find(|l| l.contains("sandbox") && l.contains("repo-only"))
            .unwrap_or_else(|| panic!("{file}: a row for repo-only: {combined}"))
            .to_string();
        if common::bwrap_available() {
            assert!(
                row.ends_with("→ confinable on this host (run paths checked against a stand-in)"),
                "{file}: the folded scratch grant still composes and confines: {row}"
            );
        } else {
            // No confinement backend here: fail-closed, exactly as the sibling
            // `doctor_confines_a_sandbox_that_names_the_run_scratch_dir` asserts.
            assert!(row.contains("no confinement backend"), "{file}: {combined}");
        }
        assert!(
            !combined.contains("could not be composed"),
            "{file}: the deferred path must compose against the stand-in: {combined}"
        );
    }
}

/// A controlled home wiring a `claude` agent whose skill `tg` declares
/// `requires-executables: [python3]` (ADR-0044), rooted at the home itself so the
/// skill resolves from `<home>/.config/afkd/skills/tg/`. Only the manifest frontmatter is
/// planted — `doctor` reads the declaration, no `.py` is needed. Returns the home;
/// point the binary's `PATH` at a stub bin dir to drive the present/absent verdict.
fn home_with_skill_declared_python3() -> TempDir {
    let home = TempDir::new().expect("tempdir");
    let conf = config_dir_in(home.path()).join("afkd.conf");
    std::fs::create_dir_all(conf.parent().expect("has parent")).expect("mk the config dir");
    std::fs::write(
        &conf,
        format!(
            r#"
            agent a {{ worker claude {{ skills tg }} }}
            service s {{
              work_dir "{root}"
              trigger interval {{ }}
              run {{ run_agent a {{ prompt "x" }} }}
            }}
            "#,
            root = home.path().display(),
        ),
    )
    .expect("write default config");
    let skill = config_dir_in(home.path()).join("skills").join("tg");
    std::fs::create_dir_all(&skill).expect("mk skill dir");
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: tg\nrequires-executables: [python3]\n---\n",
    )
    .expect("write SKILL.md");
    home
}

#[test]
fn doctor_skill_declared_python3_present_on_path_is_ready() {
    // ADR-0044 folding proven through the WHOLE binary: a skill-declared `python3`
    // (beside the worker's own `claude` requirement) is probed, and with BOTH stubbed
    // on a controlled PATH every probe resolves+runs ⇒ the host is ready, exit 0.
    // Stubbing `claude` too isolates the skill-declared `python3` as the sole
    // differentiator from the absent case below. The third check is the skill's own
    // resolution row (ADR-0017 §5) — `tg` is planted under the home's skills root.
    let home = home_with_skill_declared_python3();
    let bin = bin_dir_with_stubs(&["claude", "python3"]);
    cmd_with_home(&home)
        .env("PATH", bin.path())
        .arg("doctor")
        .assert()
        .code(0)
        // `doctor` shows no `✓ valid` config verdict — host readiness only.
        .stdout(predicate::str::contains(": valid").not())
        .stdout(predicate::str::contains("python3"))
        .stdout(predicate::str::contains("✓ ready — 3 of 3 checks passed"));
}

#[test]
fn doctor_skill_declared_python3_absent_reports_the_gap() {
    // The absent half: the SAME config/skill, but a PATH holding only `claude` (no
    // `python3`) ⇒ the skill-declared `python3` probe resolves nothing ⇒ host not
    // ready, exit 3 naming `python3` as FAILED. The config still constructs (valid),
    // so this is the host-not-ready exit, distinct from a config fault (exit 1).
    let home = home_with_skill_declared_python3();
    let bin = bin_dir_with_stubs(&["claude"]);
    cmd_with_home(&home)
        .env("PATH", bin.path())
        .arg("doctor")
        .assert()
        .code(3)
        // `doctor` shows no `✓ valid` config verdict — host readiness only.
        .stdout(predicate::str::contains(": valid").not())
        // The absent `python3` probe fails: its row flips to `✗` and the readiness
        // line says not ready (exit 3).
        .stdout(predicate::str::contains("✗ python3"))
        .stdout(predicate::str::contains("✗ not ready"));
}

/// A controlled home whose config declares a `claude` agent naming the bundled
/// `trello` skill, with **no** override planted — so `trello` resolves from the
/// compiled-in embed (the lowest-precedence virtual root, ADR-0062 amendment) unless
/// the caller plants an override with [`plant_skill`]. Rooted at the home so a planted
/// override resolves from `<home>/.config/afkd/skills/trello/`.
fn home_declaring_trello_skill() -> TempDir {
    let home = TempDir::new().expect("tempdir");
    let conf = config_dir_in(home.path()).join("afkd.conf");
    std::fs::create_dir_all(conf.parent().expect("has parent")).expect("mk the config dir");
    std::fs::write(
        &conf,
        format!(
            r#"
            agent a {{ worker claude {{ skills trello }} }}
            service s {{
              work_dir "{root}"
              trigger interval {{ }}
              run {{ run_agent a {{ prompt "x" }} }}
            }}
            "#,
            root = home.path().display(),
        ),
    )
    .expect("write default config");
    home
}

/// Plant an override skill `<name>` under `<home>/.config/afkd/skills/<name>/` declaring
/// `requires-executables: [<exe>]` (ADR-0044). Only the manifest frontmatter is
/// written — `doctor` reads the declaration, no `.py` is needed.
fn plant_skill(home: &TempDir, name: &str, exe: &str) {
    let skill = config_dir_in(home.path()).join("skills").join(name);
    std::fs::create_dir_all(&skill).expect("mk skill dir");
    std::fs::write(
        skill.join("SKILL.md"),
        format!("---\nname: {name}\nrequires-executables: [{exe}]\n---\n"),
    )
    .expect("write SKILL.md");
}

#[test]
fn doctor_resolves_a_bundled_skill_from_the_embed() {
    // ADR-0062 amendment through the WHOLE binary: a bundled skill (`trello`) named by
    // a config with NO override planted is resolved by `doctor` straight from the
    // embed, and its declared `python3` probed — proving the embed participates in the
    // host-requirement pass end-to-end. With both `claude` and `python3` stubbed the
    // host is ready (exit 0) — the third check being `trello`'s own resolution row,
    // ready off the embed (ADR-0017 §5).
    let home = home_declaring_trello_skill();
    let bin = bin_dir_with_stubs(&["claude", "python3"]);
    cmd_with_home(&home)
        .env("PATH", bin.path())
        .arg("doctor")
        .assert()
        .code(0)
        // `doctor` shows no `✓ valid` config verdict — host readiness only.
        .stdout(predicate::str::contains(": valid").not())
        .stdout(predicate::str::contains("python3"))
        .stdout(predicate::str::contains("✓ ready — 3 of 3 checks passed"));
}

#[test]
fn doctor_override_shadows_the_bundled_skill() {
    // ADR-0062 amendment precedence through the binary: an override `skills/trello`
    // requiring `git` shadows the bundled `trello` (which requires `python3`), so
    // `doctor` probes `git`, NOT `python3`. A PATH holding `claude` + `git` (no
    // `python3`) is therefore ready (exit 0); were the embed resolved instead, the
    // missing `python3` would fail it. The third check is `trello`'s own resolution
    // row, which names the overriding path it resolved to (ADR-0017 §5).
    let home = home_declaring_trello_skill();
    plant_skill(&home, "trello", "git");
    let bin = bin_dir_with_stubs(&["claude", "git"]);
    cmd_with_home(&home)
        .env("PATH", bin.path())
        .arg("doctor")
        .assert()
        .code(0)
        // `doctor` shows no `✓ valid` config verdict — host readiness only.
        .stdout(predicate::str::contains(": valid").not())
        .stdout(predicate::str::contains("git"))
        .stdout(predicate::str::contains("python3").not())
        .stdout(predicate::str::contains("✓ ready — 3 of 3 checks passed"));
}

/// A controlled home whose config declares `skills <name>` on a claude agent, rooted
/// at the home so a skill planted with [`plant_skill`] resolves from
/// `<home>/.config/afkd/skills/<name>/`. The unresolvable-skill sibling of
/// [`home_declaring_trello_skill`], parameterized on the name so the same fixture
/// drives the typo and its correct spelling.
fn home_declaring_skill(name: &str) -> TempDir {
    let home = TempDir::new().expect("tempdir");
    let conf = config_dir_in(home.path()).join("afkd.conf");
    std::fs::create_dir_all(conf.parent().expect("has parent")).expect("mk the config dir");
    std::fs::write(
        &conf,
        format!(
            r#"
            agent bot {{ worker claude {{ skills {name} }} }}
            service discuss {{
              work_dir "{root}"
              trigger interval {{ }}
              run {{ run_agent bot {{ prompt "x" }} }}
            }}
            "#,
            root = home.path().display(),
        ),
    )
    .expect("write default config");
    home
}

#[test]
fn validate_warns_on_an_unbundled_skill_name() {
    // ADR-0017 §5 through the WHOLE binary, over the live typo: `skills
    // trello/commenting` is a namespaced near-miss of the bundled `trello` that
    // resolves nowhere and is silently dropped at run time. `validate` still exits 0
    // and says `valid` — a hard error would reject a config that is correct on a host
    // whose skills root holds the name — but the `⚠` card names BOTH the skill and the
    // agent it was declared on, and its `→` tail says what a namespaced name means.
    cmd_with_home(&home_declaring_skill("trello/commenting"))
        .arg("validate")
        .assert()
        .code(0)
        .stdout(predicate::str::contains(": valid"))
        .stderr(predicate::str::contains("⚠ "))
        .stderr(predicate::str::contains(
            "Skill `trello/commenting` in agent `bot` is not bundled",
        ))
        .stderr(predicate::str::contains(
            "a namespaced name is a path under a skills root",
        ));
}

#[test]
fn validate_is_silent_for_a_bundled_skill_name() {
    // The clean half of the same fixture: the correctly-spelled `skills trello` is
    // carried by the embed, so the static pass says nothing at all — a config that
    // raises no warning is byte-for-byte unchanged by this check.
    cmd_with_home(&home_declaring_skill("trello"))
        .arg("validate")
        .assert()
        .code(0)
        .stdout(predicate::str::contains(": valid"))
        .stderr(predicate::str::contains("⚠").not());
}

/// Install a plugin named `plugin` under `home`'s plugins root, carrying `skills`, and
/// declaring `requires-executables: [<exe>]` on each (ADR-0044/ADR-0082 amendment). A
/// `conf-pack` shape, because a skill is data: the shape rules that gate `exec` do not
/// apply, and the shape with no executable is the one that proves it.
fn install_plugin_with_skills(home: &TempDir, plugin: &str, skills: &[&str], exe: &str) {
    let dir = config_dir_in(home.path()).join("plugins").join(plugin);
    std::fs::create_dir_all(&dir).expect("mk the plugin dir");
    std::fs::write(
        dir.join("afkd-plugin.toml"),
        format!(
            "name = \"{plugin}\"\nversion = \"0.3.1\"\nproto = 1\nshape = \"conf-pack\"\n\
             source = \"https://github.com/example/afkd-{leaf}\"\n",
            leaf = plugin.rsplit('/').next().unwrap_or(plugin),
        ),
    )
    .expect("write the manifest");
    for skill in skills {
        let dir = dir.join("skills").join(skill);
        std::fs::create_dir_all(&dir).expect("mk the skill dir");
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {skill}\nrequires-executables: [{exe}]\n---\n"),
        )
        .expect("write SKILL.md");
    }
}

#[test]
fn validate_is_silent_for_a_skill_an_installed_plugin_supplies() {
    // ADR-0082 amendment through the WHOLE binary: `skills inbox/triage` names what the
    // installed `inbox` plugin actually carries, so the unbundled-skill note does not
    // fire. Without this the note would fire on every CORRECT plugin-skill name, which
    // is what trains an operator to ignore a warning.
    let home = home_declaring_skill("inbox/triage");
    install_plugin_with_skills(&home, "inbox", &["triage"], "git");
    cmd_with_home(&home)
        .arg("validate")
        .assert()
        .code(0)
        .stdout(predicate::str::contains(": valid"))
        .stderr(predicate::str::contains("⚠").not());
}

#[test]
fn validate_still_warns_when_no_installed_plugin_supplies_the_name() {
    // The other half of the pair, and the reason the suppression set is an EXACT
    // inventory rather than a prefix rule: a typo in the LEAF (`triag`) warns even
    // though the plugin is installed, and a name whose plugin is not installed at all
    // warns too. Both spellings are otherwise perfectly well-formed.
    let home = home_declaring_skill("inbox/triag");
    install_plugin_with_skills(&home, "inbox", &["triage"], "git");
    cmd_with_home(&home)
        .arg("validate")
        .assert()
        .code(0)
        .stderr(predicate::str::contains(
            "Skill `inbox/triag` in agent `bot` is not bundled",
        ));

    let home = home_declaring_skill("outbox/triage");
    install_plugin_with_skills(&home, "inbox", &["triage"], "git");
    cmd_with_home(&home)
        .arg("validate")
        .assert()
        .code(0)
        .stderr(predicate::str::contains(
            "Skill `outbox/triage` in agent `bot` is not bundled",
        ));
}

#[test]
fn doctor_resolves_a_plugin_supplied_skill_and_probes_what_it_declares() {
    // `doctor` may stat, so it decides: the plugin's own `skills` directory is the third
    // tier, and a skill found there is `✓` — with the `requires-executables` it declares
    // probed like any other on-disk skill's (ADR-0044). The scoped spelling rides along,
    // since a scoped plugin's name is the one afkd itself composes with an `@`.
    let home = home_with_config(
        r#"
        agent bot { worker claude { skills inbox/triage @testplugs/webui/triage } }
        service s {
          trigger interval { }
          run { run_agent bot { prompt "x" } }
        }
        "#,
    );
    install_plugin_with_skills(&home, "inbox", &["triage"], "git");
    install_plugin_with_skills(&home, "@testplugs/webui", &["triage"], "git");
    let bin = bin_dir_with_stubs(&["claude", "git"]);
    cmd_with_home(&home)
        .env("PATH", bin.path())
        .arg("doctor")
        .assert()
        .code(0)
        .stdout(predicate::str::contains("✓ skill   inbox/triage"))
        .stdout(predicate::str::contains(
            "✓ skill   @testplugs/webui/triage",
        ))
        // The executable the plugin's skill declares is probed, not ignored.
        .stdout(predicate::str::contains("git"));
}

#[test]
fn doctor_names_the_plugins_skills_dir_among_the_places_it_looked() {
    // When the name does NOT resolve, the reason has to say where afkd looked — and for
    // a plugin-prefixed name that includes the plugin's own `skills` directory, because
    // `doctor`'s "looked in" list and the run's search are the same `candidate_dirs`.
    // The plugin is installed and simply does not carry `triage`, which is the case an
    // operator actually hits.
    let home = home_declaring_skill("inbox/triage");
    install_plugin_with_skills(&home, "inbox", &["board-tour"], "git");
    let bin = bin_dir_with_stubs(&["claude", "git"]);
    let looked = config_dir_in(home.path())
        .join("plugins/inbox/skills/triage/SKILL.md")
        .display()
        .to_string();
    cmd_with_home(&home)
        .env("PATH", bin.path())
        .arg("doctor")
        .assert()
        .code(3)
        .stdout(predicate::str::contains("✗ not ready"))
        .stdout(predicate::str::contains(looked));
}

#[test]
fn doctor_fails_a_plugin_skills_absent_executable() {
    // ADR-0044 reaches a plugin skill for free, and the proof is a failing probe: the
    // skill resolves, declares a tool that is not on `PATH`, and `doctor` exits 3
    // naming it.
    let home = home_declaring_skill("inbox/triage");
    install_plugin_with_skills(&home, "inbox", &["triage"], "afkd-no-such-tool");
    let bin = bin_dir_with_stubs(&["claude"]);
    cmd_with_home(&home)
        .env("PATH", bin.path())
        .arg("doctor")
        .assert()
        .code(3)
        .stdout(predicate::str::contains("✗ afkd-no-such-tool"))
        .stdout(predicate::str::contains("✗ not ready"));
}

#[test]
fn validate_accepts_a_worker_that_repeats_skills() {
    // The operator-visible half of the `take_list` drain: `skills` written on two
    // lines used to promote only the first, leaving the second entry in the vendor
    // tree — where claude's `reject_unknown` faulted it as an *unknown* setting, at
    // the second line, for a legal repeat. Both bundled names now promote, so the
    // config is valid and silent.
    cmd_with_home(&home_with_config(
        r#"agent bot {
             worker claude {
               model opus
               skills "trello"
               skills "gitea"
             }
           }
           service s {
             work_dir "/tmp"
             trigger interval { every 1h }
             run { run_agent bot { prompt "x" } }
           }"#,
    ))
    .arg("validate")
    .assert()
    .code(0)
    .stdout(predicate::str::contains(": valid"))
    .stderr(predicate::str::contains("unknown setting `skills`").not())
    .stderr(predicate::str::contains("⚠").not());
}

#[test]
fn validate_rejects_a_setting_set_twice() {
    // The operator-visible half of the cardinality rule, through the WHOLE binary:
    // `model opus` then `model sonnet` used to load clean and silently run opus.
    // It is now a hard fault reported in the same `path:line` shape as an unknown
    // setting — the line to delete (4), naming the line that already set it (3).
    // The `skills` repeat above stays valid: that key IS declared repeatable.
    cmd_with_home(&home_with_config(
        "agent bot {\n\
         \x20 worker claude {\n\
         \x20   model opus\n\
         \x20   model sonnet\n\
         \x20   allowed_tools \"Bash(git *)\"\n\
         \x20 }\n\
         }\n\
         service s {\n\
         \x20 work_dir \"/tmp\"\n\
         \x20 trigger interval { every 1h }\n\
         \x20 run { run_agent bot { prompt \"x\" } }\n\
         }\n",
    ))
    .arg("validate")
    .assert()
    .failure()
    .stderr(predicate::str::contains("model"))
    .stderr(predicate::str::contains(
        "is set more than once (line 3 already set it); keep one",
    ))
    .stderr(predicate::str::contains("afkd.conf:4"));
}

#[test]
fn doctor_fails_an_unresolvable_skill() {
    // The `doctor` half of the pair, end-to-end: the same typo is a HARD failure here
    // — statting the machine is precisely doctor's job — rendered as its own named
    // `✗ skill  trello/commenting` row whose reason names every tier it looked in, and
    // gating exit 3. `claude` is stubbed so the skill row is the sole failure.
    let home = home_declaring_skill("trello/commenting");
    let bin = bin_dir_with_stubs(&["claude"]);
    cmd_with_home(&home)
        .env("PATH", bin.path())
        .arg("doctor")
        .assert()
        .code(3)
        .stdout(predicate::str::contains("✗ skill"))
        .stdout(predicate::str::contains("trello/commenting"))
        .stdout(predicate::str::contains(
            "no SKILL.md in any skills root and not a bundled skill",
        ))
        .stdout(predicate::str::contains("the bundled skills"))
        .stdout(predicate::str::contains(
            "✗ not ready — 1 of 2 checks passed (1 failed: skill/trello/commenting)",
        ));
}

#[test]
fn doctor_passes_a_skill_supplied_only_by_a_skills_root() {
    // `validate` warns (it may not stat, so it cannot know better) while `doctor`,
    // which may, passes it — so an operator whose skills live in
    // `~/.config/afkd/skills` is nudged, never blocked.
    let home = home_declaring_skill("team/helper");
    plant_skill(&home, "team/helper", "git");
    let bin = bin_dir_with_stubs(&["claude", "git"]);
    cmd_with_home(&home)
        .arg("validate")
        .assert()
        .code(0)
        .stdout(predicate::str::contains(": valid"))
        .stderr(predicate::str::contains(
            "Skill `team/helper` in agent `bot` is not bundled",
        ));
    cmd_with_home(&home)
        .env("PATH", bin.path())
        .arg("doctor")
        .assert()
        .code(0)
        .stdout(predicate::str::contains("✓ skill"))
        .stdout(predicate::str::contains("team/helper"))
        .stdout(predicate::str::contains("found at"))
        .stdout(predicate::str::contains("✓ ready — 3 of 3 checks passed"));
}

#[test]
fn validate_and_doctor_catch_a_call_site_skills_override() {
    // A typo in a call-site `worker { skills … }` override is a separate list from the
    // definition's and carries its own typo — caught on both surfaces. The `validate`
    // wording says the name came from an override (its line is the enclosing `service`
    // header, since no step carries one), and `doctor` fails the typo's row while the
    // definition's bundled `trello` stays ready.
    let home = TempDir::new().expect("tempdir");
    let conf = config_dir_in(home.path()).join("afkd.conf");
    std::fs::create_dir_all(conf.parent().expect("has parent")).expect("mk the config dir");
    std::fs::write(
        &conf,
        format!(
            r#"
            agent bot {{ worker claude {{ skills trello }} }}
            service discuss {{
              work_dir "{root}"
              trigger interval {{ }}
              run {{ run_agent bot {{ worker {{ skills trello/commenting }} }} }}
            }}
            "#,
            root = home.path().display(),
        ),
    )
    .expect("write default config");
    cmd_with_home(&home)
        .arg("validate")
        .assert()
        .code(0)
        .stdout(predicate::str::contains(": valid"))
        .stderr(predicate::str::contains(
            "Skill `trello/commenting` in a `run_agent bot` override is not bundled",
        ));
    let bin = bin_dir_with_stubs(&["claude", "python3"]);
    cmd_with_home(&home)
        .env("PATH", bin.path())
        .arg("doctor")
        .assert()
        .code(3)
        .stdout(predicate::str::contains("✗ skill"))
        .stdout(predicate::str::contains(
            "(1 failed: skill/trello/commenting)",
        ));
}

#[test]
fn unpack_skills_lands_the_bundled_set_then_refuses_a_second_run() {
    // ADR-0062 amendment through the WHOLE binary: `afkd unpack-skills` into a fresh
    // home exits 0 and lands `skills/trello/SKILL.md` + an executable helper; a second
    // run (now non-empty) exits 1 with a refusal and leaves the tree untouched.
    let home = empty_home();
    cmd_with_home(&home)
        .arg("unpack-skills")
        .assert()
        .code(0)
        .stdout(predicate::str::contains("Unpacked"))
        .stdout(predicate::str::contains("skills"));

    let trello = config_dir_in(home.path()).join("skills").join("trello");
    assert!(
        trello.join("SKILL.md").is_file(),
        "the manifest was unpacked"
    );
    let helper = trello.join("post_comment.py");
    let mode = std::fs::metadata(&helper)
        .expect("helper metadata")
        .permissions()
        .mode();
    assert!(
        mode & 0o111 != 0,
        "the helper is executable (mode {mode:o})"
    );

    // A second run: the tier is now non-empty ⇒ git-clone-style refusal, exit 1.
    cmd_with_home(&home)
        .arg("unpack-skills")
        .assert()
        .code(1)
        .stderr(predicate::str::contains("refusing to unpack"))
        .stderr(predicate::str::contains("not empty"));
    // The already-unpacked manifest is untouched.
    assert!(trello.join("SKILL.md").is_file());

    // The tier `unpack-skills` just wrote is the tier
    // resolution *reads*. Seed a config declaring the bundled `trello` and run the real
    // `doctor`: it must report the skill `found at` the unpacked manifest — the override
    // tier shadowing the embed — rather than "provided by the bundled skills", which is
    // what it would say if the write and the read disagreed about the config directory.
    std::fs::write(
        config_dir_in(home.path()).join("afkd.conf"),
        format!(
            r#"
            agent bot {{ worker claude {{ skills trello }} }}
            service discuss {{
              work_dir "{root}"
              trigger interval {{ }}
              run {{ run_agent bot {{ prompt "x" }} }}
            }}
            "#,
            root = home.path().display(),
        ),
    )
    .expect("write default config");
    let bin = bin_dir_with_stubs(&["claude", "python3"]);
    cmd_with_home(&home)
        .env("PATH", bin.path())
        .arg("doctor")
        .assert()
        .code(0)
        .stdout(predicate::str::contains("✓ skill"))
        .stdout(predicate::str::contains(format!(
            "found at {}",
            trello.join("SKILL.md").display()
        )));
}

#[test]
fn trace_renders_a_past_runs_tree_offline_from_a_fixture() {
    // ADR-0068 decision 5 through the WHOLE binary: `afkd trace <trace.jsonl>` reads a
    // committed fixture and renders the run's tree to stdout — NO daemon, NO socket, NO
    // `$HOME` (a file path is resolved directly, and `cmd_in` pins both home anchors off).
    // The nested `nightly ▸ echo hi / false` structure prints, the failing leaf carries `✗`,
    // and exit is 0 (the render succeeded; a run's own failures are not the tool's).
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("trace")
        .join("trace.jsonl");
    cmd_in(&empty_dir())
        .arg("trace")
        .arg(&fixture)
        .assert()
        .code(0)
        .stdout(predicate::str::contains("nightly"))
        .stdout(predicate::str::contains("echo hi"))
        .stdout(predicate::str::contains("false"))
        .stdout(predicate::str::contains('✗'));
}

#[test]
fn trace_with_no_run_prints_usage_and_exits_2() {
    // A bare `afkd trace` needs to be told which run; it prints a usage line to stderr and
    // exits 2 (usage), like a surplus-positional refusal.
    cmd_in(&empty_dir())
        .arg("trace")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("trace needs a run"));
}

#[test]
fn trace_on_a_missing_run_exits_1_naming_the_state_dir() {
    // A `<service>/<run>` that resolves to no `trace.jsonl` is a not-found fault (exit 1),
    // rendered to stderr — not a panic. `$HOME` is a controlled empty home so the default
    // base is deterministic, and the reported path is the ADR-0075 **state** dir's `runs/`
    // — the negative half of the positive read-back below.
    let home = empty_home();
    let missing = state_dir_in(home.path())
        .join("runs")
        .join("no_such_service")
        .join("260101-000000")
        .join("trace.jsonl");
    cmd_with_home(&home)
        .arg("trace")
        .arg("no_such_service/260101-000000")
        .assert()
        .code(1)
        .stderr(predicate::str::contains("no trace found"))
        .stderr(predicate::str::contains(missing.display().to_string()));
}

#[test]
fn trace_with_no_anchor_exits_1_naming_the_state_dir() {
    // ADR-0075 corrected: with NO anchor at all — `cmd_in` clears every `$XDG_*_HOME`
    // and `$AFKD_HOME` and removes `$HOME` — a `<service>/<run>` argument cannot be
    // resolved to a base at all, so `trace` faults `HomeUnset` rather than reaching for a
    // relative tree. The message must now name the **state** directory (the corpus's family
    // since the data one was retired) and `$XDG_STATE_HOME`, on stderr, exit 1. Driven
    // through the whole binary, which is where the operator actually reads it.
    cmd_in(&empty_dir())
        .arg("trace")
        .arg("no_such_service/260101-000000")
        .assert()
        .code(1)
        .stderr(predicate::str::contains("no afkd directory anchor is set"))
        .stderr(predicate::str::contains("$XDG_STATE_HOME"))
        .stderr(predicate::str::contains(
            "afkd's state directory (~/.local/state/afkd)",
        ))
        .stderr(predicate::str::contains("to resolve a run under its runs/"));
}

#[test]
fn trace_resolves_a_service_run_under_the_state_dir() {
    // ADR-0075 corrected: `afkd trace <service>/<run>` resolves under afkd's **state**
    // directory's `runs/`, beside the daemon log rather than in a family of its own. Plant
    // the committed trace fixture at the path the run writer would have minted — under a
    // **namespaced** service, so the `::` → `__` segment encoding is exercised on the way
    // in — and read it back through the whole binary.
    let home = empty_home();
    let run_dir = state_dir_in(home.path())
        .join("runs")
        .join("räumungsort__bänke")
        .join("260819-013510-card-wxw3zjrN-1");
    std::fs::create_dir_all(&run_dir).expect("mk the run dir under the state dir");
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("trace")
        .join("trace.jsonl");
    std::fs::copy(&fixture, run_dir.join("trace.jsonl")).expect("plant the trace fixture");

    cmd_with_home(&home)
        .arg("trace")
        .arg("räumungsort::bänke/260819-013510-card-wxw3zjrN-1")
        .assert()
        .code(0)
        .stdout(predicate::str::contains("nightly"))
        .stdout(predicate::str::contains("echo hi"))
        .stdout(predicate::str::contains('✗'));
}

#[test]
fn doctor_invalid_config_exits_1_without_probing() {
    // An invalid config short-circuits to the aligned findings card (exit 1) and is
    // NEVER probed — even with a PATH that would fail a probe, the readiness block
    // never appears (ADR-0014 §3). This proves exit 1 (config) ≠ exit 3 (host).
    let empty = TempDir::new().expect("tempdir for an empty PATH");
    cmd_with_home(&home_with_config(
        r#"service s { trigger bogus { } run { run_cmd "true" } }"#,
    ))
    .env("PATH", empty.path())
    .arg("doctor")
    .assert()
    .code(1)
    .stderr(predicate::str::contains("Unknown trigger kind"))
    // Exit 1 (config) ≠ exit 3 (host) — no readiness block reaches stdout
    // (no check glyph, no `ready` verdict); exit 1 prints nothing to stdout.
    .stdout(predicate::str::contains("ready").not())
    .stdout(predicate::str::contains('✓').not());
}

#[test]
fn doctor_returns_immediately_without_polling() {
    // Like `validate`, `doctor` is `run` MINUS the supervisor: it must NOT block
    // in the polling loop even on a config with an interval service.
    let home = home_with_config(
        r#"service watcher { trigger interval { every 1s } run { run_cmd "true" } }"#,
    );
    let mut child = Daemon::new(
        StdCommand::new(bin_path())
            .current_dir(home.path())
            .env("HOME", home.path())
            .env_remove("AFKD_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_STATE_HOME")
            .arg("doctor")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn afkd doctor"),
    );

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait().expect("poll child") {
            break status;
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            panic!("`doctor` did not return promptly — it must not enter the polling mode");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(status.code(), Some(0), "a valid config is ready");
}

// --- colour: decided by the stream, not by `$TERM` --------------------------
//
// `termcolor`'s `ColorChoice::Auto` consults `TERM`/`NO_COLOR` and leaves tty
// detection to the caller, so the renderer gates each stream on its own
// `is_terminal()`. The locks below: a redirect is plain whatever `TERM` says (and
// byte-identical either way), a real terminal still gets colour, `NO_COLOR` still
// suppresses it there, and the two streams are decided independently. The pty tests
// reuse the [`PtyMaster`]/`openpty` scaffolding of the run-mode section below —
// they want a tty-shaped fd, not a *controlling* terminal, so no `pre_exec` hook.

/// An ESC byte: the presence of any is the presence of an ANSI escape sequence.
const ESC: u8 = 0x1b;

/// Run `args` twice against the same `home` — once with `TERM` set, once with it
/// removed, `NO_COLOR` removed from both — and assert the captured stdout/stderr are
/// byte-identical and escape-free. `TERM` set with `NO_COLOR` unset is precisely the
/// configuration that wrote escapes into the pipe before the fix; the same `home`
/// across both arms keeps the paths in the output identical.
fn assert_piped_output_ignores_term(home: &TempDir, args: &[&str], code: i32) {
    let run = |term: Option<&str>| {
        let mut c = cmd_with_home(home);
        c.args(args).env_remove("NO_COLOR");
        match term {
            Some(t) => c.env("TERM", t),
            None => c.env_remove("TERM"),
        };
        let out = c.output().expect("run afkd on a pipe");
        assert_eq!(out.status.code(), Some(code), "exit code is deterministic");
        out
    };
    let with_term = run(Some("xterm-256color"));
    let without_term = run(None);

    for (stream, a, b) in [
        ("stdout", &with_term.stdout, &without_term.stdout),
        ("stderr", &with_term.stderr, &without_term.stderr),
    ] {
        assert!(
            !a.contains(&ESC),
            "piped {stream} carries an ANSI escape with TERM set: {:?}",
            String::from_utf8_lossy(a)
        );
        assert_eq!(
            a,
            b,
            "piped {stream} differs with and without TERM:\n  with: {:?}\n   w/o: {:?}",
            String::from_utf8_lossy(a),
            String::from_utf8_lossy(b)
        );
    }
}

#[test]
fn piped_doctor_output_is_byte_identical_with_and_without_term() {
    // `afkd doctor > f` from a shell with `TERM` set must produce a file with no ANSI
    // escapes. An interval-only config declares no host need ⇒ zero probes, exit 0,
    // fully deterministic output. assert_cmd gives the child a pipe, so this *is* the
    // redirect. Covers the stdout half (doctor's report is stdout-only).
    let home = home_with_config(r#"service s { trigger interval { } run { run_cmd "true" } }"#);
    assert_piped_output_ignores_term(&home, &["doctor"], 0);
}

#[test]
fn piped_validate_card_is_byte_identical_with_and_without_term() {
    // The stderr half: an invalid config (no action block) renders the findings card to
    // stderr and the `✗ invalid` verdict to stdout, colouring the glyph on both. Piped,
    // both must stay plain — and identical whatever `TERM` says.
    let home = home_with_config(r#"service s { trigger interval { } }"#);
    assert_piped_output_ignores_term(&home, &["validate"], 1);
}

/// Spawn `afkd validate` with `HOME`/CWD at `home`, **stderr on a pty slave** and
/// **stdout on an ordinary pipe** — the mixed shape that proves the two streams are
/// decided from their own handles. `NO_COLOR` is removed, then `env` is applied on top.
/// The parent's copy of the slave fd is dropped with the `Command`, so a post-exit drain
/// of the master reaches end-of-stream instead of blocking forever.
fn spawn_validate_with_stderr_on_pty(home: &TempDir, env: &[(&str, &str)]) -> (Daemon, PtyMaster) {
    let mut master_fd: libc::c_int = -1;
    let mut slave_fd: libc::c_int = -1;
    let rc = unsafe {
        libc::openpty(
            &mut master_fd,
            &mut slave_fd,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    assert_eq!(rc, 0, "openpty failed: {}", std::io::Error::last_os_error());
    // SAFETY: `openpty` just handed us two fresh, exclusively-owned fds.
    let master = unsafe { OwnedFd::from_raw_fd(master_fd) };
    let slave = unsafe { OwnedFd::from_raw_fd(slave_fd) };
    let mut cmd = StdCommand::new(bin_path());
    cmd.current_dir(home.path())
        .env("HOME", home.path())
        .env_remove("AFKD_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME")
        .env_remove("NO_COLOR")
        .envs(env.iter().copied())
        .arg("validate")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(slave));
    let child = Daemon::new(cmd.spawn().expect("spawn afkd validate"));
    // `cmd` still holds the slave fd it dup'd into the child; while any copy stays open
    // the master never sees end-of-stream. Drop it before anyone reads the master.
    drop(cmd);
    (child, PtyMaster { fd: master })
}

/// A `validate`-invalid home whose findings card is a handful of bytes — far under the
/// pty's buffer, so the child never blocks on an undrained master.
fn home_with_invalid_config() -> TempDir {
    home_with_config(r#"service s { trigger interval { } }"#)
}

#[test]
fn a_tty_stderr_is_coloured_while_a_piped_stdout_stays_plain() {
    // Colour survives on a real terminal, and the two handles are decided independently:
    // one run, stderr on a pty and stdout on a pipe. A single shared `is_terminal()`
    // answer would fail this whichever way it resolved.
    let home = home_with_invalid_config();
    let (child, master) = spawn_validate_with_stderr_on_pty(&home, &[("TERM", "xterm")]);
    let out = child
        .into_child()
        .wait_with_output()
        .expect("await validate");
    assert_eq!(out.status.code(), Some(1), "an invalid config exits 1");

    let tty_stderr = master.read_all();
    assert!(
        tty_stderr.windows(5).any(|w| w == b"\x1b[31m"),
        "the findings card's `✗` is red on a tty stderr: {:?}",
        String::from_utf8_lossy(&tty_stderr)
    );
    assert!(
        !out.stdout.contains(&ESC),
        "the piped stdout verdict stays plain: {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn no_color_suppresses_colour_on_a_tty_stderr() {
    // The tty branch stays `ColorChoice::Auto`, not `Always`: on a real terminal
    // `NO_COLOR` still suppresses the escape.
    let home = home_with_invalid_config();
    let (child, master) =
        spawn_validate_with_stderr_on_pty(&home, &[("TERM", "xterm"), ("NO_COLOR", "1")]);
    let out = child
        .into_child()
        .wait_with_output()
        .expect("await validate");
    assert_eq!(out.status.code(), Some(1), "an invalid config exits 1");

    let tty_stderr = master.read_all();
    assert!(
        !tty_stderr.contains(&ESC),
        "NO_COLOR suppresses colour even on a tty: {:?}",
        String::from_utf8_lossy(&tty_stderr)
    );
    assert!(
        String::from_utf8_lossy(&tty_stderr).contains('✗'),
        "the plain findings card is still written"
    );
}

// --- run mode: supervised run + shutdown -----------------------------------
//
// A bare `afkd` blocks in the headless supervisor until a signal drains it: a first
// SIGINT/SIGTERM drains gracefully (exit 0), and a second SIGINT forces the quit
// (`kill_all` on the child process groups, exit 130). The harness spawns via
// [`spawn_bare`] and drives shutdown with [`kill_with`], synchronizing on on-disk
// markers ([`wait_path`]) rather than fixed sleeps. Timings are generous to stay
// robust on a loaded machine. (The live dashboard's `q`/`q`,`q`,`y` quit keys are the
// `afkd top` client's front-end for the same supervisor contract, ADR-0060 [D3].)

/// The path to the freshly built `afkd` binary.
fn bin_path() -> std::path::PathBuf {
    assert_cmd::cargo::cargo_bin("afkd")
}

/// The **master** of a pseudo-terminal whose slave is handed to a spawned child as a
/// tty-shaped fd (e.g. its stderr, so colour auto-detection sees a terminal). Reading it
/// drains whatever the child wrote to its slave.
struct PtyMaster {
    fd: OwnedFd,
}

impl PtyMaster {
    /// Drain the master to end-of-stream and return the bytes the child wrote to its
    /// slave. Once the last slave fd is closed a Linux master read yields the buffered
    /// bytes and *then* fails with `EIO` rather than returning `0`, so both spell
    /// end-of-stream here (the hazard `spawn_pty` in `tests/common/` documents). Call it
    /// only after the child has exited and the parent's slave copy is dropped.
    fn read_all(&self) -> Vec<u8> {
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = unsafe {
                libc::read(
                    self.fd.as_raw_fd(),
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                )
            };
            if n == 0 {
                return out;
            }
            if n < 0 {
                let err = std::io::Error::last_os_error();
                return match err.raw_os_error() {
                    Some(libc::EIO) => out,
                    Some(libc::EINTR) => continue,
                    _ => panic!("read from pty master failed: {err}"),
                };
            }
            out.extend_from_slice(&buf[..n as usize]);
        }
    }
}

/// Whether a process by pid is still alive (`kill -0` succeeds). A reaped/dead pid
/// returns false; used to prove no orphan child survives a forced quit.
fn pid_alive(pid: i32) -> bool {
    StdCommand::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[test]
fn second_interrupt_forces_exit_130() {
    // A long in-flight command so the graceful drain cannot finish before the forced
    // quit lands — forcing the kill-all + exit-130 path. The fire touches a marker just
    // before it blocks on the sleep, so the first SIGINT is only sent once a fire is
    // genuinely in flight (and the supervisor's signal handlers are installed).
    let home = home_with_config(
        r#"service slow { trigger interval { every 1s } run { run_cmd "touch inflight.marker; sleep 30" } }"#,
    );
    let child = common::spawn_headless_streaming(home.path(), &[]);

    // Wait until the first run is in flight (blocked in the sleep), then drive the forced
    // quit: the first SIGINT begins the drain (blocks on the sleep), and the second forces →
    // kill_all + exit 130. The two are ordered on the daemon's own graceful-stop notice, not
    // a fixed gap, so the first interrupt is consumed before the second — otherwise the two
    // can coalesce into one at the signal seam and the drain would never be forced.
    assert!(
        wait_path(
            &home.path().join("inflight.marker"),
            Duration::from_secs(10)
        ),
        "the first fire never started"
    );
    child.signal(libc::SIGINT);
    assert!(
        child.wait_for_stderr_line(common::DRAIN_NOTICE, Duration::from_secs(10)),
        "the first interrupt began the graceful drain"
    );
    child.signal(libc::SIGINT);

    let out = child.reap(Duration::from_secs(10));
    assert_eq!(
        out.status.code(),
        Some(130),
        "forced quit exits 130; stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn first_sigint_drains_in_flight_fire_and_runs_cleanup_then_exits_zero() {
    // A guarded `on_trigger` marks "started", then sleeps (so the fire is genuinely in
    // flight when the stop lands), then marks "finished"; `cleanup` marks "torn". We
    // wait for "started", send ONE SIGINT, and assert exit 0 with BOTH the finished
    // and torn markers present — the drain finished the fire AND ran cleanup.
    let home = home_with_config(
        r#"
        service worker {
          trigger interval { every 200ms }
          run {
            if run_cmd "test ! -f started.marker" {
              run_cmd "touch started.marker"
              run_cmd "sleep 1"
              run_cmd "touch finished.marker"
            }
          }
          cleanup { run_cmd "touch torn.marker" }
        }
        "#,
    );
    let child = spawn_bare(&home, &[]);

    // Wait until a fire is genuinely in flight (started, now in its sleep).
    assert!(
        wait_path(&home.path().join("started.marker"), Duration::from_secs(10)),
        "the first fire never started"
    );
    kill_with(&child, libc::SIGINT); // one graceful drain, while busy

    let out = reap(child, Duration::from_secs(10));
    assert_eq!(
        out.status.code(),
        Some(0),
        "first interrupt is a graceful drain → exit 0; stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        home.path().join("finished.marker").exists(),
        "the in-flight fire must complete on a graceful drain"
    );
    assert!(
        home.path().join("torn.marker").exists(),
        "cleanup must run on a graceful drain"
    );
}

#[test]
fn forced_quit_kills_the_in_flight_childs_process_group_no_orphan_survives() {
    // Reaping children on a forced quit: the mechanism is a process-group SIGKILL via
    // `kill_all` on the FORCED (second-SIGINT) path — each `run_cmd` runs in its own
    // group (ShellCommandRunner), so the forced quit reaps the in-flight child and no
    // orphan survives. A guarded fire records the shell's own pid (the group leader) then
    // `exec`s a long `sleep`; after the forced quit we poll that pid until it is gone.
    let home = home_with_config(
        r#"
        service worker {
          trigger interval { every 200ms }
          run {
            if run_cmd "test ! -f started.marker" {
              run_cmd "touch started.marker"
              run_cmd "echo $$ > child.pid; exec sleep 30"
            }
          }
        }
        "#,
    );
    let child = common::spawn_headless_streaming(home.path(), &[]);

    // Wait until the child has recorded its pid (it is now in the `exec sleep`).
    let pidfile = home.path().join("child.pid");
    assert!(
        wait_path(&pidfile, Duration::from_secs(10)),
        "the child never recorded its pid"
    );
    let child_pid: i32 = std::fs::read_to_string(&pidfile)
        .expect("read child.pid")
        .trim()
        .parse()
        .expect("child.pid is a number");
    assert!(
        pid_alive(child_pid),
        "the child should be alive before quit"
    );

    // First SIGINT → graceful drain begins (waits on the child, which ignores the stop).
    // Second SIGINT forces → kill_all SIGKILLs the child's process group (exit-130 path). The
    // second is gated on the daemon's graceful-stop notice, not a fixed gap, so the two
    // interrupts arrive as distinct events rather than coalescing at the signal seam.
    child.signal(libc::SIGINT);
    assert!(
        child.wait_for_stderr_line(common::DRAIN_NOTICE, Duration::from_secs(10)),
        "the first interrupt began the graceful drain"
    );
    child.signal(libc::SIGINT);

    let out = child.reap(Duration::from_secs(10));
    assert_eq!(
        out.status.code(),
        Some(130),
        "the forced quit exits 130; stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    // No orphan: the in-flight child's process group was killed, so its pid dies.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while pid_alive(child_pid) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !pid_alive(child_pid),
        "the forced quit must kill the in-flight child (pid {child_pid}); it outlived the daemon"
    );
}

#[test]
fn run_with_no_service_refuses_and_fails() {
    // `afkd` on a service-less config short-circuits to the no-service refusal
    // (exit 1) before any run backend — no PTY needed.
    cmd_with_home(&home_with_config(r#"workflow w { run_cmd "true" }"#))
        .assert()
        .code(1)
        .stderr(predicate::str::contains(
            "No runnable service is configured.",
        ));
}

#[test]
fn run_with_an_explicit_path_loads_that_file() {
    // `afkd PATH` loads the named file (not the default afkd.conf).
    // A service-less config there short-circuits to the no-service refusal (exit
    // 1) BEFORE the supervisor would ever block — proving the positional reached
    // `load` and ran THAT file (an empty dir would instead read-error).
    let dir = dir_with(&[("other.conf", r#"workflow w { run_cmd "true" }"#)]);
    // The run bootstraps `~/.config/afkd/` first (ADR-0020 §3), even with an explicit
    // `[PATH]`; pin HOME at the temp dir so the seeding is deterministic and never
    // touches the developer's real `$HOME`.
    cmd_in(&dir)
        .env("HOME", dir.path())
        .env_remove("AFKD_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME")
        .arg("other.conf")
        .assert()
        .code(1)
        .stderr(predicate::str::contains(
            "No runnable service is configured.",
        ));
}

#[test]
fn run_with_an_explicit_missing_path_reports_read_error() {
    // ADR-0018: `afkd PATH` for a file that does not exist surfaces the missing file
    // as a *finding* on the aligned card (exit 1), the same `main config not found` the
    // default path does — naming the explicit file, proving the positional is what was
    // opened.
    let dir = empty_dir();
    // The run bootstraps `~/.config/afkd/` first (ADR-0020 §3); pin HOME at the temp dir so
    // the seeding never touches the developer's real `$HOME`. The explicit missing
    // `[PATH]` still drives the fault after the (successful) bootstrap.
    cmd_in(&dir)
        .env("HOME", dir.path())
        .env_remove("AFKD_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME")
        .arg("nope.conf")
        .assert()
        .code(1)
        .stderr(predicate::str::contains("Main config not found"))
        .stderr(predicate::str::contains("nope.conf"))
        .stdout(predicate::str::contains(": invalid — 1 error"));
}

#[test]
fn run_bootstraps_a_fresh_home_seeding_config_and_no_skills() {
    // ADR-0020 §3/§4, ADR-0062 amendment/§13: a bare `afkd` against a temp `$HOME` with
    // no pre-existing config dir seeds the embedded config template BEFORE loading (and
    // before the supervisor arms) — and creates NEITHER the user `skills/` tier (§13:
    // it would only ever be empty) NOR a `skills_system` tier (that reconcile
    // apparatus is retired; bundled skills are sourced from the binary). We pin HOME at a fresh temp dir (never the developer's
    // real `$HOME`) and give no `[PATH]`, so the run bootstraps, then loads the
    // just-seeded default config. We spawn it, wait for the config to appear, then kill
    // it (the seeding precedes any load or supervise).
    let home = empty_home();
    let conf = config_dir_in(home.path()).join("afkd.conf");
    let skills = config_dir_in(home.path()).join("skills");
    assert!(!conf.exists(), "the home starts fresh (no config)");

    // Null the child's stdout/stderr — we only assert on the seeded files on disk, so
    // discarding the child's output is correct here. The `Daemon` guard reaps it on drop.
    let _daemon = Daemon::new(
        StdCommand::new(bin_path())
            .current_dir(home.path())
            .env("HOME", home.path())
            .env_remove("AFKD_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_STATE_HOME")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn afkd"),
    );

    // Poll for the seeded config (the bootstrap runs at the very top of the run, before
    // any config load or supervise).
    let mut seeded = false;
    for _ in 0..50 {
        if conf.is_file() {
            seeded = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    assert!(seeded, "run seeded the config into a fresh home");
    assert!(
        !skills.exists(),
        "the skills/ tier is not created (ADR-0062 §13) — the seeded config above \
         proves the bootstrap ran, so this is not vacuous"
    );
    assert!(
        !config_dir_in(home.path()).join("skills_system").exists(),
        "the retired skills_system tier is not created"
    );
    // ADR-0075: the retired dotfolder is created nowhere, and the daemon's own
    // state + data families landed in their XDG homes rather than beside the config.
    assert!(
        !home.path().join(".afkd").exists(),
        "the retired dotfolder is created nowhere"
    );
    assert!(
        state_dir_in(home.path()).join("lock").is_file(),
        "the run lock lands in the state dir"
    );
}

#[test]
fn run_bootstraps_the_afkd_home_with_home_removed() {
    // ADR-0075: the `$HOME`-less escape hatch. With `$HOME` REMOVED but `$AFKD_HOME` set
    // at a fresh temp dir, a bare `afkd` (no `[PATH]`) bootstraps `<AFKD_HOME>/afkd.conf`
    // — flat, no `.afkd` and no `afkd` leaf — then loads the seeded default, and every
    // other family collapses into that same directory. We spawn, poll for the seeded
    // config, then kill it (the seeding precedes any supervise). Output is nulled; we
    // assert only on the on-disk seed.
    let home = empty_home();
    let conf = home.path().join("afkd.conf");
    let skills = home.path().join("skills");
    assert!(!conf.exists(), "the home starts fresh (no config)");

    let _daemon = Daemon::new(
        StdCommand::new(bin_path())
            .current_dir(home.path())
            .env("AFKD_HOME", home.path())
            .env_remove("HOME")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn afkd"),
    );

    let mut seeded = false;
    for _ in 0..50 {
        if conf.is_file() {
            seeded = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    assert!(
        seeded,
        "run seeded `$AFKD_HOME/afkd.conf` even with `$HOME` removed (the escape hatch)"
    );
    // Used verbatim: no dot-directory and no XDG leaf are nested inside `$AFKD_HOME`.
    assert!(
        !home.path().join(".afkd").exists() && !home.path().join(".config").exists(),
        "$AFKD_HOME is afkd's directory itself — nothing is nested inside it"
    );
    assert!(
        !skills.exists(),
        "the skills/ tier is not created (ADR-0062 §13) — the seeded config above \
         proves the bootstrap ran, so this is not vacuous"
    );
    assert!(
        !home.path().join("skills_system").exists(),
        "the retired skills_system tier is not created"
    );
}

#[test]
fn surplus_positionals_are_a_usage_refusal() {
    // ADR-0029: the implicit run takes at most one positional PATH, identical to
    // `validate`/`doctor`; a second positional is unrecognized input ⇒ exit 2.
    cmd_in(&dir_with_config(r#"service s { trigger interval { } }"#))
        .arg("a.conf")
        .arg("b.conf")
        .arg("c.conf")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("refusing unrecognized input"))
        .stderr(predicate::str::contains("b.conf"));
}

// --- run mode: configuration faults (ADR-0002 categories, all exit 1) ------

/// Every fault renders the aligned findings card — the located `✗` finding (carrying
/// the category-specific `reason`) to stderr and the `: invalid — N error(s)` verdict
/// to stdout — and exits with the failure code. This is now byte-for-byte the same card
/// `afkd validate` produces on the same file: the run path validates up front and never
/// reaches the TUI on a fault.
///
/// The fault config is the **default** one (no `[PATH]`), so it is seeded under a
/// controlled home at `<home>/.config/afkd/`: the main `afkd.conf` is the default the
/// command resolves (ADR-0020 §2), and any sibling files (e.g. an `include` target)
/// sit beside it so include resolution — relative to the main file's directory —
/// still finds them.
fn assert_run_fault(config_files: &[(&str, &str)], reason: &str) {
    let home = TempDir::new().expect("tempdir");
    let conf_dir = config_dir_in(home.path());
    std::fs::create_dir_all(&conf_dir).expect("mk the config dir");
    for (name, content) in config_files {
        std::fs::write(conf_dir.join(name), content).expect("write seed file");
    }
    cmd_with_home(&home)
        .assert()
        .code(1)
        .stderr(predicate::str::contains("✗"))
        .stderr(predicate::str::contains(reason))
        .stdout(predicate::str::contains(": invalid"));
}

#[test]
fn run_on_a_fresh_home_bootstraps_instead_of_read_erroring() {
    // ADR-0020 §3: the run (and ONLY the run) seeds `~/.config/afkd/afkd.conf` BEFORE
    // loading, so a no-`[PATH]` bare `afkd` on a never-run home no longer read-errors the
    // way `validate`/`doctor` still do (they are read-only and do not bootstrap — see
    // the `*_with_missing_config_reports_read_error` tests). It bootstraps the default
    // and proceeds toward the run; the seeding is asserted on disk in
    // `run_bootstraps_a_fresh_home_seeding_config_and_bundled_skill`. Here we prove the
    // negative: the "could not read main configuration file" fault that the pre-bootstrap
    // slice produced does NOT occur. Output is nulled; we kill after the seed appears.
    let home = empty_home();
    let _daemon = Daemon::new(
        StdCommand::new(bin_path())
            .current_dir(home.path())
            .env("HOME", home.path())
            .env_remove("AFKD_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_STATE_HOME")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn afkd"),
    );

    // Give the bootstrap time to seed the default config (top of the run).
    let conf = config_dir_in(home.path()).join("afkd.conf");
    let mut seeded = false;
    for _ in 0..50 {
        if conf.is_file() {
            seeded = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        seeded,
        "run bootstrapped the default config rather than read-erroring on a fresh home"
    );
}

#[test]
fn run_with_a_typoed_property_suggests_a_correction() {
    // Strictness for the core blocks (here, `service`) lives in the grammar; vendor
    // agent/trigger keys are checked by their provider at wiring instead.
    cmd_with_home(&home_with_config(
        r#"service s { trigger interval { } work_dr "/x" }"#,
    ))
    .assert()
    .code(1)
    .stderr(predicate::str::contains(
        "Unknown property `work_dr` in service block",
    ))
    .stderr(predicate::str::contains("Did you mean `work_dir`?"))
    .stdout(predicate::str::contains(": invalid"));
}

#[test]
fn a_run_config_fault_has_no_blanket_fix_boilerplate() {
    cmd_with_home(&home_with_config("workflow w {\n  run_cmd \"true\"\n"))
        .assert()
        .code(1)
        .stderr(predicate::str::contains("Unclosed block"))
        .stderr(predicate::str::contains("Check that the configuration file exists.").not())
        .stderr(predicate::str::contains("Verify the file is valid configuration.").not());
}

#[test]
fn run_with_unclosed_block_is_reported() {
    assert_run_fault(
        &[("afkd.conf", "workflow w {\n  run_cmd \"true\"\n")],
        "Unclosed block",
    );
}

#[test]
fn run_with_unexpected_brace_is_reported() {
    assert_run_fault(&[("afkd.conf", "workflow w { }\n}\n")], "Unexpected }");
}

#[test]
fn run_with_unknown_definition_kind_is_reported() {
    assert_run_fault(
        &[("afkd.conf", "gadget thing { }\n")],
        "Unknown definition kind",
    );
}

#[test]
fn run_with_service_without_trigger_is_reported() {
    assert_run_fault(
        &[("afkd.conf", r#"service s { run { run_cmd "true" } }"#)],
        "has no trigger",
    );
}

#[test]
fn run_with_unknown_trigger_kind_is_reported() {
    // Unknown trigger kind is a WIRE-time fault (`build_services`), caught inside
    // `build_first` on the headless run path. `run_mode` validates + constructs the whole
    // config UP FRONT, so this fault is caught BEFORE the supervisor starts — a straight
    // spawn-and-capture — and renders the SAME aligned card `validate` produces (defect 2
    // fixed): the `✗` finding on stderr, the verdict on stdout, exit 1.
    let home = home_with_config(r#"service s { trigger bogus { } run { run_cmd "true" } }"#);
    let assert = cmd_with_home(&home).assert().code(1);
    let out = assert.get_output();
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stderr.contains("✗"),
        "the card finding is on stderr: {stderr}"
    );
    assert!(
        stderr.contains("Unknown trigger kind"),
        "the finding names the fault: {stderr}"
    );
    assert!(
        stdout.contains(": invalid — 1 error"),
        "the invalid verdict is on stdout: {stdout}"
    );
}

#[test]
fn run_and_validate_render_the_identical_card_for_a_vendor_fault() {
    // A bad vendor (trello) setting is a WIRE-time fault that used to escape
    // `load` and only surface in `build_first`, AFTER raw mode. Now `run_mode` validates
    // + constructs up front, so a headless `afkd` run and `afkd validate` render
    // byte-for-byte the SAME aligned card — stdout, stderr, and exit code all equal.
    let home = home_with_config(r#"service s { trigger trello { } run { run_cmd "true" } }"#);
    let run = cmd_with_home(&home).assert().code(1);
    let validate = cmd_with_home(&home).arg("validate").assert().code(1);
    let r = run.get_output();
    let v = validate.get_output();
    assert_eq!(r.stdout, v.stdout, "run and `validate` stdout must match");
    assert_eq!(r.stderr, v.stderr, "run and `validate` stderr must match");
    let stderr = String::from_utf8_lossy(&r.stderr);
    assert!(
        stderr.contains("Invalid trello setting"),
        "the vendor fault is on the card: {stderr}"
    );
}

#[test]
fn run_and_doctor_report_all_findings_source_ordered() {
    // A config with TWO faults renders BOTH, in source order (line 1 before line 2),
    // through both a headless run and `doctor` — not just the first error the old
    // single-`Err` banner showed. The `— 2 errors` verdict confirms the accumulating pass
    // is used. The run arm passes no subcommand, so it is the plain implicit-run headless
    // path (ADR-0029).
    let home = home_with_config(
        "service a { trigger bogus { } run { run_cmd \"true\" } }\n\
         service b { trigger alsobad { } run { run_cmd \"true\" } }\n",
    );
    for mode in ["", "doctor"] {
        let mut cmd = cmd_with_home(&home);
        if !mode.is_empty() {
            cmd.arg(mode);
        }
        let assert = cmd.assert().code(1);
        let out = assert.get_output();
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let first = stderr
            .find("bogus")
            .unwrap_or_else(|| panic!("first finding missing in `{mode}`: {stderr}"));
        let second = stderr
            .find("alsobad")
            .unwrap_or_else(|| panic!("second finding missing in `{mode}`: {stderr}"));
        assert!(
            first < second,
            "findings must be source-ordered in `{mode}`: {stderr}"
        );
        assert!(
            stdout.contains("— 2 errors"),
            "`{mode}` verdict names both errors: {stdout}"
        );
    }
}

#[test]
fn run_with_unknown_step_is_reported() {
    assert_run_fault(
        &[("afkd.conf", "workflow w { flibbertigibbet }")],
        "Unknown step",
    );
}

#[test]
fn run_with_duplicate_top_level_name_is_reported() {
    assert_run_fault(
        &[("afkd.conf", "workflow dup { }\nworkflow dup { }\n")],
        "defined twice",
    );
}

#[test]
fn run_with_missing_include_is_reported() {
    assert_run_fault(
        &[("afkd.conf", "include \"does-not-exist.conf\"")],
        "Included file not found",
    );
}

#[test]
fn run_with_include_cycle_is_reported() {
    assert_run_fault(
        &[
            ("afkd.conf", "include \"b.conf\""),
            ("b.conf", "include \"afkd.conf\""),
        ],
        "Include cycle",
    );
}

// --- ADR-0020 §2 / ADR-0075: the default config is ~/.config/afkd/afkd.conf ---

#[test]
fn no_path_validate_resolves_the_home_default_config() {
    // The load-bearing ADR-0020 §2 behaviour: with no `[PATH]`, `validate` resolves
    // `$HOME/.config/afkd/afkd.conf` — NOT a CWD-relative file. We seed the config under
    // a controlled home and run from an UNRELATED CWD, so a pass proves the default
    // came from `$HOME`, not the working directory. The confirmation echoes the full
    // resolved home path (and a stray CWD `afkd.conf` would be ignored).
    let home = home_with_config(r#"service s { trigger interval { } run { } }"#);
    let elsewhere = empty_dir(); // a different CWD with no config of its own
    Command::cargo_bin("afkd")
        .expect("binary builds")
        .current_dir(elsewhere.path())
        .env("HOME", home.path())
        .env_remove("AFKD_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME")
        .arg("validate")
        .assert()
        .code(0)
        .stdout(predicate::str::contains(default_conf_in(&home)))
        .stdout(predicate::str::contains("valid"));
}

#[test]
fn no_path_command_with_home_unset_fails_exit_1_naming_home() {
    // ADR-0020 §2/§7, ADR-0075: with NO anchor set at all (`cmd_in` removes `$AFKD_HOME`
    // and the three `$XDG_*_HOME`, and we remove `$HOME`) the default cannot be formed.
    // The structured `HomeUnset` fault flows through the same config banner the other
    // faults use ⇒ exit 1, with a message naming the vars so the operator knows what to
    // set — and naming the directory it failed to resolve. (We also clear the
    // CWD so there is no relative `afkd.conf` to mask the point — the default no
    // longer falls back to a relative path.)
    // Kept alongside `no_args_with_no_home_anchor_fails_home_unset`, which reaches the
    // same banner: this drives `validate`, which does NOT bootstrap, with `$HOME`
    // removed too — a second code path into the one banner, not a copy of the first.
    cmd_in(&empty_dir())
        .env_remove("HOME")
        .arg("validate")
        .assert()
        .code(1)
        .stderr(predicate::str::contains("Could not load configuration:"))
        .stderr(predicate::str::contains(
            "$AFKD_HOME (afkd's own directory)",
        ))
        .stderr(predicate::str::contains("$XDG_CONFIG_HOME"))
        .stderr(predicate::str::contains("$HOME"))
        .stderr(predicate::str::contains(
            "afkd's config directory (~/.config/afkd)",
        ));
}

#[test]
fn validate_with_explicit_path_still_works_with_home_unset() {
    // `validate` does NOT bootstrap (read-only diagnostic), so an explicit `[PATH]`
    // needs no anchor: with every anchor removed the file is
    // read + validated verbatim (exit 0). This is `validate`'s read path — distinct
    // from `run`, which ALWAYS bootstraps and so requires a home even with an explicit
    // path (see `run_with_explicit_path_and_no_home_anchor_fails_exit_1`).
    let dir = dir_with(&[(
        "other.conf",
        r#"service s { trigger interval { } run { } }"#,
    )]);
    let explicit = dir.path().join("other.conf");
    let explicit_str = explicit.display().to_string();
    assert_eq!(explicit, PathBuf::from(&explicit_str)); // path round-trips as given
    Command::cargo_bin("afkd")
        .expect("binary builds")
        .current_dir(dir.path())
        .env_remove("HOME")
        .env_remove("AFKD_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME")
        .arg("validate")
        .arg(&explicit_str)
        .assert()
        .code(0)
        .stdout(predicate::str::contains("other.conf: valid"));
}

#[test]
fn run_with_explicit_path_and_no_home_anchor_fails_exit_1() {
    // ADR-0020 §9: `afkd` ALWAYS bootstraps the resolved home BEFORE loading, even with
    // an explicit `[PATH]` (the positional overrides only WHICH file is loaded, not
    // whether a config directory is seeded). So with NO anchor set at all, the
    // bootstrap's `HomeUnset` aborts the run at exit 1 — naming the vars — BEFORE the
    // explicit file is ever loaded.
    let dir = dir_with(&[("other.conf", r#"service s { trigger interval { } }"#)]);
    let explicit = dir.path().join("other.conf").display().to_string();
    Command::cargo_bin("afkd")
        .expect("binary builds")
        .current_dir(dir.path())
        .env_remove("HOME")
        .env_remove("AFKD_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME")
        .arg(&explicit)
        .assert()
        .code(1)
        .stderr(predicate::str::contains("Could not load configuration:"))
        .stderr(predicate::str::contains(
            "$AFKD_HOME (afkd's own directory)",
        ))
        .stderr(predicate::str::contains("$XDG_CONFIG_HOME"))
        .stderr(predicate::str::contains("$HOME"))
        .stderr(predicate::str::contains(
            "afkd's config directory (~/.config/afkd)",
        ));
}

#[test]
fn run_with_explicit_path_and_afkd_home_bootstraps_then_loads() {
    // ADR-0075: the `$HOME`-less escape hatch. With `$HOME` removed but
    // `$AFKD_HOME` set, `afkd` bootstraps THAT directory, then loads the explicit `[PATH]`.
    // The named file is service-less, so the run short-circuits to the no-service refusal
    // (exit 1) AFTER a successful bootstrap — proving both the seed and the load ran.
    let afkd_home = TempDir::new().expect("tempdir");
    let cfg = dir_with(&[("other.conf", r#"workflow w { run_cmd "true" }"#)]);
    let explicit = cfg.path().join("other.conf").display().to_string();
    Command::cargo_bin("afkd")
        .expect("binary builds")
        .current_dir(cfg.path())
        .env("AFKD_HOME", afkd_home.path())
        .env_remove("HOME")
        .arg(&explicit)
        .assert()
        .code(1)
        .stderr(predicate::str::contains(
            "No runnable service is configured.",
        ));
    // The bootstrap seeded the `$AFKD_HOME` directory (config template present), flat.
    assert!(
        afkd_home.path().join("afkd.conf").is_file(),
        "run seeded the $AFKD_HOME directory before loading the explicit path"
    );
}

#[test]
fn no_path_validate_resolves_the_afkd_home_default_config() {
    // ADR-0075: with `$HOME` removed and `$AFKD_HOME` set, the no-`[PATH]` default
    // resolves `$AFKD_HOME/afkd.conf` — used verbatim, so the override anchors the
    // default with no leaf at all. Seed the config flat under the override directory and
    // run from an UNRELATED CWD, proving the default came from `$AFKD_HOME`, not the
    // working directory.
    let home = afkd_home_with_config(r#"service s { trigger interval { } run { } }"#);
    let elsewhere = empty_dir();
    cmd_with_afkd_home(&home)
        .current_dir(elsewhere.path())
        .arg("validate")
        .assert()
        .code(0)
        .stdout(predicate::str::contains(flat_conf_in(&home)))
        .stdout(predicate::str::contains("valid"));
}

#[test]
fn afkd_home_overrides_home_when_both_set() {
    // ADR-0075: when BOTH vars are set, `$AFKD_HOME` wins outright. Seed a VALID default
    // **flat** under the override directory and an INVALID one under `$HOME`'s config dir;
    // a clean validate of the override's path (exit 0, echoing the override's `afkd.conf`)
    // proves `$HOME` was ignored — had `$HOME` won, the invalid config would have exit-1'd.
    let override_home = afkd_home_with_config(r#"service s { trigger interval { } run { } }"#);
    let home = home_with_config(r#"service s { trigger bogus { } }"#);
    Command::cargo_bin("afkd")
        .expect("binary builds")
        .current_dir(home.path())
        .env("AFKD_HOME", override_home.path())
        .env("HOME", home.path())
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME")
        .arg("validate")
        .assert()
        .code(0)
        .stdout(predicate::str::contains(flat_conf_in(&override_home)))
        .stdout(predicate::str::contains("valid"));
}

// --- The bundled `trello` skill reader (`list_comments.py` behavior) ---------
//
// Direct behavior tests for the reader half of the `trello` skill. The guard
// paths run with no network; the fetch paths drive the script against a loopback
// stub via the `TRELLO_API_BASE` testing seam (the shell analogue of
// `TrelloClient::with_base`), mirroring the stub pattern in
// `crates/trello/src/client.rs`. The script is invoked through `python3`
// explicitly (not by exec bit); it parses the actions array with the stdlib
// `json` module (no jq), so these tests run unconditionally, and `env_clear()`
// keeps the developer's real creds out of the test.

/// The repo's bundled `list_comments.py`, relative to this crate's manifest:
/// `<root>/../../skills/trello/list_comments.py`.
fn list_comments_script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("skills")
        .join("trello")
        .join("list_comments.py")
}

/// Bind a loopback port and serve `body` as a single HTTP/1.1 `200 OK` reply to
/// the first connection, returning the bound `http://127.0.0.1:<port>` base. The
/// server thread is detached; the test reads its effect through the script's
/// stdout.
fn serve_once(body: &'static str) -> String {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        // Drain the request head so curl's write completes before we reply.
        let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).expect("read header");
            if line.trim_end().is_empty() {
                break;
            }
        }
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(reply.as_bytes()).expect("write reply");
        stream.flush().ok();
    });
    format!("http://127.0.0.1:{port}")
}

#[test]
fn list_comments_errors_without_credentials() {
    // No creds in the environment ⇒ a non-zero exit and a stderr message, before
    // any network. Run with a cleared env so the developer's real creds
    // never leak in.
    let out = StdCommand::new("python3")
        .arg(list_comments_script())
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TRELLO_CARD_ID", "card123")
        .output()
        .expect("run list_comments.py");
    assert!(!out.status.success(), "missing creds is a failure");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("TRELLO_API_KEY") && stderr.contains("TRELLO_TOKEN"),
        "stderr names the missing credentials: {stderr:?}"
    );
}

#[test]
fn list_comments_errors_without_a_card_id() {
    // Creds present but no card id (no TRELLO_CARD_ID, no scratch dir) ⇒ a
    // non-zero exit with a stderr message.
    let out = StdCommand::new("python3")
        .arg(list_comments_script())
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TRELLO_API_KEY", "k")
        .env("TRELLO_TOKEN", "t")
        .output()
        .expect("run list_comments.py");
    assert!(!out.status.success(), "missing card id is a failure");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("no card id"),
        "stderr explains the missing card id: {stderr:?}"
    );
}

#[test]
fn list_comments_renders_author_time_and_text() {
    // Happy path through the base seam: the stub serves two comment actions — one
    // with a `memberCreator.fullName`, one with only an `idMemberCreator` — and
    // the reader prints each comment's author (full name where present, id where
    // not), `date`, and text (decisions 2 & 3).
    let body = r#"[
      {"idMemberCreator":"u1","memberCreator":{"fullName":"Ada Lovelace","username":"ada"},"date":"2026-06-26T04:29:11.000Z","data":{"text":"first comment"}},
      {"idMemberCreator":"u2","date":"2026-06-26T05:00:00.000Z","data":{"text":"second comment"}}
    ]"#;
    let (base, captured) = serve_once_capturing("200 OK", body);
    let out = StdCommand::new("python3")
        .arg(list_comments_script())
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TRELLO_API_KEY", "k")
        .env("TRELLO_TOKEN", "secrettoken")
        .env("TRELLO_CARD_ID", "card123")
        .env("TRELLO_API_BASE", base)
        .output()
        .expect("run list_comments.py");
    assert!(
        out.status.success(),
        "the fetch succeeded: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let request = captured.lock().unwrap().clone();
    assert!(
        request.contains("/1/cards/card123/actions"),
        "the request hits the card's actions endpoint: {request:?}"
    );
    assert!(
        request.contains("filter=commentCard"),
        "the request filters to comment actions: {request:?}"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Ada Lovelace"),
        "full-name author: {stdout:?}"
    );
    assert!(
        stdout.contains("u2"),
        "id-only author floors to the id: {stdout:?}"
    );
    assert!(
        stdout.contains("2026-06-26T04:29:11.000Z"),
        "comment time: {stdout:?}"
    );
    assert!(stdout.contains("first comment"), "comment text: {stdout:?}");
    assert!(
        stdout.contains("second comment"),
        "second comment text: {stdout:?}"
    );
    assert!(
        !stdout.contains("secrettoken"),
        "the token never appears in stdout: {stdout:?}"
    );
}

#[test]
fn list_comments_limit_maps_to_the_api_limit() {
    // `--limit N` is a per-call flag (not an env var) that rides through to
    // the API `limit=` query, so Trello caps the list server-side rather than the
    // reader dropping comments after the fact.
    let (base, captured) = serve_once_capturing("200 OK", "[]");
    let out = StdCommand::new("python3")
        .arg(list_comments_script())
        .arg("--limit")
        .arg("3")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TRELLO_API_KEY", "k")
        .env("TRELLO_TOKEN", "t")
        .env("TRELLO_CARD_ID", "card123")
        .env("TRELLO_API_BASE", base)
        .output()
        .expect("run list_comments.py");
    assert!(
        out.status.success(),
        "the fetch succeeded: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let request = captured.lock().unwrap().clone();
    assert!(
        request.contains("limit=3"),
        "the --limit flag maps to the API limit query: {request:?}"
    );
}

#[test]
fn list_comments_reports_an_empty_card_as_success() {
    // A card with zero comments is success, not an error: a single
    // `no comments on card …` line and exit 0 (decision 4).
    let base = serve_once("[]");
    let out = StdCommand::new("python3")
        .arg(list_comments_script())
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TRELLO_API_KEY", "k")
        .env("TRELLO_TOKEN", "t")
        .env("TRELLO_CARD_ID", "card123")
        .env("TRELLO_API_BASE", base)
        .output()
        .expect("run list_comments.py");
    assert!(out.status.success(), "an empty card is success");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("no comments on card card123"),
        "the empty-card line: {stdout:?}"
    );
}

#[test]
fn list_comments_surfaces_an_http_failure() {
    // A non-2xx reply (e.g. an auth failure) ⇒ the reader exits non-zero and
    // prints a stderr failure line (fail-loud, no blind retry).
    let (base, _captured) = serve_once_capturing("401 Unauthorized", r#"{"message":"invalid"}"#);
    let out = StdCommand::new("python3")
        .arg(list_comments_script())
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TRELLO_API_KEY", "k")
        .env("TRELLO_TOKEN", "t")
        .env("TRELLO_CARD_ID", "card123")
        .env("TRELLO_API_BASE", base)
        .output()
        .expect("run list_comments.py");
    assert!(!out.status.success(), "a non-2xx reply is a failure");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("failed to read comments"),
        "stderr carries a failure line: {stderr:?}"
    );
}

// --- The bundled `trello` skill poster (`post_comment.py` behavior) ----------
//
// Direct behavior tests for the post half of the `trello` skill. The guard paths
// run with no network; the happy path drives the script against a loopback stub
// via the `TRELLO_API_BASE` testing seam (new on the poster, mirroring the seam
// on the reader). The script is invoked through `python3` explicitly; no live
// Trello call is ever made, and `env_clear()` keeps the developer's real creds
// out of the test.

/// The repo's bundled `post_comment.py`, relative to this crate's manifest:
/// `<root>/../../skills/trello/post_comment.py`.
fn post_comment_script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("skills")
        .join("trello")
        .join("post_comment.py")
}

#[test]
fn post_comment_errors_without_a_message() {
    // No argument ⇒ a non-zero exit with the dedicated code 2 and a usage line,
    // before any network.
    let out = StdCommand::new("python3")
        .arg(post_comment_script())
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TRELLO_API_KEY", "k")
        .env("TRELLO_TOKEN", "t")
        .env("TRELLO_CARD_ID", "card123")
        .output()
        .expect("run post_comment.py");
    assert_eq!(out.status.code(), Some(2), "missing message exits 2");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("a comment message is required"),
        "stderr carries a usage line: {stderr:?}"
    );
}

#[test]
fn post_comment_refuses_the_placeholder() {
    // The SKILL.md fill-me-in placeholder ⇒ exit 2 with a refusal line, and
    // NOTHING reaches the stub (posts nothing). The stub is armed but must
    // record no request.
    let (base, captured) = serve_once_capturing("200 OK", r#"{"id":"x"}"#);
    let out = StdCommand::new("python3")
        .arg(post_comment_script())
        .arg("<REPLACE WITH YOUR COMMENT>")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TRELLO_API_KEY", "k")
        .env("TRELLO_TOKEN", "t")
        .env("TRELLO_CARD_ID", "card123")
        .env("TRELLO_API_BASE", base)
        .output()
        .expect("run post_comment.py");
    assert_eq!(out.status.code(), Some(2), "the placeholder exits 2");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("refusing to post the placeholder"),
        "stderr carries the refusal line: {stderr:?}"
    );
    assert!(
        captured.lock().unwrap().is_empty(),
        "no request reaches the stub: {:?}",
        captured.lock().unwrap()
    );
}

#[test]
fn post_comment_errors_without_credentials() {
    // A message is present but neither credential is set ⇒ exit 1 with a stderr
    // line naming both missing vars, before any network.
    let out = StdCommand::new("python3")
        .arg(post_comment_script())
        .arg("done")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TRELLO_CARD_ID", "card123")
        .output()
        .expect("run post_comment.py");
    assert_eq!(out.status.code(), Some(1), "missing creds exits 1");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("TRELLO_API_KEY") && stderr.contains("TRELLO_TOKEN"),
        "stderr names the missing credentials: {stderr:?}"
    );
}

#[test]
fn post_comment_errors_without_a_card_id() {
    // Creds present but no card id (no TRELLO_CARD_ID, no scratch dir) ⇒ a
    // non-zero exit with a stderr message.
    let out = StdCommand::new("python3")
        .arg(post_comment_script())
        .arg("done")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TRELLO_API_KEY", "k")
        .env("TRELLO_TOKEN", "t")
        .output()
        .expect("run post_comment.py");
    assert_eq!(out.status.code(), Some(1), "missing card id exits 1");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("no card id"),
        "stderr explains the missing card id: {stderr:?}"
    );
}

#[test]
fn post_comment_posts_text_to_the_card() {
    let (base, captured) = serve_once_capturing("200 OK", r#"{"id":"comment1"}"#);
    let out = StdCommand::new("python3")
        .arg(post_comment_script())
        .arg("plan finished")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TRELLO_API_KEY", "k")
        .env("TRELLO_TOKEN", "secrettoken")
        .env("TRELLO_CARD_ID", "card123")
        .env("TRELLO_API_BASE", base)
        .output()
        .expect("run post_comment.py");
    assert!(
        out.status.success(),
        "the post succeeded: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let request = captured.lock().unwrap().clone();
    assert!(
        request.contains("/1/cards/card123/actions/comments"),
        "the request hits the card's comment endpoint: {request:?}"
    );
    assert!(
        request.contains("text=plan+finished") || request.contains("text=plan%20finished"),
        "the comment text is posted verbatim, url-encoded: {request:?}"
    );
    assert!(
        !request.contains("%5Bafkd-note%5D"),
        "no afkd marker is prepended: {request:?}"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("posted a comment to card card123"),
        "the confirmation line: {stdout:?}"
    );
    assert!(
        !stdout.contains("secrettoken"),
        "the token never appears in stdout: {stdout:?}"
    );
}

#[test]
fn post_comment_posts_the_text_without_a_marker() {
    // The poster tags nothing. A comment is recognized as afkd's own by the
    // posting member id (crates/trello/src/trigger.rs::is_afkd), which holds
    // however the comment reached the board — including around this helper — so
    // the text-prefix marker it used to prepend is gone from the write side.
    let (base, captured) = serve_once_capturing("200 OK", r#"{"id":"comment1"}"#);
    let out = StdCommand::new("python3")
        .arg(post_comment_script())
        .arg("use approach B")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TRELLO_API_KEY", "k")
        .env("TRELLO_TOKEN", "t")
        .env("TRELLO_CARD_ID", "card123")
        .env("TRELLO_API_BASE", base)
        .output()
        .expect("run post_comment.py");
    assert!(
        out.status.success(),
        "the post succeeded: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let request = captured.lock().unwrap().clone();
    assert!(
        !request.contains("afkd-note") && !request.contains("%5Bafkd-note%5D"),
        "no marker, encoded or literal, rides on the comment: {request:?}"
    );
    assert!(
        request.contains("text=use+approach+B") || request.contains("text=use%20approach%20B"),
        "the message is the whole text: {request:?}"
    );
}

#[test]
fn post_comment_surfaces_an_http_failure() {
    // A non-2xx reply ⇒ the script exits non-zero and prints a stderr failure
    // line (fail-loud, no blind retry).
    let (base, _captured) = serve_once_capturing("403 Forbidden", r#"{"message":"denied"}"#);
    let out = StdCommand::new("python3")
        .arg(post_comment_script())
        .arg("blocked")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TRELLO_API_KEY", "k")
        .env("TRELLO_TOKEN", "t")
        .env("TRELLO_CARD_ID", "card123")
        .env("TRELLO_API_BASE", base)
        .output()
        .expect("run post_comment.py");
    assert!(!out.status.success(), "a non-2xx reply is a failure");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("failed to post the comment"),
        "stderr carries a failure line: {stderr:?}"
    );
}

// --- The bundled `gitea` skill helpers (helper behavior) ---------------------
//
// Direct behavior tests for the `gitea` skill's `list_comments.py`,
// `post_comment.py`, and `open_pr.py`. The guard paths run with no network; the
// fetch/post paths drive each script against a loopback stub through the existing
// `GITEA_BASE_URL` seam — Gitea already routes all API traffic through it (the
// gitea trigger tests point it at a loopback host), so the ports need no separate
// test-only base override. The scripts are invoked through `python3` explicitly
// (not by exec bit); they parse JSON with the stdlib `json` module (no jq), so
// these tests run unconditionally, and `env_clear()` keeps the developer's real
// creds out of the test. `open_pr.py`'s push shells out to `git` against a token
// URL with no loopback git remote, so only its no-network guard paths are covered
// here (the push/create path is left to porting fidelity + review).

/// The repo's bundled gitea helper named `script`, relative to this crate's
/// manifest: `<root>/../../skills/gitea/<script>`.
fn gitea_script(script: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("skills")
        .join("gitea")
        .join(script)
}

#[test]
fn gitea_list_comments_errors_without_credentials() {
    // No creds in the environment ⇒ a non-zero exit and a stderr message naming
    // the missing vars, before any network. Run with a cleared env so the
    // developer's real creds never leak in.
    let out = StdCommand::new("python3")
        .arg(gitea_script("list_comments.py"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GITEA_ISSUE_NUMBER", "7")
        .output()
        .expect("run list_comments.py");
    assert!(!out.status.success(), "missing creds is a failure");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("GITEA_TOKEN")
            && stderr.contains("GITEA_BASE_URL")
            && stderr.contains("GITEA_REPO"),
        "stderr names the missing credentials: {stderr:?}"
    );
}

#[test]
fn gitea_list_comments_errors_without_a_number() {
    // Creds present but no issue/PR number (no GITEA_*_NUMBER, no scratch dir) ⇒ a
    // non-zero exit with a stderr message.
    let out = StdCommand::new("python3")
        .arg(gitea_script("list_comments.py"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GITEA_TOKEN", "t")
        .env("GITEA_BASE_URL", "http://127.0.0.1:1")
        .env("GITEA_REPO", "acme/widgets")
        .output()
        .expect("run list_comments.py");
    assert!(!out.status.success(), "missing number is a failure");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("no issue/PR number"),
        "stderr explains the missing number: {stderr:?}"
    );
}

#[test]
fn gitea_list_comments_renders_author_time_and_body() {
    // Happy path through the base seam: the stub serves two comments — one with a
    // `user.login`, one without — and the reader prints each comment's author
    // (login where present, `unknown` where not), `updated_at`, and body. The
    // captured request proves it hit the issue's comments endpoint, and the token
    // never lands in stdout (trello/telegram parity).
    let body = r#"[
      {"user":{"login":"ada"},"updated_at":"2026-06-26T04:29:11Z","body":"first comment"},
      {"updated_at":"2026-06-26T05:00:00Z","body":"second comment"}
    ]"#;
    let (base, captured) = serve_once_capturing("200 OK", body);
    let out = StdCommand::new("python3")
        .arg(gitea_script("list_comments.py"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GITEA_TOKEN", "secrettoken")
        .env("GITEA_BASE_URL", base)
        .env("GITEA_REPO", "acme/widgets")
        .env("GITEA_ISSUE_NUMBER", "7")
        .output()
        .expect("run list_comments.py");
    assert!(
        out.status.success(),
        "the fetch succeeded: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let request = captured.lock().unwrap().clone();
    assert!(
        request.contains("/api/v1/repos/acme/widgets/issues/7/comments"),
        "the request hits the issue's comments endpoint: {request:?}"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("ada"), "login author: {stdout:?}");
    assert!(
        stdout.contains("unknown"),
        "a missing user floors to `unknown`: {stdout:?}"
    );
    assert!(
        stdout.contains("2026-06-26T04:29:11Z"),
        "comment time: {stdout:?}"
    );
    assert!(stdout.contains("first comment"), "comment body: {stdout:?}");
    assert!(
        stdout.contains("second comment"),
        "second comment body: {stdout:?}"
    );
    assert!(
        !stdout.contains("secrettoken"),
        "the token never appears in stdout: {stdout:?}"
    );
}

#[test]
fn gitea_list_comments_reports_an_empty_issue_as_success() {
    // An issue/PR with zero comments is success, not an error: a single
    // `no comments on <repo>#<number>` line and exit 0.
    let base = serve_once("[]");
    let out = StdCommand::new("python3")
        .arg(gitea_script("list_comments.py"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GITEA_TOKEN", "t")
        .env("GITEA_BASE_URL", base)
        .env("GITEA_REPO", "acme/widgets")
        .env("GITEA_ISSUE_NUMBER", "7")
        .output()
        .expect("run list_comments.py");
    assert!(out.status.success(), "an empty issue is success");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("no comments on acme/widgets#7"),
        "the empty-issue line: {stdout:?}"
    );
}

#[test]
fn gitea_list_comments_surfaces_an_http_failure() {
    // A non-2xx reply (e.g. an auth failure) ⇒ the reader exits non-zero and
    // prints a stderr failure line (fail-loud, no blind retry).
    let (base, _captured) = serve_once_capturing("403 Forbidden", r#"{"message":"denied"}"#);
    let out = StdCommand::new("python3")
        .arg(gitea_script("list_comments.py"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GITEA_TOKEN", "t")
        .env("GITEA_BASE_URL", base)
        .env("GITEA_REPO", "acme/widgets")
        .env("GITEA_ISSUE_NUMBER", "7")
        .output()
        .expect("run list_comments.py");
    assert!(!out.status.success(), "a non-2xx reply is a failure");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("failed to read comments"),
        "stderr carries a failure line: {stderr:?}"
    );
}

#[test]
fn gitea_post_comment_errors_without_a_message() {
    // No argument ⇒ a non-zero exit with the dedicated code 2 and a usage line,
    // before any network.
    let out = StdCommand::new("python3")
        .arg(gitea_script("post_comment.py"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GITEA_TOKEN", "t")
        .env("GITEA_BASE_URL", "http://127.0.0.1:1")
        .env("GITEA_REPO", "acme/widgets")
        .env("GITEA_ISSUE_NUMBER", "7")
        .output()
        .expect("run post_comment.py");
    assert_eq!(out.status.code(), Some(2), "missing message exits 2");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("a comment message is required"),
        "stderr carries a usage line: {stderr:?}"
    );
}

#[test]
fn gitea_post_comment_refuses_the_placeholder() {
    // The SKILL.md fill-me-in placeholder ⇒ exit 2 with a refusal line, and
    // NOTHING reaches the stub (posts nothing). The stub is armed but must
    // record no request.
    let (base, captured) = serve_once_capturing("200 OK", r#"{"id":1}"#);
    let out = StdCommand::new("python3")
        .arg(gitea_script("post_comment.py"))
        .arg("<REPLACE WITH YOUR COMMENT>")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GITEA_TOKEN", "t")
        .env("GITEA_BASE_URL", base)
        .env("GITEA_REPO", "acme/widgets")
        .env("GITEA_ISSUE_NUMBER", "7")
        .output()
        .expect("run post_comment.py");
    assert_eq!(out.status.code(), Some(2), "the placeholder exits 2");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("refusing to post the placeholder"),
        "stderr carries the refusal line: {stderr:?}"
    );
    assert!(
        captured.lock().unwrap().is_empty(),
        "no request reaches the stub: {:?}",
        captured.lock().unwrap()
    );
}

#[test]
fn gitea_post_comment_errors_without_credentials() {
    // A message is present but no creds are set ⇒ exit 1 with a stderr line naming
    // the missing vars, before any network.
    let out = StdCommand::new("python3")
        .arg(gitea_script("post_comment.py"))
        .arg("done")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GITEA_ISSUE_NUMBER", "7")
        .output()
        .expect("run post_comment.py");
    assert_eq!(out.status.code(), Some(1), "missing creds exits 1");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("GITEA_TOKEN")
            && stderr.contains("GITEA_BASE_URL")
            && stderr.contains("GITEA_REPO"),
        "stderr names the missing credentials: {stderr:?}"
    );
}

#[test]
fn gitea_post_comment_posts_body_to_the_issue() {
    // Happy path through the base seam: the script POSTs to the issue's
    // comments endpoint with a JSON `{"body":…}` payload, exits 0 with its
    // confirmation line, and never leaks the token to stdout.
    let (base, captured) = serve_once_capturing("201 Created", r#"{"id":1}"#);
    let out = StdCommand::new("python3")
        .arg(gitea_script("post_comment.py"))
        .arg("plan finished")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GITEA_TOKEN", "secrettoken")
        .env("GITEA_BASE_URL", base)
        .env("GITEA_REPO", "acme/widgets")
        .env("GITEA_ISSUE_NUMBER", "7")
        .output()
        .expect("run post_comment.py");
    assert!(
        out.status.success(),
        "the post succeeded: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let request = captured.lock().unwrap().clone();
    assert!(
        request.contains("/api/v1/repos/acme/widgets/issues/7/comments"),
        "the request hits the issue's comments endpoint: {request:?}"
    );
    assert!(
        request.contains(r#""body""#) && request.contains("plan finished"),
        "the comment rides a JSON body payload: {request:?}"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("posted a comment to acme/widgets#7"),
        "the confirmation line: {stdout:?}"
    );
    assert!(
        !stdout.contains("secrettoken"),
        "the token never appears in stdout: {stdout:?}"
    );
}

#[test]
fn gitea_post_comment_surfaces_an_http_failure() {
    // A non-2xx reply ⇒ the script exits non-zero and prints a stderr failure
    // line (fail-loud, no blind retry).
    let (base, _captured) = serve_once_capturing("403 Forbidden", r#"{"message":"denied"}"#);
    let out = StdCommand::new("python3")
        .arg(gitea_script("post_comment.py"))
        .arg("blocked")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GITEA_TOKEN", "t")
        .env("GITEA_BASE_URL", base)
        .env("GITEA_REPO", "acme/widgets")
        .env("GITEA_ISSUE_NUMBER", "7")
        .output()
        .expect("run post_comment.py");
    assert!(!out.status.success(), "a non-2xx reply is a failure");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("failed to post the comment"),
        "stderr carries a failure line: {stderr:?}"
    );
}

#[test]
fn gitea_open_pr_errors_without_a_title() {
    // No argument ⇒ a non-zero exit with the dedicated code 2 and a usage line,
    // before any network or push.
    let out = StdCommand::new("python3")
        .arg(gitea_script("open_pr.py"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GITEA_TOKEN", "t")
        .env("GITEA_BASE_URL", "http://127.0.0.1:1")
        .env("GITEA_REPO", "acme/widgets")
        .output()
        .expect("run open_pr.py");
    assert_eq!(out.status.code(), Some(2), "missing title exits 2");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("a PR title is required"),
        "stderr carries a usage line: {stderr:?}"
    );
}

#[test]
fn gitea_open_pr_errors_without_credentials() {
    // A title is present but no creds are set ⇒ exit 1 with a stderr line naming
    // the missing vars, before any push.
    let out = StdCommand::new("python3")
        .arg(gitea_script("open_pr.py"))
        .arg("Fix the widget")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .output()
        .expect("run open_pr.py");
    assert_eq!(out.status.code(), Some(1), "missing creds exits 1");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("GITEA_TOKEN")
            && stderr.contains("GITEA_BASE_URL")
            && stderr.contains("GITEA_REPO"),
        "stderr names the missing credentials: {stderr:?}"
    );
}

// --- The bundled `github` skill helpers (helper behavior) --------------------
//
// Direct behavior tests for the `github` skill's `list_comments.py`,
// `post_comment.py`, and `open_pr.py`. The guard paths run with no network; the
// fetch/post paths drive each script against a loopback stub through the
// `GITHUB_HOST` seam — the ported `github_api_base` resolves a non-`github.com`
// host (the loopback `http://127.0.0.1:PORT`) to its GHES `…/api/v3` base, so the
// stub receives `/api/v3/repos/…` and the request head proves the GitHub-specific
// divergences from gitea (no `/api/v1`, `Bearer` auth, a `User-Agent`). The scripts
// are invoked through `python3` explicitly (not by exec bit); they parse JSON with
// the stdlib `json` module (no jq), so these tests run unconditionally, and
// `env_clear()` keeps the developer's real creds out of the test. `open_pr.py`'s
// push shells out to `git` against a token URL with no loopback git remote, so only
// its no-network guard paths are covered here (the push/create path is left to
// porting fidelity + review, exactly as gitea's is).

/// The repo's bundled github helper named `script`, relative to this crate's
/// manifest: `<root>/../../skills/github/<script>`.
fn github_script(script: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("skills")
        .join("github")
        .join(script)
}

#[test]
fn github_list_comments_errors_without_credentials() {
    // No creds in the environment ⇒ a non-zero exit and a stderr message naming
    // the missing vars, before any network. Run with a cleared env so the
    // developer's real creds never leak in.
    let out = StdCommand::new("python3")
        .arg(github_script("list_comments.py"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GITHUB_ISSUE_NUMBER", "7")
        .output()
        .expect("run list_comments.py");
    assert!(!out.status.success(), "missing creds is a failure");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("GITHUB_TOKEN")
            && stderr.contains("GITHUB_HOST")
            && stderr.contains("GITHUB_REPO"),
        "stderr names the missing credentials: {stderr:?}"
    );
}

#[test]
fn github_list_comments_errors_without_a_number() {
    // Creds present but no issue/PR number (no GITHUB_*_NUMBER, no scratch dir) ⇒ a
    // non-zero exit with a stderr message.
    let out = StdCommand::new("python3")
        .arg(github_script("list_comments.py"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GITHUB_TOKEN", "t")
        .env("GITHUB_HOST", "http://127.0.0.1:1")
        .env("GITHUB_REPO", "acme/widgets")
        .output()
        .expect("run list_comments.py");
    assert!(!out.status.success(), "missing number is a failure");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("no issue/PR number"),
        "stderr explains the missing number: {stderr:?}"
    );
}

#[test]
fn github_list_comments_renders_author_time_and_body() {
    // Happy path through the host seam: the stub serves two comments — one with a
    // `user.login`, one without — and the reader prints each comment's author
    // (login where present, `unknown` where not), `updated_at`, and body. Setting
    // only `GITHUB_ISSUE_NUMBER` proves the number resolution reads it. The token
    // never lands in stdout.
    let body = r#"[
      {"user":{"login":"ada"},"updated_at":"2026-06-26T04:29:11Z","body":"first comment"},
      {"updated_at":"2026-06-26T05:00:00Z","body":"second comment"}
    ]"#;
    let (base, captured) = serve_once_capturing("200 OK", body);
    let out = StdCommand::new("python3")
        .arg(github_script("list_comments.py"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GITHUB_TOKEN", "secrettoken")
        .env("GITHUB_HOST", base)
        .env("GITHUB_REPO", "acme/widgets")
        .env("GITHUB_ISSUE_NUMBER", "7")
        .output()
        .expect("run list_comments.py");
    assert!(
        out.status.success(),
        "the fetch succeeded: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let request = captured.lock().unwrap().clone();
    // The host resolved through `github_api_base` to its `/api/v3` GHES base,
    // so the endpoint hangs off `/api/v3/repos/…` — never a stale `/api/v1`.
    assert!(
        request.contains("GET /api/v3/repos/acme/widgets/issues/7/comments"),
        "the request hits the /api/v3 comments endpoint: {request:?}"
    );
    assert!(
        !request.contains("/api/v1"),
        "no gitea `/api/v1` prefix survives the re-point: {request:?}"
    );
    // `Bearer` auth (not gitea's `token <t>`) and a non-empty `User-Agent`.
    assert!(
        request.contains("Authorization: Bearer secrettoken"),
        "the token rides a Bearer Authorization header: {request:?}"
    );
    assert!(
        request.contains("User-Agent: afkd-github-skill"),
        "a non-empty User-Agent is sent (GitHub REST needs one): {request:?}"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("ada"), "login author: {stdout:?}");
    assert!(
        stdout.contains("unknown"),
        "a missing user floors to `unknown`: {stdout:?}"
    );
    assert!(
        stdout.contains("2026-06-26T04:29:11Z"),
        "comment time: {stdout:?}"
    );
    assert!(stdout.contains("first comment"), "comment body: {stdout:?}");
    assert!(
        stdout.contains("second comment"),
        "second comment body: {stdout:?}"
    );
    assert!(
        !stdout.contains("secrettoken"),
        "the token never appears in stdout: {stdout:?}"
    );
}

#[test]
fn github_list_comments_reports_an_empty_issue_as_success() {
    // An issue/PR with zero comments is success, not an error: a single
    // `no comments on <repo>#<number>` line and exit 0.
    let base = serve_once("[]");
    let out = StdCommand::new("python3")
        .arg(github_script("list_comments.py"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GITHUB_TOKEN", "t")
        .env("GITHUB_HOST", base)
        .env("GITHUB_REPO", "acme/widgets")
        .env("GITHUB_ISSUE_NUMBER", "7")
        .output()
        .expect("run list_comments.py");
    assert!(out.status.success(), "an empty issue is success");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("no comments on acme/widgets#7"),
        "the empty-issue line: {stdout:?}"
    );
}

#[test]
fn github_list_comments_surfaces_an_http_failure() {
    // A non-2xx reply (e.g. an auth failure) ⇒ the reader exits non-zero and
    // prints a stderr failure line (fail-loud, no blind retry).
    let (base, _captured) = serve_once_capturing("403 Forbidden", r#"{"message":"denied"}"#);
    let out = StdCommand::new("python3")
        .arg(github_script("list_comments.py"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GITHUB_TOKEN", "t")
        .env("GITHUB_HOST", base)
        .env("GITHUB_REPO", "acme/widgets")
        .env("GITHUB_ISSUE_NUMBER", "7")
        .output()
        .expect("run list_comments.py");
    assert!(!out.status.success(), "a non-2xx reply is a failure");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("failed to read comments"),
        "stderr carries a failure line: {stderr:?}"
    );
}

#[test]
fn github_post_comment_errors_without_a_message() {
    // No argument ⇒ a non-zero exit with the dedicated code 2 and a usage line,
    // before any network.
    let out = StdCommand::new("python3")
        .arg(github_script("post_comment.py"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GITHUB_TOKEN", "t")
        .env("GITHUB_HOST", "http://127.0.0.1:1")
        .env("GITHUB_REPO", "acme/widgets")
        .env("GITHUB_ISSUE_NUMBER", "7")
        .output()
        .expect("run post_comment.py");
    assert_eq!(out.status.code(), Some(2), "missing message exits 2");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("a comment message is required"),
        "stderr carries a usage line: {stderr:?}"
    );
}

#[test]
fn github_post_comment_refuses_the_placeholder() {
    // The SKILL.md fill-me-in placeholder ⇒ exit 2 with a refusal line, and
    // NOTHING reaches the stub (posts nothing). The stub is armed but must
    // record no request.
    let (base, captured) = serve_once_capturing("200 OK", r#"{"id":1}"#);
    let out = StdCommand::new("python3")
        .arg(github_script("post_comment.py"))
        .arg("<REPLACE WITH YOUR COMMENT>")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GITHUB_TOKEN", "t")
        .env("GITHUB_HOST", base)
        .env("GITHUB_REPO", "acme/widgets")
        .env("GITHUB_ISSUE_NUMBER", "7")
        .output()
        .expect("run post_comment.py");
    assert_eq!(out.status.code(), Some(2), "the placeholder exits 2");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("refusing to post the placeholder"),
        "stderr carries the refusal line: {stderr:?}"
    );
    assert!(
        captured.lock().unwrap().is_empty(),
        "no request reaches the stub: {:?}",
        captured.lock().unwrap()
    );
}

#[test]
fn github_post_comment_errors_without_credentials() {
    // A message is present but no creds are set ⇒ exit 1 with a stderr line naming
    // the missing vars, before any network.
    let out = StdCommand::new("python3")
        .arg(github_script("post_comment.py"))
        .arg("done")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GITHUB_ISSUE_NUMBER", "7")
        .output()
        .expect("run post_comment.py");
    assert_eq!(out.status.code(), Some(1), "missing creds exits 1");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("GITHUB_TOKEN")
            && stderr.contains("GITHUB_HOST")
            && stderr.contains("GITHUB_REPO"),
        "stderr names the missing credentials: {stderr:?}"
    );
}

#[test]
fn github_post_comment_posts_body_to_the_issue() {
    // Happy path through the host seam: the script POSTs to the issue's comments
    // endpoint with a JSON `{"body":…}` payload, exits 0 with its confirmation line,
    // and never leaks the token to stdout.
    let (base, captured) = serve_once_capturing("201 Created", r#"{"id":1}"#);
    let out = StdCommand::new("python3")
        .arg(github_script("post_comment.py"))
        .arg("plan finished")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GITHUB_TOKEN", "secrettoken")
        .env("GITHUB_HOST", base)
        .env("GITHUB_REPO", "acme/widgets")
        .env("GITHUB_ISSUE_NUMBER", "7")
        .output()
        .expect("run post_comment.py");
    assert!(
        out.status.success(),
        "the post succeeded: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let request = captured.lock().unwrap().clone();
    // `/api/v3` base resolution reached the stub; no stale `/api/v1`.
    assert!(
        request.contains("POST /api/v3/repos/acme/widgets/issues/7/comments"),
        "the request hits the /api/v3 comments endpoint: {request:?}"
    );
    assert!(
        !request.contains("/api/v1"),
        "no gitea `/api/v1` prefix survives the re-point: {request:?}"
    );
    // `Bearer` auth and a non-empty `User-Agent`.
    assert!(
        request.contains("Authorization: Bearer secrettoken"),
        "the token rides a Bearer Authorization header: {request:?}"
    );
    assert!(
        request.contains("User-Agent: afkd-github-skill"),
        "a non-empty User-Agent is sent (GitHub REST needs one): {request:?}"
    );
    assert!(
        request.contains(r#""body""#) && request.contains("plan finished"),
        "the comment rides a JSON body payload: {request:?}"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("posted a comment to acme/widgets#7"),
        "the confirmation line: {stdout:?}"
    );
    assert!(
        !stdout.contains("secrettoken"),
        "the token never appears in stdout: {stdout:?}"
    );
}

#[test]
fn github_post_comment_surfaces_an_http_failure() {
    // A non-2xx reply ⇒ the script exits non-zero and prints a stderr failure
    // line (fail-loud, no blind retry).
    let (base, _captured) = serve_once_capturing("403 Forbidden", r#"{"message":"denied"}"#);
    let out = StdCommand::new("python3")
        .arg(github_script("post_comment.py"))
        .arg("blocked")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GITHUB_TOKEN", "t")
        .env("GITHUB_HOST", base)
        .env("GITHUB_REPO", "acme/widgets")
        .env("GITHUB_ISSUE_NUMBER", "7")
        .output()
        .expect("run post_comment.py");
    assert!(!out.status.success(), "a non-2xx reply is a failure");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("failed to post the comment"),
        "stderr carries a failure line: {stderr:?}"
    );
}

#[test]
fn github_open_pr_errors_without_a_title() {
    // No argument ⇒ a non-zero exit with the dedicated code 2 and a usage line,
    // before any network or push.
    let out = StdCommand::new("python3")
        .arg(github_script("open_pr.py"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GITHUB_TOKEN", "t")
        .env("GITHUB_HOST", "http://127.0.0.1:1")
        .env("GITHUB_REPO", "acme/widgets")
        .output()
        .expect("run open_pr.py");
    assert_eq!(out.status.code(), Some(2), "missing title exits 2");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("a PR title is required"),
        "stderr carries a usage line: {stderr:?}"
    );
}

#[test]
fn github_open_pr_errors_without_credentials() {
    // A title is present but no creds are set ⇒ exit 1 with a stderr line naming
    // the missing vars, before any push.
    let out = StdCommand::new("python3")
        .arg(github_script("open_pr.py"))
        .arg("Fix the widget")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .output()
        .expect("run open_pr.py");
    assert_eq!(out.status.code(), Some(1), "missing creds exits 1");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("GITHUB_TOKEN")
            && stderr.contains("GITHUB_HOST")
            && stderr.contains("GITHUB_REPO"),
        "stderr names the missing credentials: {stderr:?}"
    );
}

// --- The bundled `gitlab` skill helpers (helper behavior) --------------------
//
// Direct behavior tests for the `gitlab` skill's `list_comments.py`,
// `post_comment.py`, and `open_mr.py`. The guard paths run with no network; the
// fetch/post paths drive each script against a loopback stub through the
// `GITLAB_BASE_URL` seam — the ported `gitlab_api_base` appends `/api/v4` to the
// loopback `http://127.0.0.1:PORT`, so the stub receives `/api/v4/projects/…` and
// the request head proves the GitLab-specific divergences from gitea (no `/api/v1`,
// `PRIVATE-TOKEN` auth, the percent-encoded project, and the issue-vs-MR notes
// path). The scripts are invoked through `python3` explicitly (not by exec bit);
// they parse JSON with the stdlib `json` module (no jq), so these tests run
// unconditionally, and `env_clear()` keeps the developer's real creds out of the
// test. `open_mr.py`'s push shells out to `git` against a token URL with no loopback
// git remote, so only its no-network guard paths are covered here (the push/create
// path is left to porting fidelity + review, exactly as gitea's/github's is).

/// The repo's bundled gitlab helper named `script`, relative to this crate's
/// manifest: `<root>/../../skills/gitlab/<script>`.
fn gitlab_script(script: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("skills")
        .join("gitlab")
        .join(script)
}

#[test]
fn gitlab_list_comments_errors_without_credentials() {
    // No creds in the environment ⇒ a non-zero exit and a stderr message naming
    // the missing vars, before any network. Run with a cleared env so the
    // developer's real creds never leak in.
    let out = StdCommand::new("python3")
        .arg(gitlab_script("list_comments.py"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GITLAB_ISSUE_NUMBER", "7")
        .output()
        .expect("run list_comments.py");
    assert!(!out.status.success(), "missing creds is a failure");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("GITLAB_TOKEN")
            && stderr.contains("GITLAB_BASE_URL")
            && stderr.contains("GITLAB_PROJECT"),
        "stderr names the missing credentials: {stderr:?}"
    );
}

#[test]
fn gitlab_list_comments_errors_without_a_number() {
    // Creds present but no issue/MR number (no GITLAB_*_NUMBER, no scratch dir) ⇒ a
    // non-zero exit with a stderr message.
    let out = StdCommand::new("python3")
        .arg(gitlab_script("list_comments.py"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GITLAB_TOKEN", "t")
        .env("GITLAB_BASE_URL", "http://127.0.0.1:1")
        .env("GITLAB_PROJECT", "group/widgets")
        .output()
        .expect("run list_comments.py");
    assert!(!out.status.success(), "missing number is a failure");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("no issue/MR number"),
        "stderr explains the missing number: {stderr:?}"
    );
}

#[test]
fn gitlab_list_comments_renders_author_time_and_body() {
    // Happy path through the base seam: the stub serves two notes — one with an
    // `author.username`, one without — and the reader prints each note's author
    // (username where present, `unknown` where not), `updated_at`, and body. Setting
    // only `GITLAB_ISSUE_NUMBER` proves the number resolution reads it. The token
    // never lands in stdout.
    let body = r#"[
      {"author":{"username":"ada"},"updated_at":"2026-06-26T04:29:11Z","body":"first comment"},
      {"updated_at":"2026-06-26T05:00:00Z","body":"second comment"}
    ]"#;
    let (base, captured) = serve_once_capturing("200 OK", body);
    let out = StdCommand::new("python3")
        .arg(gitlab_script("list_comments.py"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GITLAB_TOKEN", "secrettoken")
        .env("GITLAB_BASE_URL", base)
        .env("GITLAB_PROJECT", "group/widgets")
        .env("GITLAB_ISSUE_NUMBER", "7")
        .output()
        .expect("run list_comments.py");
    assert!(
        out.status.success(),
        "the fetch succeeded: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let request = captured.lock().unwrap().clone();
    // The base resolved through `gitlab_api_base` to its `/api/v4` root and the
    // project percent-encoded, so the endpoint hangs off
    // `/api/v4/projects/group%2Fwidgets/issues/7/notes` — never a stale `/api/v1`.
    assert!(
        request.contains("GET /api/v4/projects/group%2Fwidgets/issues/7/notes"),
        "the request hits the /api/v4 notes endpoint with the encoded project: {request:?}"
    );
    assert!(
        !request.contains("/api/v1"),
        "no gitea `/api/v1` prefix survives the re-point: {request:?}"
    );
    // `PRIVATE-TOKEN` auth (not gitea's `token <t>` or github's `Bearer`).
    assert!(
        request.contains("PRIVATE-TOKEN: secrettoken"),
        "the token rides a PRIVATE-TOKEN header: {request:?}"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("ada"), "username author: {stdout:?}");
    assert!(
        stdout.contains("unknown"),
        "a missing author floors to `unknown`: {stdout:?}"
    );
    assert!(
        stdout.contains("2026-06-26T04:29:11Z"),
        "note time: {stdout:?}"
    );
    assert!(stdout.contains("first comment"), "note body: {stdout:?}");
    assert!(
        stdout.contains("second comment"),
        "second note body: {stdout:?}"
    );
    assert!(
        !stdout.contains("secrettoken"),
        "the token never appears in stdout: {stdout:?}"
    );
}

#[test]
fn gitlab_list_comments_reports_an_empty_issue_as_success() {
    // An issue/MR with zero notes is success, not an error: a single
    // `no comments on <project>#<number>` line and exit 0.
    let base = serve_once("[]");
    let out = StdCommand::new("python3")
        .arg(gitlab_script("list_comments.py"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GITLAB_TOKEN", "t")
        .env("GITLAB_BASE_URL", base)
        .env("GITLAB_PROJECT", "group/widgets")
        .env("GITLAB_ISSUE_NUMBER", "7")
        .output()
        .expect("run list_comments.py");
    assert!(out.status.success(), "an empty issue is success");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("no comments on group/widgets#7"),
        "the empty-issue line: {stdout:?}"
    );
}

#[test]
fn gitlab_list_comments_surfaces_an_http_failure() {
    // A non-2xx reply (e.g. an auth failure) ⇒ the reader exits non-zero and
    // prints a stderr failure line (fail-loud, no blind retry).
    let (base, _captured) = serve_once_capturing("403 Forbidden", r#"{"message":"denied"}"#);
    let out = StdCommand::new("python3")
        .arg(gitlab_script("list_comments.py"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GITLAB_TOKEN", "t")
        .env("GITLAB_BASE_URL", base)
        .env("GITLAB_PROJECT", "group/widgets")
        .env("GITLAB_ISSUE_NUMBER", "7")
        .output()
        .expect("run list_comments.py");
    assert!(!out.status.success(), "a non-2xx reply is a failure");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("failed to read comments"),
        "stderr carries a failure line: {stderr:?}"
    );
}

#[test]
fn gitlab_list_comments_uses_the_merge_requests_path_for_an_mr_number() {
    // A GitLab-specific divergence gitea/github didn't need: notes live under
    // `issues` or `merge_requests` by which number resolved. Setting
    // `GITLAB_MR_NUMBER` selects the `merge_requests` segment (and MR wins over an
    // issue number set alongside it).
    let (base, captured) = serve_once_capturing("200 OK", "[]");
    let out = StdCommand::new("python3")
        .arg(gitlab_script("list_comments.py"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GITLAB_TOKEN", "t")
        .env("GITLAB_BASE_URL", base)
        .env("GITLAB_PROJECT", "group/widgets")
        .env("GITLAB_MR_NUMBER", "9")
        .env("GITLAB_ISSUE_NUMBER", "7")
        .output()
        .expect("run list_comments.py");
    assert!(
        out.status.success(),
        "the fetch succeeded: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let request = captured.lock().unwrap().clone();
    assert!(
        request.contains("GET /api/v4/projects/group%2Fwidgets/merge_requests/9/notes"),
        "an MR number hits the merge_requests notes endpoint: {request:?}"
    );
}

#[test]
fn gitlab_post_comment_errors_without_a_message() {
    // No argument ⇒ a non-zero exit with the dedicated code 2 and a usage line,
    // before any network.
    let out = StdCommand::new("python3")
        .arg(gitlab_script("post_comment.py"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GITLAB_TOKEN", "t")
        .env("GITLAB_BASE_URL", "http://127.0.0.1:1")
        .env("GITLAB_PROJECT", "group/widgets")
        .env("GITLAB_ISSUE_NUMBER", "7")
        .output()
        .expect("run post_comment.py");
    assert_eq!(out.status.code(), Some(2), "missing message exits 2");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("a comment message is required"),
        "stderr carries a usage line: {stderr:?}"
    );
}

#[test]
fn gitlab_post_comment_refuses_the_placeholder() {
    // The SKILL.md fill-me-in placeholder ⇒ exit 2 with a refusal line, and
    // NOTHING reaches the stub (posts nothing). The stub is armed but must
    // record no request.
    let (base, captured) = serve_once_capturing("200 OK", r#"{"id":1}"#);
    let out = StdCommand::new("python3")
        .arg(gitlab_script("post_comment.py"))
        .arg("<REPLACE WITH YOUR COMMENT>")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GITLAB_TOKEN", "t")
        .env("GITLAB_BASE_URL", base)
        .env("GITLAB_PROJECT", "group/widgets")
        .env("GITLAB_ISSUE_NUMBER", "7")
        .output()
        .expect("run post_comment.py");
    assert_eq!(out.status.code(), Some(2), "the placeholder exits 2");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("refusing to post the placeholder"),
        "stderr carries the refusal line: {stderr:?}"
    );
    assert!(
        captured.lock().unwrap().is_empty(),
        "no request reaches the stub: {:?}",
        captured.lock().unwrap()
    );
}

#[test]
fn gitlab_post_comment_errors_without_credentials() {
    // A message is present but no creds are set ⇒ exit 1 with a stderr line naming
    // the missing vars, before any network.
    let out = StdCommand::new("python3")
        .arg(gitlab_script("post_comment.py"))
        .arg("done")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GITLAB_ISSUE_NUMBER", "7")
        .output()
        .expect("run post_comment.py");
    assert_eq!(out.status.code(), Some(1), "missing creds exits 1");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("GITLAB_TOKEN")
            && stderr.contains("GITLAB_BASE_URL")
            && stderr.contains("GITLAB_PROJECT"),
        "stderr names the missing credentials: {stderr:?}"
    );
}

#[test]
fn gitlab_post_comment_posts_body_to_the_issue() {
    // Happy path through the base seam: the script POSTs to the issue's notes
    // endpoint with a JSON `{"body":…}` payload, exits 0 with its confirmation
    // line, and never leaks the token to stdout.
    let (base, captured) = serve_once_capturing("201 Created", r#"{"id":1}"#);
    let out = StdCommand::new("python3")
        .arg(gitlab_script("post_comment.py"))
        .arg("plan finished")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GITLAB_TOKEN", "secrettoken")
        .env("GITLAB_BASE_URL", base)
        .env("GITLAB_PROJECT", "group/widgets")
        .env("GITLAB_ISSUE_NUMBER", "7")
        .output()
        .expect("run post_comment.py");
    assert!(
        out.status.success(),
        "the post succeeded: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let request = captured.lock().unwrap().clone();
    // `/api/v4` base resolution + encoded project reached the stub; no `/api/v1`.
    assert!(
        request.contains("POST /api/v4/projects/group%2Fwidgets/issues/7/notes"),
        "the request hits the /api/v4 notes endpoint with the encoded project: {request:?}"
    );
    assert!(
        !request.contains("/api/v1"),
        "no gitea `/api/v1` prefix survives the re-point: {request:?}"
    );
    // `PRIVATE-TOKEN` auth.
    assert!(
        request.contains("PRIVATE-TOKEN: secrettoken"),
        "the token rides a PRIVATE-TOKEN header: {request:?}"
    );
    assert!(
        request.contains(r#""body""#) && request.contains("plan finished"),
        "the note rides a JSON body payload: {request:?}"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("posted a comment to group/widgets#7"),
        "the confirmation line: {stdout:?}"
    );
    assert!(
        !stdout.contains("secrettoken"),
        "the token never appears in stdout: {stdout:?}"
    );
}

#[test]
fn gitlab_post_comment_surfaces_an_http_failure() {
    // A non-2xx reply ⇒ the script exits non-zero and prints a stderr failure
    // line (fail-loud, no blind retry).
    let (base, _captured) = serve_once_capturing("403 Forbidden", r#"{"message":"denied"}"#);
    let out = StdCommand::new("python3")
        .arg(gitlab_script("post_comment.py"))
        .arg("blocked")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GITLAB_TOKEN", "t")
        .env("GITLAB_BASE_URL", base)
        .env("GITLAB_PROJECT", "group/widgets")
        .env("GITLAB_ISSUE_NUMBER", "7")
        .output()
        .expect("run post_comment.py");
    assert!(!out.status.success(), "a non-2xx reply is a failure");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("failed to post the comment"),
        "stderr carries a failure line: {stderr:?}"
    );
}

#[test]
fn gitlab_open_mr_errors_without_a_title() {
    // No argument ⇒ a non-zero exit with the dedicated code 2 and a usage line,
    // before any network or push.
    let out = StdCommand::new("python3")
        .arg(gitlab_script("open_mr.py"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GITLAB_TOKEN", "t")
        .env("GITLAB_BASE_URL", "http://127.0.0.1:1")
        .env("GITLAB_PROJECT", "group/widgets")
        .output()
        .expect("run open_mr.py");
    assert_eq!(out.status.code(), Some(2), "missing title exits 2");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("an MR title is required"),
        "stderr carries a usage line: {stderr:?}"
    );
}

#[test]
fn gitlab_open_mr_errors_without_credentials() {
    // A title is present but no creds are set ⇒ exit 1 with a stderr line naming
    // the missing vars, before any push.
    let out = StdCommand::new("python3")
        .arg(gitlab_script("open_mr.py"))
        .arg("Fix the widget")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .output()
        .expect("run open_mr.py");
    assert_eq!(out.status.code(), Some(1), "missing creds exits 1");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("GITLAB_TOKEN")
            && stderr.contains("GITLAB_BASE_URL")
            && stderr.contains("GITLAB_PROJECT"),
        "stderr names the missing credentials: {stderr:?}"
    );
}

// --- The bundled `telegram` skill helpers (helper behavior) ------------------
//
// Direct behavior tests for the `telegram` skill's `send_message.py` and
// `list_messages.py`. The guard paths run with no network; the network paths
// drive each script against a loopback stub via the `TELEGRAM_API_BASE` testing
// seam (the shell analogue of `TrelloClient::with_base`), mirroring the
// `list_comments.py` block above. The scripts are invoked through `python3`
// explicitly (not by exec bit); no live Telegram call is ever made, and
// `env_clear()` keeps the developer's real creds out of the test.

/// The repo's bundled telegram helper named `script`, relative to this crate's
/// manifest: `<root>/../../skills/telegram/<script>`.
fn telegram_script(script: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("skills")
        .join("telegram")
        .join(script)
}

/// The repo's bundled `send_message.py`.
fn send_message_script() -> PathBuf {
    telegram_script("send_message.py")
}

/// The repo's bundled `send_file.py`.
fn send_file_script() -> PathBuf {
    telegram_script("send_file.py")
}

/// The repo's bundled `list_messages.py`.
fn list_messages_script() -> PathBuf {
    telegram_script("list_messages.py")
}

/// Like `serve_once`, but captures the request (head + body) so the test can
/// assert on what the script sent. Binds a loopback port, replies once with
/// `status` and `body`, and returns the bound base plus a handle the test reads
/// the recorded request text from after the script exits.
fn serve_once_capturing(
    status: &'static str,
    body: &'static str,
) -> (String, std::sync::Arc<std::sync::Mutex<String>>) {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();
    let captured = Arc::new(Mutex::new(String::new()));
    let sink = Arc::clone(&captured);
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        // Read the head, then exactly Content-Length bytes of body, so the full
        // request (including the url-encoded form) is captured before we reply.
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        let mut content_length = 0usize;
        loop {
            if stream.read(&mut byte).unwrap_or(0) == 0 {
                break;
            }
            buf.push(byte[0]);
            if buf.ends_with(b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf);
                for line in head.lines() {
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        content_length = v.trim().parse().unwrap_or(0);
                    }
                }
                break;
            }
        }
        let mut body_buf = vec![0u8; content_length];
        if content_length > 0 {
            stream.read_exact(&mut body_buf).ok();
            buf.extend_from_slice(&body_buf);
        }
        *sink.lock().unwrap() = String::from_utf8_lossy(&buf).into_owned();
        let reply = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(reply.as_bytes()).ok();
        stream.flush().ok();
    });
    (format!("http://127.0.0.1:{port}"), captured)
}

/// Like `serve_once_capturing`, but accepts `responses.len()` sequential
/// connections, replies to each with its own `(status, body)` in order, and
/// captures EVERY request. The sender's chunked and 429-retry paths issue more
/// than one request; this lets a test assert on all of them.
fn serve_seq_capturing(
    responses: &[(&'static str, &'static str)],
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&captured);
    let replies: Vec<(String, String)> = responses
        .iter()
        .map(|(s, b)| (s.to_string(), b.to_string()))
        .collect();
    std::thread::spawn(move || {
        for (status, body) in replies {
            let (mut stream, _) = match listener.accept() {
                Ok(pair) => pair,
                Err(_) => break,
            };
            // Read the head, then exactly Content-Length bytes of body, so the
            // full request (including the url-encoded form) is captured.
            let mut buf = Vec::new();
            let mut byte = [0u8; 1];
            let mut content_length = 0usize;
            loop {
                if stream.read(&mut byte).unwrap_or(0) == 0 {
                    break;
                }
                buf.push(byte[0]);
                if buf.ends_with(b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf);
                    for line in head.lines() {
                        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                            content_length = v.trim().parse().unwrap_or(0);
                        }
                    }
                    break;
                }
            }
            if content_length > 0 {
                let mut body_buf = vec![0u8; content_length];
                stream.read_exact(&mut body_buf).ok();
                buf.extend_from_slice(&body_buf);
            }
            sink.lock()
                .unwrap()
                .push(String::from_utf8_lossy(&buf).into_owned());
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(reply.as_bytes()).ok();
            stream.flush().ok();
        }
    });
    (format!("http://127.0.0.1:{port}"), captured)
}

#[test]
fn send_message_errors_without_a_message() {
    // No argument ⇒ a non-zero exit with the dedicated code 2 and a usage line,
    // before any network.
    let out = StdCommand::new("python3")
        .arg(send_message_script())
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TELEGRAM_BOT_TOKEN", "t")
        .env("TELEGRAM_CHAT_ID", "c")
        .output()
        .expect("run send_message.py");
    assert_eq!(out.status.code(), Some(2), "missing message exits 2");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("a message is required"),
        "stderr carries a usage line: {stderr:?}"
    );
}

#[test]
fn send_message_errors_without_credentials() {
    // A message is present but neither credential is set ⇒ exit 1 with a stderr
    // line naming both missing vars, before any network.
    let out = StdCommand::new("python3")
        .arg(send_message_script())
        .arg("done")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .output()
        .expect("run send_message.py");
    assert_eq!(out.status.code(), Some(1), "missing creds exits 1");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("TELEGRAM_BOT_TOKEN") && stderr.contains("TELEGRAM_CHAT_ID"),
        "stderr names the missing credentials: {stderr:?}"
    );
}

#[test]
fn send_message_posts_chat_id_and_text() {
    // Happy path through the base seam: the script sends to /bot<token>/sendMessage
    // with url-encoded chat_id and text, no parse_mode, exits 0 with its
    // confirmation line, and never leaks the token to stdout.
    let (base, captured) = serve_once_capturing("200 OK", r#"{"ok":true}"#);
    let out = StdCommand::new("python3")
        .arg(send_message_script())
        .arg("plan finished")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TELEGRAM_BOT_TOKEN", "secrettoken")
        .env("TELEGRAM_CHAT_ID", "987654")
        .env("TELEGRAM_API_BASE", base)
        .output()
        .expect("run send_message.py");
    assert!(
        out.status.success(),
        "the send succeeded: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let request = captured.lock().unwrap().clone();
    assert!(
        request.contains("/botsecrettoken/sendMessage"),
        "the token is in the request path: {request:?}"
    );
    assert!(
        request.contains("chat_id=987654"),
        "chat_id is url-encoded in the body: {request:?}"
    );
    assert!(
        request.contains("text=plan+finished") || request.contains("text=plan%20finished"),
        "text is url-encoded in the body: {request:?}"
    );
    assert!(
        !request.contains("parse_mode"),
        "no parse_mode is sent: {request:?}"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("sent a message to chat 987654"),
        "the confirmation line: {stdout:?}"
    );
    assert!(
        !stdout.contains("secrettoken"),
        "the token never appears in stdout: {stdout:?}"
    );
}

#[test]
fn send_message_surfaces_an_http_failure() {
    // A non-2xx reply ⇒ the script exits non-zero and prints a stderr failure
    // line (fail-loud, no blind retry).
    let (base, _captured) = serve_once_capturing("403 Forbidden", r#"{"ok":false}"#);
    let out = StdCommand::new("python3")
        .arg(send_message_script())
        .arg("blocked")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TELEGRAM_BOT_TOKEN", "t")
        .env("TELEGRAM_CHAT_ID", "c")
        .env("TELEGRAM_API_BASE", base)
        .output()
        .expect("run send_message.py");
    assert!(!out.status.success(), "a non-2xx reply is a failure");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("failed to send the message"),
        "stderr carries a failure line: {stderr:?}"
    );
}

#[test]
fn send_message_chat_id_flag_overrides_env() {
    // --chat-id wins over the TELEGRAM_CHAT_ID env fallback: the captured request
    // carries the flag value, not the env one.
    let (base, captured) = serve_once_capturing("200 OK", r#"{"ok":true}"#);
    let out = StdCommand::new("python3")
        .arg(send_message_script())
        .arg("hello")
        .arg("--chat-id")
        .arg("55555")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TELEGRAM_BOT_TOKEN", "t")
        .env("TELEGRAM_CHAT_ID", "987654")
        .env("TELEGRAM_API_BASE", base)
        .output()
        .expect("run send_message.py");
    assert!(
        out.status.success(),
        "the send succeeded: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let request = captured.lock().unwrap().clone();
    assert!(
        request.contains("chat_id=55555") && !request.contains("chat_id=987654"),
        "the flag chat id is sent, not the env one: {request:?}"
    );
}

#[test]
fn send_message_splits_a_long_message() {
    // A message longer than 4096 chars is split into ≤4096-char chunks, each sent
    // as its own message in order (two requests, each body a chunk).
    let ok = r#"{"ok":true}"#;
    let (base, captured) = serve_seq_capturing(&[("200 OK", ok), ("200 OK", ok)]);
    // 5000 'a' then 100 'b' ⇒ chunk 1 is 4096 'a', chunk 2 is 904 'a' + 100 'b'.
    let message = format!("{}{}", "a".repeat(5000), "b".repeat(100));
    let out = StdCommand::new("python3")
        .arg(send_message_script())
        .arg(&message)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TELEGRAM_BOT_TOKEN", "t")
        .env("TELEGRAM_CHAT_ID", "c")
        .env("TELEGRAM_API_BASE", base)
        .output()
        .expect("run send_message.py");
    assert!(
        out.status.success(),
        "the chunked send succeeded: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let requests = captured.lock().unwrap().clone();
    assert_eq!(requests.len(), 2, "a >4096-char message is split in two");
    // The leading chunk is all 'a' (the b-run lands only in the trailing chunk);
    // the trailing chunk carries the 'b' tail. Order is preserved.
    assert!(
        requests[0].contains("text=aaaa") && !requests[0].contains("bbbb"),
        "the first chunk is the leading run: {:?}",
        requests[0]
    );
    assert!(
        requests[1].contains("bbbb"),
        "the trailing chunk carries the tail: {:?}",
        requests[1]
    );
}

#[test]
fn send_message_honors_retry_after() {
    // A 429 carrying retry_after ⇒ the sender waits and retries the same chunk,
    // ultimately succeeding (two requests: the refused one, then the retry).
    let (base, captured) = serve_seq_capturing(&[
        (
            "429 Too Many Requests",
            r#"{"ok":false,"parameters":{"retry_after":1}}"#,
        ),
        ("200 OK", r#"{"ok":true}"#),
    ]);
    let out = StdCommand::new("python3")
        .arg(send_message_script())
        .arg("rate limited")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TELEGRAM_BOT_TOKEN", "t")
        .env("TELEGRAM_CHAT_ID", "c")
        .env("TELEGRAM_API_BASE", base)
        .output()
        .expect("run send_message.py");
    assert!(
        out.status.success(),
        "the retried send succeeded: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let requests = captured.lock().unwrap().clone();
    assert_eq!(requests.len(), 2, "the chunk was retried after the 429");
}

// --- The bundled `send_file.py` uploader (skill helper behavior) --------------
//
// Direct behavior tests for `send_file.py`, invoked exactly as the
// `send_message_*` tests are: `python3 <script>` with `env_clear()`, a preserved
// PATH, creds via env, and the loopback `TELEGRAM_API_BASE` seam. File fixtures
// are written into a `TempDir`; a small ASCII fixture and ASCII multipart framing
// round-trip cleanly through the string-based capturing stubs.

#[test]
fn send_file_errors_without_a_path() {
    // No positional path ⇒ exit 2 with a usage line, before any network.
    let out = StdCommand::new("python3")
        .arg(send_file_script())
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TELEGRAM_BOT_TOKEN", "t")
        .env("TELEGRAM_CHAT_ID", "c")
        .output()
        .expect("run send_file.py");
    assert_eq!(out.status.code(), Some(2), "missing path exits 2");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("a file path is required"),
        "stderr carries a usage line: {stderr:?}"
    );
}

#[test]
fn send_file_errors_without_credentials() {
    // A real file is present but neither credential is set ⇒ exit 1 naming both
    // missing vars, before any network.
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("report.txt");
    std::fs::write(&path, "hello").expect("write fixture");
    let out = StdCommand::new("python3")
        .arg(send_file_script())
        .arg(&path)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .output()
        .expect("run send_file.py");
    assert_eq!(out.status.code(), Some(1), "missing creds exits 1");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("TELEGRAM_BOT_TOKEN") && stderr.contains("TELEGRAM_CHAT_ID"),
        "stderr names the missing credentials: {stderr:?}"
    );
}

#[test]
fn send_file_errors_without_a_chat_id() {
    // Token set, but no --chat-id and no TELEGRAM_CHAT_ID ⇒ exit 1 naming exactly
    // the missing chat var.
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("report.txt");
    std::fs::write(&path, "hello").expect("write fixture");
    let out = StdCommand::new("python3")
        .arg(send_file_script())
        .arg(&path)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TELEGRAM_BOT_TOKEN", "t")
        .output()
        .expect("run send_file.py");
    assert_eq!(out.status.code(), Some(1), "missing chat id exits 1");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("TELEGRAM_CHAT_ID") && !stderr.contains("TELEGRAM_BOT_TOKEN"),
        "stderr names exactly the missing chat id: {stderr:?}"
    );
}

#[test]
fn send_file_posts_document_multipart() {
    // Happy path through the base seam: the script POSTs multipart/form-data to
    // /bot<token>/sendDocument with the file bytes in the `document` part and the
    // chat_id set, exits 0 with its confirmation line, and never leaks the token.
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("report.txt");
    std::fs::write(&path, "the artifact bytes").expect("write fixture");
    let (base, captured) = serve_once_capturing("200 OK", r#"{"ok":true}"#);
    let out = StdCommand::new("python3")
        .arg(send_file_script())
        .arg(&path)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TELEGRAM_BOT_TOKEN", "secrettoken")
        .env("TELEGRAM_CHAT_ID", "987654")
        .env("TELEGRAM_API_BASE", base)
        .output()
        .expect("run send_file.py");
    assert!(
        out.status.success(),
        "the upload succeeded: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let request = captured.lock().unwrap().clone();
    assert!(
        request.contains("/botsecrettoken/sendDocument"),
        "the token is in the request path: {request:?}"
    );
    assert!(
        request.contains("multipart/form-data"),
        "the body is multipart: {request:?}"
    );
    assert!(
        request.contains(r#"name="document"; filename="report.txt""#),
        "the file part names the basename: {request:?}"
    );
    assert!(
        request.contains("the artifact bytes"),
        "the file bytes are in the body: {request:?}"
    );
    assert!(
        request.contains(r#"name="chat_id""#) && request.contains("987654"),
        "the chat_id part carries the chat: {request:?}"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("sent report.txt to chat 987654"),
        "the confirmation line: {stdout:?}"
    );
    assert!(
        !stdout.contains("secrettoken"),
        "the token never appears in stdout: {stdout:?}"
    );
}

#[test]
fn send_file_caption_and_chat_id_flag() {
    // --caption attaches a caption part; --chat-id wins over the env fallback.
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("log.txt");
    std::fs::write(&path, "content").expect("write fixture");
    let (base, captured) = serve_once_capturing("200 OK", r#"{"ok":true}"#);
    let out = StdCommand::new("python3")
        .arg(send_file_script())
        .arg(&path)
        .arg("--caption")
        .arg("hi")
        .arg("--chat-id")
        .arg("55555")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TELEGRAM_BOT_TOKEN", "t")
        .env("TELEGRAM_CHAT_ID", "987654")
        .env("TELEGRAM_API_BASE", base)
        .output()
        .expect("run send_file.py");
    assert!(
        out.status.success(),
        "the upload succeeded: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let request = captured.lock().unwrap().clone();
    assert!(
        request.contains(r#"name="caption""#) && request.contains("hi"),
        "the caption part carries the text: {request:?}"
    );
    assert!(
        request.contains("55555") && !request.contains("987654"),
        "the flag chat id is sent, not the env one: {request:?}"
    );
}

#[test]
fn send_file_rejects_a_missing_path() {
    // A nonexistent path ⇒ exit 1 with a clear message and no upload attempted
    // (the captured request stays empty).
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("does-not-exist.txt");
    let (base, captured) = serve_once_capturing("200 OK", r#"{"ok":true}"#);
    let out = StdCommand::new("python3")
        .arg(send_file_script())
        .arg(&path)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TELEGRAM_BOT_TOKEN", "t")
        .env("TELEGRAM_CHAT_ID", "c")
        .env("TELEGRAM_API_BASE", base)
        .output()
        .expect("run send_file.py");
    assert_eq!(out.status.code(), Some(1), "a missing path exits 1");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("no such file"),
        "stderr is clear about the missing file: {stderr:?}"
    );
    assert!(
        captured.lock().unwrap().is_empty(),
        "no upload was attempted"
    );
}

#[test]
fn send_file_rejects_a_directory() {
    // A directory path ⇒ exit 1 with a clear message and no upload attempted.
    let dir = TempDir::new().expect("tempdir");
    let (base, captured) = serve_once_capturing("200 OK", r#"{"ok":true}"#);
    let out = StdCommand::new("python3")
        .arg(send_file_script())
        .arg(dir.path())
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TELEGRAM_BOT_TOKEN", "t")
        .env("TELEGRAM_CHAT_ID", "c")
        .env("TELEGRAM_API_BASE", base)
        .output()
        .expect("run send_file.py");
    assert_eq!(out.status.code(), Some(1), "a directory exits 1");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("not a regular file"),
        "stderr is clear about the non-regular file: {stderr:?}"
    );
    assert!(
        captured.lock().unwrap().is_empty(),
        "no upload was attempted"
    );
}

#[test]
fn send_file_rejects_an_oversized_file() {
    // A file over the 50 MB cap ⇒ exit 1 with a clear message and no upload. The
    // fixture is sparse (set_len), so getsize sees the logical size cheaply.
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("huge.bin");
    let file = std::fs::File::create(&path).expect("create fixture");
    file.set_len(50 * 1024 * 1024 + 1).expect("grow fixture");
    drop(file);
    let (base, captured) = serve_once_capturing("200 OK", r#"{"ok":true}"#);
    let out = StdCommand::new("python3")
        .arg(send_file_script())
        .arg(&path)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TELEGRAM_BOT_TOKEN", "t")
        .env("TELEGRAM_CHAT_ID", "c")
        .env("TELEGRAM_API_BASE", base)
        .output()
        .expect("run send_file.py");
    assert_eq!(out.status.code(), Some(1), "an oversized file exits 1");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("larger than the 50 MB"),
        "stderr is clear about the size cap: {stderr:?}"
    );
    assert!(
        captured.lock().unwrap().is_empty(),
        "no upload was attempted"
    );
}

#[test]
fn send_file_truncates_a_long_caption() {
    // A caption over the 1024-char cap is truncated to 1024: the captured caption
    // part carries the leading a-run and NOT the trailing b tail.
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("report.txt");
    std::fs::write(&path, "content").expect("write fixture");
    let caption = format!("{}{}", "a".repeat(1024), "b".repeat(100));
    let (base, captured) = serve_once_capturing("200 OK", r#"{"ok":true}"#);
    let out = StdCommand::new("python3")
        .arg(send_file_script())
        .arg(&path)
        .arg("--caption")
        .arg(&caption)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TELEGRAM_BOT_TOKEN", "t")
        .env("TELEGRAM_CHAT_ID", "c")
        .env("TELEGRAM_API_BASE", base)
        .output()
        .expect("run send_file.py");
    assert!(
        out.status.success(),
        "the upload succeeded: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let request = captured.lock().unwrap().clone();
    assert!(
        request.contains("aaaa") && !request.contains("bbbb"),
        "the caption is truncated to the leading run: {request:?}"
    );
}

#[test]
fn send_file_honors_retry_after() {
    // A 429 carrying retry_after ⇒ the uploader waits and retries the same upload,
    // ultimately succeeding (two requests: the refused one, then the retry).
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("report.txt");
    std::fs::write(&path, "content").expect("write fixture");
    let (base, captured) = serve_seq_capturing(&[
        (
            "429 Too Many Requests",
            r#"{"ok":false,"parameters":{"retry_after":1}}"#,
        ),
        ("200 OK", r#"{"ok":true}"#),
    ]);
    let out = StdCommand::new("python3")
        .arg(send_file_script())
        .arg(&path)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TELEGRAM_BOT_TOKEN", "t")
        .env("TELEGRAM_CHAT_ID", "c")
        .env("TELEGRAM_API_BASE", base)
        .output()
        .expect("run send_file.py");
    assert!(
        out.status.success(),
        "the retried upload succeeded: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let requests = captured.lock().unwrap().clone();
    assert_eq!(requests.len(), 2, "the upload was retried after the 429");
}

#[test]
fn send_file_surfaces_an_http_failure() {
    // A non-2xx reply ⇒ the uploader exits non-zero with a stderr failure line and
    // issues exactly one request (fail-loud, no blind retry).
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("report.txt");
    std::fs::write(&path, "content").expect("write fixture");
    let (base, captured) = serve_once_capturing("403 Forbidden", r#"{"ok":false}"#);
    let out = StdCommand::new("python3")
        .arg(send_file_script())
        .arg(&path)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TELEGRAM_BOT_TOKEN", "t")
        .env("TELEGRAM_CHAT_ID", "c")
        .env("TELEGRAM_API_BASE", base)
        .output()
        .expect("run send_file.py");
    assert!(!out.status.success(), "a non-2xx reply is a failure");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("failed to send"),
        "stderr carries a failure line: {stderr:?}"
    );
    assert!(
        !captured.lock().unwrap().is_empty(),
        "the one request was made"
    );
}

// --- The bundled `list_messages.py` reader (skill helper behavior) ------------
//
// A getUpdates body the reader parses: two incoming messages, one per chat, in
// ascending update_id order (Telegram's order). Used across the render/filter/
// limit/consume tests below.
const GET_UPDATES_BODY: &str = r#"{"ok":true,"result":[
  {"update_id":101,"message":{"message_id":1,"from":{"id":42,"first_name":"Alice"},"chat":{"id":987654,"type":"private"},"date":1700000000,"text":"first reply"}},
  {"update_id":102,"message":{"message_id":2,"from":{"id":7,"first_name":"Bob"},"chat":{"id":111,"type":"private"},"date":1700000100,"text":"other chat"}}
]}"#;

/// Like `serve_once_capturing`, but accepts `n` sequential connections and replies
/// to each with the same `status`/`body`, capturing the LAST request. The reader's
/// consume path issues two requests (read, then advance the offset); this lets a
/// test assert on the second one. The returned base is bound on loopback.
fn serve_n_capturing_last(
    n: usize,
    status: &'static str,
    body: &'static str,
) -> (String, std::sync::Arc<std::sync::Mutex<String>>) {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();
    let captured = Arc::new(Mutex::new(String::new()));
    let sink = Arc::clone(&captured);
    std::thread::spawn(move || {
        for _ in 0..n {
            let (mut stream, _) = match listener.accept() {
                Ok(pair) => pair,
                Err(_) => break,
            };
            // Read the head, then exactly Content-Length bytes of body (0 for a
            // GET), so the full request line + headers are captured before reply.
            let mut buf = Vec::new();
            let mut byte = [0u8; 1];
            let mut content_length = 0usize;
            loop {
                if stream.read(&mut byte).unwrap_or(0) == 0 {
                    break;
                }
                buf.push(byte[0]);
                if buf.ends_with(b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf);
                    for line in head.lines() {
                        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                            content_length = v.trim().parse().unwrap_or(0);
                        }
                    }
                    break;
                }
            }
            if content_length > 0 {
                let mut body_buf = vec![0u8; content_length];
                stream.read_exact(&mut body_buf).ok();
                buf.extend_from_slice(&body_buf);
            }
            *sink.lock().unwrap() = String::from_utf8_lossy(&buf).into_owned();
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(reply.as_bytes()).ok();
            stream.flush().ok();
        }
    });
    (format!("http://127.0.0.1:{port}"), captured)
}

#[test]
fn list_messages_errors_without_a_token() {
    // No bot token ⇒ exit 1 with a stderr line naming the missing var, before any
    // network.
    let out = StdCommand::new("python3")
        .arg(list_messages_script())
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .output()
        .expect("run list_messages.py");
    assert_eq!(out.status.code(), Some(1), "missing token exits 1");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("TELEGRAM_BOT_TOKEN"),
        "stderr names the missing token: {stderr:?}"
    );
}

#[test]
fn list_messages_errors_on_a_non_numeric_limit() {
    // A non-numeric --limit ⇒ argparse's dedicated code 2, before any network.
    let out = StdCommand::new("python3")
        .arg(list_messages_script())
        .arg("--limit")
        .arg("lots")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TELEGRAM_BOT_TOKEN", "t")
        .output()
        .expect("run list_messages.py");
    assert_eq!(out.status.code(), Some(2), "a bad limit exits 2");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--limit"),
        "stderr names the offending flag: {stderr:?}"
    );
}

#[test]
fn list_messages_renders_recent_messages() {
    // Happy path: one getUpdates request to /bot<token>/getUpdates with no offset
    // (the non-destructive peek), both messages rendered with sender + text, and
    // the token never leaked to stdout.
    let (base, captured) = serve_once_capturing("200 OK", GET_UPDATES_BODY);
    let out = StdCommand::new("python3")
        .arg(list_messages_script())
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TELEGRAM_BOT_TOKEN", "secrettoken")
        .env("TELEGRAM_API_BASE", base)
        .output()
        .expect("run list_messages.py");
    assert!(
        out.status.success(),
        "the read succeeded: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let request = captured.lock().unwrap().clone();
    assert!(
        request.contains("/botsecrettoken/getUpdates"),
        "the token is in the request path: {request:?}"
    );
    assert!(
        !request.contains("offset="),
        "the peek sends no offset (non-destructive): {request:?}"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Alice") && stdout.contains("first reply"),
        "the first message renders: {stdout:?}"
    );
    assert!(
        stdout.contains("Bob") && stdout.contains("other chat"),
        "the second message renders: {stdout:?}"
    );
    assert!(
        !stdout.contains("secrettoken"),
        "the token never appears in stdout: {stdout:?}"
    );
}

#[test]
fn list_messages_filters_to_the_configured_chat() {
    // With TELEGRAM_CHAT_ID set, only that chat's messages are shown.
    let (base, _captured) = serve_once_capturing("200 OK", GET_UPDATES_BODY);
    let out = StdCommand::new("python3")
        .arg(list_messages_script())
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TELEGRAM_BOT_TOKEN", "t")
        .env("TELEGRAM_CHAT_ID", "987654")
        .env("TELEGRAM_API_BASE", base)
        .output()
        .expect("run list_messages.py");
    assert!(out.status.success(), "the read succeeded");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("first reply") && !stdout.contains("other chat"),
        "only the configured chat's message is shown: {stdout:?}"
    );
}

#[test]
fn list_messages_chat_id_flag_filters() {
    // --chat-id filters to a single chat even with no TELEGRAM_CHAT_ID env,
    // proving the flag path (not just the env fallback).
    let (base, _captured) = serve_once_capturing("200 OK", GET_UPDATES_BODY);
    let out = StdCommand::new("python3")
        .arg(list_messages_script())
        .arg("--chat-id")
        .arg("987654")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TELEGRAM_BOT_TOKEN", "t")
        .env("TELEGRAM_API_BASE", base)
        .output()
        .expect("run list_messages.py");
    assert!(out.status.success(), "the read succeeded");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("first reply") && !stdout.contains("other chat"),
        "only the flagged chat's message is shown: {stdout:?}"
    );
}

#[test]
fn list_messages_limit_keeps_only_the_most_recent() {
    // --limit 1 keeps only the last update in the list.
    let (base, _captured) = serve_once_capturing("200 OK", GET_UPDATES_BODY);
    let out = StdCommand::new("python3")
        .arg(list_messages_script())
        .arg("--limit")
        .arg("1")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TELEGRAM_BOT_TOKEN", "t")
        .env("TELEGRAM_API_BASE", base)
        .output()
        .expect("run list_messages.py");
    assert!(out.status.success(), "the read succeeded");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("other chat") && !stdout.contains("first reply"),
        "only the most recent message survives the limit: {stdout:?}"
    );
}

#[test]
fn list_messages_empty_is_success() {
    // No pending updates ⇒ the dedicated empty line and a zero exit, not an error.
    let (base, _captured) = serve_once_capturing("200 OK", r#"{"ok":true,"result":[]}"#);
    let out = StdCommand::new("python3")
        .arg(list_messages_script())
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TELEGRAM_BOT_TOKEN", "t")
        .env("TELEGRAM_API_BASE", base)
        .output()
        .expect("run list_messages.py");
    assert!(out.status.success(), "an empty queue is success");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("no messages"), "the empty line: {stdout:?}");
}

#[test]
fn list_messages_consume_advances_the_offset() {
    // With --consume, after rendering the reader issues a second getUpdates
    // carrying offset = max(update_id) + 1 to drop what it read.
    let (base, captured) = serve_n_capturing_last(2, "200 OK", GET_UPDATES_BODY);
    let out = StdCommand::new("python3")
        .arg(list_messages_script())
        .arg("--consume")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TELEGRAM_BOT_TOKEN", "t")
        .env("TELEGRAM_API_BASE", base)
        .output()
        .expect("run list_messages.py");
    assert!(
        out.status.success(),
        "the consume read succeeded: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let request = captured.lock().unwrap().clone();
    assert!(
        request.contains("offset=103"),
        "the second request advances past update_id 102: {request:?}"
    );
}

#[test]
fn list_messages_surfaces_an_http_failure() {
    // A non-2xx reply (e.g. 409 when a webhook is set) ⇒ the reader exits
    // non-zero with a stderr failure line.
    let (base, _captured) = serve_once_capturing("409 Conflict", r#"{"ok":false}"#);
    let out = StdCommand::new("python3")
        .arg(list_messages_script())
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TELEGRAM_BOT_TOKEN", "t")
        .env("TELEGRAM_API_BASE", base)
        .output()
        .expect("run list_messages.py");
    assert!(!out.status.success(), "a non-2xx reply is a failure");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("failed to read updates"),
        "stderr carries a failure line: {stderr:?}"
    );
}
