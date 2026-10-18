//! End-to-end tests of the `afkd` binary: every routing mode and every
//! run-mode configuration fault, asserting an output substring and the EXACT
//! process exit code (0 success / 1 failure / 2 usage), per ADR-0003.
//!
//! The boundary is mocked at the filesystem. Since ADR-0020 §2 the **default**
//! config is absolute (no longer CWD-relative), and since ADR-0075 it lives in afkd's
//! config directory — `$HOME/.config/afkd/daemon.afkd` (lang-v2 §3.2) — so a no-`[PATH]`
//! invocation must NOT depend on the developer's real `$HOME`: every such test runs the
//! binary with `HOME` pointed at a fresh temp home and every other anchor cleared, seeded
//! (or not) under `<home>/.config/afkd/`. Tests that operate on a *specific* file instead
//! pass the explicit positional `[PATH]` (ADR-0018), which overrides the default and needs
//! no `$HOME` control; it must end in `.afkd` (lang-v2 §2.1). No real worker is ever
//! contacted — the run mode only describes services and the fault paths never reach
//! the worker seam.

mod common;

use assert_cmd::Command;
use common::{bin_dir_with_stubs, write_sibling, Daemon};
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

/// A directory whose CWD-level `daemon.afkd` holds `content`. Used only by tests
/// where the config is **never loaded** — the info paths (help/version, which ignore
/// any config) and the surplus-`[PATH]` usage refusals (which exit 2 at parse time,
/// before any default is resolved). It proves a present-but-ignored config does not
/// perturb those paths; it is NOT the ADR-0020 §2 default (that is `$HOME`-derived —
/// see [`home_with_config`]).
fn cwd_with_config(content: &str) -> TempDir {
    dir_with(&[("daemon.afkd", content)])
}

/// A controlled **home** directory for the default-config tests: a fresh temp dir
/// whose `.config/afkd/daemon.afkd` holds `content` (`common::dir_with_config`). Pointing
/// the binary's `HOME` at this dir (via [`cmd_with_home`]) makes a no-`[PATH]` command
/// resolve the ADR-0020 §2 default to this seeded file — deterministic and independent
/// of the developer's real `$HOME`.
fn home_with_config(content: &str) -> TempDir {
    common::dir_with_config(content)
}

/// The `$AFKD_HOME` counterpart of [`home_with_config`]: a fresh temp dir whose **flat**
/// `daemon.afkd` holds `content` (ADR-0075 — the override names afkd's directory itself,
/// so both families collapse into it with no leaf and no dot-directory). Paired with
/// [`cmd_with_afkd_home`].
fn afkd_home_with_config(content: &str) -> TempDir {
    let home = TempDir::new().expect("tempdir");
    std::fs::write(home.path().join("daemon.afkd"), content).expect("write default config");
    home
}

/// An empty controlled **home**: `$HOME/.config/afkd/` either absent or without a
/// `daemon.afkd`, so a no-`[PATH]` command resolves the ADR-0020 §2 default and
/// then read-fails on it (exit 1) — the moved-default analogue of the old empty
/// working directory.
fn empty_home() -> TempDir {
    TempDir::new().expect("tempdir")
}

/// The default entry path under an `$AFKD_HOME` directory — `<home>/daemon.afkd`, flat
/// (ADR-0075: the override is used verbatim). The `cmd_with_afkd_home` counterpart of
/// [`default_entry_in`].
fn flat_entry_in(home: &TempDir) -> String {
    home.path().join("daemon.afkd").display().to_string()
}

/// A binary command whose `HOME` is `home` (and whose CWD is also `home`, kept
/// neutral). A no-`[PATH]` invocation resolves its default config to
/// `<home>/.config/afkd/daemon.afkd` (ADR-0020 §2, ADR-0075, lang-v2 §3.2).
fn cmd_with_home(home: &TempDir) -> Command {
    let mut c = Command::cargo_bin("afkd").expect("binary builds");
    c.current_dir(home.path());
    c.env("HOME", home.path());
    // ADR-0075: `$AFKD_HOME` and each `$XDG_*_HOME` override `$HOME`, so a stray value in
    // the developer's environment would shadow the controlled `$HOME` this helper pins.
    // Remove them so the test resolves the config seeded under `<home>/.config/afkd/`.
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

/// The default entry path under a controlled home — `<home>/.config/afkd/daemon.afkd`,
/// which [`home_with_config`] seeds — as a display string, for asserting it appears in a
/// renderer's output.
fn default_entry_in(home: &TempDir) -> String {
    common::daemon_afkd(home.path()).display().to_string()
}

/// An interval service touching `ran.marker` on every run: the headless run-mode tests
/// wait for the marker, then signal.
const TOUCH_RAN: &str = r#"import "core"; import "core:interval"

s :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    $ touch ran.marker
  }
}
"#;

/// A config wiring a `claude` agent, which declares an executable readiness probe for
/// `claude`, and a service that sends to it.
const CODER: &str = r#"import "core"; import "core:interval"; import "vendor:claude"

coder :: agent(claude) {
  timeout 1h
}

s :: service(interval) {
  every 1s
  on_run(run: core.Run) {
    coder <- "hi"
  }
}
"#;

/// A clean config: one interval service that does nothing observable.
const VALID: &str = r#"import "core"; import "core:interval"

s :: service(interval) {
  every 1s

  on_run(run: core.Run) {
    $ true
  }
}
"#;

/// A config with exactly one error: a service with no `on_run` (lang-v2 §12.2).
const INVALID: &str = r#"import "core:interval"

s :: service(interval) {
  every 1s
}
"#;

/// A config with exactly one structural error: a proc whose `{` never closes.
const UNCLOSED: &str = "\n\nw :: proc() {\n  $ true\n";

/// A valid config with no service at all — only a proc.
const NO_SERVICE: &str = r#"

w :: proc() {
  $ true
}
"#;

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
        // The `run` row names the trigger the way the language spells it (`service(manual)`),
        // not the engine's old internal kind `none`.
        .stdout(predicate::str::contains(
            "the only way to run a manual trigger",
        ))
        .stdout(predicate::str::contains("none trigger").not())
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
    // services HEADLESSLY — the server/daemon path. The interval service runs and
    // touches its marker; a SIGINT then drains the supervisor gracefully (exit 0).
    let home = home_with_config(TOUCH_RAN);
    let child = spawn_bare(&home, &[]);
    let ran = wait_path(&home.path().join("ran.marker"), Duration::from_secs(10));
    kill_with(&child, libc::SIGINT);
    let out = reap(child, Duration::from_secs(10));
    assert!(
        ran,
        "the headless supervisor must run the service; stderr=\n{}",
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
    let home = home_with_config(TOUCH_RAN);
    let child = spawn_bare(&home, &[]);
    let ran = wait_path(&home.path().join("ran.marker"), Duration::from_secs(10));
    kill_with(&child, libc::SIGTERM);
    let out = reap(child, Duration::from_secs(10));
    assert!(
        ran,
        "the headless supervisor must run before the stop; stderr=\n{}",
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
    // supervisors in one home would double-run every trigger, race the same claim
    // label, and clobber the shared status/journal, so the second refuses (exit 1) with
    // the single-instance message + the running pid while the first keeps running.
    let home = home_with_config(TOUCH_RAN);
    let first = spawn_bare(&home, &[]);
    // Wait until the first has acquired the lock and started supervising (a run lands).
    let ran = wait_path(&home.path().join("ran.marker"), Duration::from_secs(10));
    let skills = config_dir_in(home.path()).join("skills");
    std::fs::create_dir_all(&skills).expect("plant the tier by hand");
    std::fs::remove_dir_all(&skills).expect("remove it again");
    // The second must refuse immediately rather than start a rival supervisor.
    let second = spawn_bare(&home, &[]);
    let second_out = reap(second, Duration::from_secs(10));
    kill_with(&first, libc::SIGINT);
    let first_out = reap(first, Duration::from_secs(10));
    assert!(
        ran,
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
        &config_dir_in(home.path()).join("daemon.afkd"),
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
        "a bare run seeds ~/.config/afkd/daemon.afkd; stderr=\n{}",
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
    // service runs, then a SIGINT drains it (exit 0).
    let dir = dir_with(&[("other.afkd", TOUCH_RAN)]);
    let child = spawn_bare(&dir, &["other.afkd"]);
    let ran = wait_path(&dir.path().join("ran.marker"), Duration::from_secs(10));
    kill_with(&child, libc::SIGINT);
    let out = reap(child, Duration::from_secs(10));
    assert!(
        ran,
        "the named-config run ran; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(0), "SIGINT drains → exit 0");
}

#[test]
fn run_word_needs_a_service() {
    // ADR-0029's ADR-0083 amendment: `run` is the service verb again, so a bare `afkd run`
    // is that verb missing its service — the usage line, exit 2 — and never a config load
    // or a daemon start.
    cmd_with_home(&empty_home())
        .arg("run")
        .assert()
        .code(2)
        .stdout("")
        .stderr("afkd: run needs a service: afkd run SERVICE (as the daemon names it)\n");
}

#[test]
fn dot_run_is_a_config_path_not_the_verb() {
    // …and the escape hatch that goes with a reserved word: `./run` names a config file
    // called `run`, exactly as `./validate` does. The file reaches the load, which refuses
    // it by its name — a config file ends in `.afkd` (lang-v2 §2.1) — so the one finding
    // naming `./run` proves the word was taken as a path, never as the verb.
    let home = empty_home();
    std::fs::write(home.path().join("run"), "gibberish } {").unwrap();
    cmd_with_home(&home)
        .arg("./run")
        .assert()
        .code(1)
        .stderr("  ✗ ./run  Not a .afkd config file: ./run  → Rewrite it as daemon.afkd; afkd no longer reads a v1 config\n")
        .stdout("✗ ./run: invalid — 1 error (stopped early; fix and re-run)\n");
}

#[test]
fn the_retired_fire_and_force_words_are_unknown() {
    // ADR-0083 §1.4 with ADR-0069's no-alias rule: `fire` and `force` are no longer
    // command words, so each is the implicit run's PATH and the service after it is a
    // surplus positional — refused as unrecognized input, exit 2, before anything loads.
    for retired in ["fire", "force"] {
        cmd_with_home(&empty_home())
            .args([retired, "lunchbox::develop"])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("refusing unrecognized input"))
            .stderr(predicate::str::contains("lunchbox::develop"));
    }
}

#[test]
fn no_args_loads_and_faults_on_a_broken_default() {
    // `afkd` LOADS the default config, so a malformed default faults through the
    // §18.1 findings (exit 1) — proving the run path reaches load. The fault runs before
    // the run backend, so no `-i`/PTY is needed. `gibberish } {` is a top-level desync
    // the parser recovers from, so every error on the line is reported, not just the
    // first.
    cmd_with_home(&home_with_config("gibberish } {"))
        .assert()
        .code(1)
        .stderr(predicate::str::contains(
            "daemon.afkd:1:11: error: expected `::` after `gibberish`, found `}`",
        ))
        .stderr(predicate::str::contains(
            "daemon.afkd:1:11: error: unmatched `}`",
        ))
        .stdout(predicate::str::contains(": invalid — 3 errors"));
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
    cmd_with_home(&home_with_config(VALID))
        .arg("-i")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("refusing unrecognized input"))
        .stderr(predicate::str::contains("-i"));
    cmd_with_home(&home_with_config(VALID))
        .arg("--interactive")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("refusing unrecognized input"))
        .stderr(predicate::str::contains("--interactive"));
}

// --- decision 6: info modes ignore a broken config -------------------------

#[test]
fn version_succeeds_even_with_a_broken_config_present() {
    cmd_in(&cwd_with_config("this is { not ) valid config"))
        .arg("--version")
        .assert()
        .code(0)
        .stdout(predicate::str::contains(VERSION));
}

#[test]
fn help_succeeds_even_with_a_broken_config_present() {
    cmd_in(&cwd_with_config("\n\nw :: proc() {\n"))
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
fn validate_with_an_explicit_path_validates_that_file() {
    // `validate PATH` validates the named file; the confirmation echoes it.
    cmd_in(&dir_with(&[("other.afkd", VALID)]))
        .arg("validate")
        .arg("other.afkd")
        .assert()
        .code(0)
        .stdout(predicate::str::contains("other.afkd: valid"))
        // Nothing on stderr for a clean config.
        .stderr("");
}

#[test]
fn validate_on_a_malformed_config_renders_the_card_and_fails() {
    // A missing `}` is a structural fault: one §18.1 error at the `{` that never closes,
    // with the hint to close it, and the `invalid` verdict on stdout, exit 1.
    cmd_with_home(&home_with_config(UNCLOSED))
        .arg("validate")
        .assert()
        .code(1)
        .stderr(predicate::str::contains(
            "daemon.afkd:3:13: error: unclosed `{`",
        ))
        .stderr(predicate::str::contains("hint: close it with `}`"))
        .stdout(predicate::str::contains(": invalid — 1 error"));
}

#[test]
fn validate_with_missing_config_reports_read_error_and_fails() {
    // No `[PATH]`, controlled home with no `.config/afkd/daemon.afkd` ⇒ the default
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
    cmd_in(&cwd_with_config(INVALID))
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
    let home = home_with_config(VALID);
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

// --- doctor mode (ADR-0014 Slice A): validate + an (empty) readiness pass --
//
// `doctor` drives the SAME load + `build_services` front-half as `validate`
// (an invalid config short-circuits to the structured banner, exit 1), then
// reports host readiness. For Slice A the readiness pass is empty: a config that
// constructs is — vacuously — ready, so it exits 0 with the valid + readiness
// summary. Exit 3 (host not ready) is Slice B and never appears here.

#[test]
fn doctor_on_a_valid_config_succeeds_with_readiness_summary() {
    cmd_with_home(&home_with_config(VALID))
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
    cmd_in(&dir_with(&[("other.afkd", VALID)]))
        .arg("doctor")
        .arg("other.afkd")
        .assert()
        .code(0)
        .stdout(predicate::str::contains(": valid").not())
        .stdout(predicate::str::contains("✓ ready — 0 of 0 checks passed"));
}

#[test]
fn doctor_short_circuits_an_invalid_config_through_the_card() {
    // An unknown service kind is a load error: `doctor`'s front-half is `validate`'s, so it
    // surfaces the SAME §18.1 findings `validate` produces and exits 1 — it never reaches
    // the readiness pass (ADR-0014 §3). Both run with an empty `PATH`, which would fail a
    // probe: the exit is 1 (config), not 3 (host), and the output is byte-for-byte
    // `validate`'s on the same file.
    let home = home_with_config(
        r#"import "core"

s :: service(bogus) {
  on_run(run: core.Run) {
    $ true
  }
}
"#,
    );
    let empty = TempDir::new().expect("tempdir for an empty PATH");
    let doctor = cmd_with_home(&home)
        .env("PATH", empty.path())
        .arg("doctor")
        .assert()
        .code(1);
    let validate = cmd_with_home(&home)
        .env("PATH", empty.path())
        .arg("validate")
        .assert()
        .code(1);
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
        stderr.contains("daemon.afkd:3:14: error: unknown service kind \"bogus\""),
        "the finding names the fault: {stderr}"
    );
    assert!(
        stdout.contains(": invalid — 1 error"),
        "the invalid verdict is on stdout: {stdout}"
    );
    // No readiness block reaches stdout — no `ready` verdict and no `✓` check row.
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
    cmd_in(&cwd_with_config(INVALID))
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
    cmd_with_home(&home_with_config(CODER))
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
    // (here an unknown-model agent warning) as one block BEFORE the host readiness
    // section — and still no `✓ valid` verdict. The `claude` agent declares a `claude`
    // executable probe, so running under an empty PATH fails it (exit 3) and the host
    // section is non-trivial.
    //
    // The order claim is about interleaved streams (warnings on stderr, host rows on
    // stdout), so it must be proven on ONE combined stream. `assert_cmd` splits the two,
    // so this spawns `/bin/sh -c '<bin> doctor 2>&1'` to fold stderr into stdout; the
    // child inherits the empty PATH (the shell is found by its absolute path, not PATH).
    let home = home_with_config(
        r#"import "core"; import "core:interval"; import "vendor:claude"

bot :: agent(claude) {
  model "gpt-5"
}

s :: service(interval) {
  every 1s
  on_run(run: core.Run) {
    _ = bot <- "x"
  }
}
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
    // The unknown-model warning (naming `gpt-5`) lands ABOVE the first host row (`claude`).
    // `gpt-5` earns no did-you-mean hint, so the warning line itself carries no `claude`
    // and the `find` below can only land on the host section.
    let warn_at = combined
        .find("gpt-5")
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
    let home = home_with_config(CODER);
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
fn doctor_reads_a_package_local_sandbox_setting_exactly_as_the_qualified_one() {
    // The regression: `doctor`'s readiness probe resolves each service's sandbox against a
    // registry keyed on the **qualified** identity, so a bare package-local reference used
    // to find nothing — and `doctor` reported the config needed no confinement backend at
    // all (`0 of 0`), green-lighting a service whose confined run could not start. Now the
    // name is resolved at load, so both spellings name the same policy.
    //
    // Asserted as a PARITY test over one fixture rather than two hand-written expected
    // strings: the two configs differ only in where the service sits and so how its
    // `sandbox` setting spells the policy — bare `scratch` inside package `ops`, qualified
    // `ops.scratch` from `main` — so every check line `doctor` prints, and its exit code,
    // must be byte-identical, whatever this host's confinement backend answers. The
    // `work_dir` sits under the bound path, so no lang-v2 §10.1 warning leaks a temp path
    // into the compared lines.
    let doctor_output = |package_local: bool| -> (Option<i32>, String) {
        let home = TempDir::new().expect("tempdir");
        let root = home.path().display();
        let scratch = format!(
            r#"scratch :: sandbox {{
  network    none
  read_write [ "{root}/out" ]
  read_only  [ "/usr", "/etc" ]
}}
"#
        );
        let writer = |reference: &str| {
            format!(
                r#"writer :: service(interval) {{
  every 1h

  work_dir "{root}/out"
  sandbox  {reference}

  on_run(run: core.Run) {{
    $ true
  }}
}}
"#
            )
        };
        if package_local {
            write_sibling(home.path(), "daemon.afkd", "\n\nimport \"ops\"\n");
            write_sibling(
                home.path(),
                "ops/ops.afkd",
                &format!(
                    "import \"core\"; import \"core:interval\"\n\n{scratch}\n{}",
                    writer("scratch")
                ),
            );
        } else {
            write_sibling(
                home.path(),
                "daemon.afkd",
                &format!(
                    "import \"core\"; import \"core:interval\"\n\nimport \"ops\"\n\n{}",
                    writer("ops.scratch")
                ),
            );
            write_sibling(home.path(), "ops/ops.afkd", &format!("\n\n{scratch}"));
        }
        std::fs::create_dir_all(home.path().join("out")).expect("mk the work dir");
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

    let (bare_code, bare_checks) = doctor_output(true);
    let (qualified_code, qualified_checks) = doctor_output(false);
    assert_eq!(
        bare_checks, qualified_checks,
        "bare vs qualified must read alike"
    );
    assert_eq!(bare_code, qualified_code);
    // …and the shared reading is a real check, not a shared `0 of 0` blind spot. The
    // *verdict* is left to the host's backend (`1 of 1` here, `0 of 1` where nothing
    // can confine); what this pins is that the bare reference is probed at all, under
    // the policy's resolved identity.
    assert!(
        !bare_checks.contains("0 of 0"),
        "the bare reference must be probed: {bare_checks}"
    );
    assert!(
        bare_checks.contains("sandbox") && bare_checks.contains("ops.scratch"),
        "the row names the resolved policy: {bare_checks}"
    );
}

#[test]
fn doctor_probes_a_with_sandbox_scope_exactly_as_the_sandbox_setting() {
    // The regression: `doctor` and the run-time confiner selection found a service's
    // sandbox through a walk that read v1 `in_sandbox` steps and skipped v2 code, so a
    // service confined only by `with sandbox(…)` read as needing no backend (`0 of 0`)
    // and its confined spawns failed closed at run time.
    //
    // A PARITY test, built like the package-local one above: the two configs differ only
    // in how the service applies `scratch` — the `sandbox` setting, or a `with
    // sandbox(scratch)` scope after an unconfined command — so every check line `doctor`
    // prints, and its exit code, must be identical whatever this host's backend answers.
    let doctor_output = |scoped: bool| -> (Option<i32>, String) {
        let home = TempDir::new().expect("tempdir");
        let root = home.path().display();
        let (setting, body) = if scoped {
            (
                "",
                "$ echo \"before — ünïcode\"\n    with sandbox(scratch) {\n      $ printf 'a\\nb' > out.txt\n    }",
            )
        } else {
            ("  sandbox  scratch\n", "$ printf 'a\\nb' > out.txt")
        };
        write_sibling(
            home.path(),
            "daemon.afkd",
            &format!(
                r#"import "core"; import "core:interval"

scratch :: sandbox {{
  network    none
  read_write [ "{root}/out" ]
  read_only  [ "/usr", "/etc" ]
}}

writer :: service(interval) {{
  every 1h

  work_dir "{root}/out"
{setting}
  on_run(run: core.Run) {{
    {body}
  }}
}}
"#
            ),
        );
        std::fs::create_dir_all(home.path().join("out")).expect("mk the work dir");
        let output = cmd_with_home(&home).arg("doctor").output().expect("doctor");
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let checks: String = combined
            .lines()
            .filter(|l| l.contains("sandbox") || l.contains("ready"))
            .collect::<Vec<_>>()
            .join("\n");
        (output.status.code(), checks)
    };

    let (scoped_code, scoped_checks) = doctor_output(true);
    let (setting_code, setting_checks) = doctor_output(false);
    assert_eq!(
        scoped_checks, setting_checks,
        "a `with sandbox` scope and the `sandbox` setting must read alike"
    );
    assert_eq!(scoped_code, setting_code);
    // …and the shared reading is a real check, not a shared `0 of 0` blind spot.
    assert!(
        !scoped_checks.contains("0 of 0"),
        "the `with sandbox` scope must be probed: {scoped_checks}"
    );
    assert!(
        scoped_checks.contains("sandbox") && scoped_checks.contains("scratch"),
        "the row names the policy: {scoped_checks}"
    );
}

/// The three shipped examples that define the `repo_only` sandbox: the tour, and the
/// sandbox and constants lessons.
const SANDBOX_EXAMPLES: [&str; 3] = [
    "tour/daemon.afkd",
    "gallery/06-sandbox/daemon.afkd",
    "gallery/24-constants/daemon.afkd",
];

#[test]
fn doctor_confines_the_shipped_example_sandboxes() {
    // Each composes the scratch dir every sandbox binds (lang-v2 §10.1) against the
    // stand-in run context (ADR-0014 §7), and `doctor` must report them confinable.
    //
    // The ROW is the assertion, never the exit code: the tour exits 3 on unrelated
    // checks (a `codex` not on PATH). Nor is the spacing matched — the check-name
    // column is padded to the longest name in *that* config.
    let examples = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples");
    for file in SANDBOX_EXAMPLES {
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
        // Nothing was written: the stand-in is a path, never a directory the probe
        // creates (ADR-0014 §4).
        let left_behind: Vec<PathBuf> = std::fs::read_dir(tmp.path())
            .expect("read TMPDIR")
            .map(|e| e.expect("dir entry").path())
            .collect();
        assert!(
            left_behind.is_empty(),
            "{file}: doctor wrote into TMPDIR: {left_behind:?}"
        );
        let row = combined
            .lines()
            .find(|l| l.contains("sandbox") && l.contains("repo_only"))
            .unwrap_or_else(|| panic!("{file}: a row for repo_only: {combined}"))
            .to_string();
        if common::bwrap_available() {
            assert!(
                row.ends_with("→ confinable on this host (run paths checked against a stand-in)"),
                "{file}: the scratch grant composes and confines: {row}"
            );
        } else {
            // No confinement backend here: still fail-closed (ADR-0011 §5) — the probe
            // reached the backend question and answered it.
            assert!(row.contains("no confinement backend"), "{file}: {combined}");
        }
        assert!(
            !combined.contains("could not be composed"),
            "{file}: the deferred path must compose against the stand-in: {combined}"
        );
    }
}

/// A `daemon.afkd` declaring a `claude` agent `bot` that names `skills`, and a service
/// `discuss` sending to it, rooted at `root` so a skill planted under `<root>/.afkd/skills/`
/// resolves from the project tier.
fn skills_config(root: &Path, skills: &[&str]) -> String {
    let skills = skills
        .iter()
        .map(|skill| format!("\"{skill}\""))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        r#"import "core"; import "core:interval"; import "vendor:claude"

bot :: agent(claude) {{
  skills [ {skills} ]
}}

discuss :: service(interval) {{
  every    1s
  work_dir "{root}"

  on_run(run: core.Run) {{
    _ = bot <- "x"
  }}
}}
"#,
        root = root.display(),
    )
}

/// A controlled home whose `daemon.afkd` is [`skills_config`] over `skills`, rooted at the
/// home itself, so a skill planted with [`plant_skill`] resolves from
/// `<home>/.config/afkd/skills/<name>/`. Parameterized on the names so the same fixture
/// drives a typo and its correct spelling.
fn home_declaring_skills(skills: &[&str]) -> TempDir {
    let home = TempDir::new().expect("tempdir");
    write_sibling(
        home.path(),
        "daemon.afkd",
        &skills_config(home.path(), skills),
    );
    home
}

/// A controlled home wiring a `claude` agent whose skill `tg` declares
/// `requires-executables: [python3]` (ADR-0044), so the skill resolves from
/// `<home>/.config/afkd/skills/tg/`. Only the manifest frontmatter is planted — `doctor`
/// reads the declaration, no `.py` is needed. Point the binary's `PATH` at a stub bin dir
/// to drive the present/absent verdict.
fn home_with_skill_declared_python3() -> TempDir {
    let home = home_declaring_skills(&["tg"]);
    plant_skill(&home, "tg", "python3");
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
    // ADR-0062 amendment through the WHOLE binary: a bundled skill (`telegram`) named by
    // a config with NO override planted is resolved by `doctor` straight from the
    // embed, and its declared `python3` probed — proving the embed participates in the
    // host-requirement pass end-to-end. With both `claude` and `python3` stubbed the
    // host is ready (exit 0) — the third check being `telegram`'s own resolution row,
    // ready off the embed (ADR-0017 §5).
    let home = home_declaring_skills(&["telegram"]);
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
    // ADR-0062 amendment precedence through the binary: an override `skills/telegram`
    // requiring `git` shadows the bundled `telegram` (which requires `python3`), so
    // `doctor` probes `git`, NOT `python3`. A PATH holding `claude` + `git` (no
    // `python3`) is therefore ready (exit 0); were the embed resolved instead, the
    // missing `python3` would fail it. The third check is `telegram`'s own resolution
    // row, which names the overriding path it resolved to (ADR-0017 §5).
    let home = home_declaring_skills(&["telegram"]);
    plant_skill(&home, "telegram", "git");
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

#[test]
fn validate_warns_on_an_unbundled_skill_name() {
    // ADR-0017 §5 through the WHOLE binary, over the live typo: `telegram/commenting` is
    // a namespaced near-miss of the bundled `telegram` that resolves nowhere and is
    // silently dropped at run time. `validate` still exits 0 and says `valid` — a hard
    // error would reject a config that is correct on a host whose skills root holds the
    // name — but the §18.1 warning names the skill at its place in the list, and its note
    // says where `doctor` would look besides.
    cmd_with_home(&home_declaring_skills(&["telegram/commenting"]))
        .arg("validate")
        .assert()
        .code(0)
        .stdout(predicate::str::contains(": valid"))
        .stderr(predicate::str::contains(
            "daemon.afkd:4:12: warning: skill \"telegram/commenting\" is not bundled or \
             provided by an installed plugin",
        ))
        .stderr(predicate::str::contains("note: afkd doctor also looks in"));
}

#[test]
fn validate_is_silent_for_a_bundled_skill_name() {
    // The clean half of the same fixture: the correctly-spelled `telegram` is carried by
    // the embed, so the static pass says nothing at all — a config that raises no warning
    // is byte-for-byte unchanged by this check.
    cmd_with_home(&home_declaring_skills(&["telegram"]))
        .arg("validate")
        .assert()
        .code(0)
        .stdout(predicate::str::contains(": valid"))
        .stderr("");
}

/// Install a plugin under `home`'s plugins root at its install name `plugin` (such as
/// `@local/inbox`), carrying `skills`, and declaring `requires-executables: [<exe>]` on each
/// (ADR-0044/ADR-0082 amendment). A proto 2 `conf-pack` shape, because a skill is data:
/// the shape rules that gate `exec` do not apply, and the shape with no executable is the
/// one that proves it. Its skills are named `<plugin>/<skill>` (lang-v2 §9.6).
fn install_plugin_with_skills(home: &TempDir, plugin: &str, skills: &[&str], exe: &str) {
    let dir = config_dir_in(home.path()).join("plugins").join(plugin);
    std::fs::create_dir_all(&dir).expect("mk the plugin dir");
    std::fs::write(
        dir.join("afkd-plugin.toml"),
        format!(
            "name = \"{plugin}\"\nversion = \"0.3.1\"\nproto = 2\nshape = \"conf-pack\"\n\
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
    // ADR-0082 amendment through the WHOLE binary: `@local/inbox/triage` names what the
    // installed `@local/inbox` plugin actually carries, so the unbundled-skill warning
    // does not run. Without this the warning would fire on every CORRECT plugin-skill
    // name, which is what trains an operator to ignore a warning. The bundled `telegram`
    // rides along in the same list: a bundled name and a plugin-supplied one together
    // stay silent.
    let home = home_declaring_skills(&["telegram", "@local/inbox/triage"]);
    install_plugin_with_skills(&home, "@local/inbox", &["triage"], "git");
    cmd_with_home(&home)
        .arg("validate")
        .assert()
        .code(0)
        .stdout(predicate::str::contains(": valid"))
        .stderr("");
}

#[test]
fn validate_still_warns_when_no_installed_plugin_supplies_the_name() {
    // The other half of the pair, and the reason the suppression set is an EXACT
    // inventory rather than a prefix rule: a typo in the LEAF (`triag`) warns even
    // though the plugin is installed, and a name whose plugin is not installed at all
    // warns too. Both spellings are otherwise perfectly well-formed.
    for name in ["@local/inbox/triag", "@local/outbox/triage"] {
        let home = home_declaring_skills(&[name]);
        install_plugin_with_skills(&home, "@local/inbox", &["triage"], "git");
        cmd_with_home(&home)
            .arg("validate")
            .assert()
            .code(0)
            .stderr(predicate::str::contains(format!(
                "warning: skill \"{name}\" is not bundled or provided by an installed plugin"
            )));
    }
}

#[test]
fn doctor_resolves_a_plugin_supplied_skill_and_probes_what_it_declares() {
    // `doctor` may stat, so it decides: the plugin's own `skills` directory is the third
    // tier, and a skill found there is `✓` — with the `requires-executables` it declares
    // probed like any other on-disk skill's (ADR-0044). A plugin installed under a real
    // scope rides along beside the `@local` one `afkd install` gives an unscoped plugin.
    let home = home_declaring_skills(&["@local/inbox/triage", "@testplugs/webui/triage"]);
    install_plugin_with_skills(&home, "@local/inbox", &["triage"], "git");
    install_plugin_with_skills(&home, "@testplugs/webui", &["triage"], "git");
    let bin = bin_dir_with_stubs(&["claude", "git"]);
    cmd_with_home(&home)
        .env("PATH", bin.path())
        .arg("doctor")
        .assert()
        .code(0)
        .stdout(predicate::str::contains("✓ skill   @local/inbox/triage"))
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
    let home = home_declaring_skills(&["@local/inbox/triage"]);
    install_plugin_with_skills(&home, "@local/inbox", &["board-tour"], "git");
    let bin = bin_dir_with_stubs(&["claude", "git"]);
    let looked = config_dir_in(home.path())
        .join("plugins/@local/inbox/skills/triage/SKILL.md")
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
    let home = home_declaring_skills(&["@local/inbox/triage"]);
    install_plugin_with_skills(&home, "@local/inbox", &["triage"], "afkd-no-such-tool");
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
fn validate_rejects_a_setting_set_twice() {
    // The operator-visible half of the cardinality rule, through the WHOLE binary:
    // `model "opus"` then `model "sonnet"` used to load clean and silently run opus.
    // It is a hard fault at the line to delete (5), with a note naming the line that
    // already set it (4). A list setting such as `skills` is one value, so repeating it is
    // this same error.
    cmd_with_home(&home_with_config(
        r#"import "core"; import "core:interval"; import "vendor:claude"

bot :: agent(claude) {
  model "opus"
  model "sonnet"
  allow [ "Bash(git *)" ]
}

s :: service(interval) {
  every    1s
  work_dir "/tmp"

  on_run(run: core.Run) {
    _ = bot <- "x"
  }
}
"#,
    ))
    .arg("validate")
    .assert()
    .code(1)
    .stderr(predicate::str::contains(
        "daemon.afkd:5:3: error: setting \"model\" is set twice",
    ))
    .stderr(predicate::str::contains(
        "note: the first is here (daemon.afkd:4)",
    ))
    .stdout(predicate::str::contains(": invalid — 1 error"));
}

#[test]
fn doctor_fails_an_unresolvable_skill() {
    // The `doctor` half of the pair, end-to-end: the same typo is a HARD failure here
    // — statting the machine is precisely doctor's job — rendered as its own named
    // `✗ skill  telegram/commenting` row whose reason names every tier it looked in, and
    // gating exit 3. `claude` is stubbed so the skill row is the sole failure.
    let home = home_declaring_skills(&["telegram/commenting"]);
    let bin = bin_dir_with_stubs(&["claude"]);
    cmd_with_home(&home)
        .env("PATH", bin.path())
        .arg("doctor")
        .assert()
        .code(3)
        .stdout(predicate::str::contains("✗ skill"))
        .stdout(predicate::str::contains("telegram/commenting"))
        .stdout(predicate::str::contains(
            "no SKILL.md in any skills root and not a bundled skill",
        ))
        .stdout(predicate::str::contains("the bundled skills"))
        .stdout(predicate::str::contains(
            "✗ not ready — 1 of 2 checks passed (1 failed: skill/telegram/commenting)",
        ));
}

#[test]
fn doctor_passes_a_skill_supplied_only_by_a_skills_root() {
    // `validate` warns (it may not stat, so it cannot know better) while `doctor`,
    // which may, passes it — so an operator whose skills live in
    // `~/.config/afkd/skills` is nudged, never blocked.
    let home = home_declaring_skills(&["team/helper"]);
    plant_skill(&home, "team/helper", "git");
    let bin = bin_dir_with_stubs(&["claude", "git"]);
    cmd_with_home(&home)
        .arg("validate")
        .assert()
        .code(0)
        .stdout(predicate::str::contains(": valid"))
        .stderr(predicate::str::contains(
            "warning: skill \"team/helper\" is not bundled",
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
fn unpack_skills_lands_the_bundled_set_then_refuses_a_second_run() {
    // ADR-0062 amendment through the WHOLE binary: `afkd unpack-skills` into a fresh
    // home exits 0 and lands `skills/telegram/SKILL.md` + an executable helper; a second
    // run (now non-empty) exits 1 with a refusal and leaves the tree untouched.
    let home = empty_home();
    cmd_with_home(&home)
        .arg("unpack-skills")
        .assert()
        .code(0)
        .stdout(predicate::str::contains("Unpacked"))
        .stdout(predicate::str::contains("skills"));

    let telegram = config_dir_in(home.path()).join("skills").join("telegram");
    assert!(
        telegram.join("SKILL.md").is_file(),
        "the manifest was unpacked"
    );
    let helper = telegram.join("send_message.py");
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
    assert!(telegram.join("SKILL.md").is_file());

    // The tier `unpack-skills` just wrote is the tier
    // resolution *reads*. Seed a config declaring the bundled `telegram` and run the real
    // `doctor`: it must report the skill `found at` the unpacked manifest — the override
    // tier shadowing the embed — rather than "provided by the bundled skills", which is
    // what it would say if the write and the read disagreed about the config directory.
    write_sibling(
        home.path(),
        "daemon.afkd",
        &skills_config(home.path(), &["telegram"]),
    );
    let bin = bin_dir_with_stubs(&["claude", "python3"]);
    cmd_with_home(&home)
        .env("PATH", bin.path())
        .arg("doctor")
        .assert()
        .code(0)
        .stdout(predicate::str::contains("✓ skill"))
        .stdout(predicate::str::contains(format!(
            "found at {}",
            telegram.join("SKILL.md").display()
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
    // **namespaced** service, so the `::` → `.` segment encoding is exercised on the way
    // in — and read it back through the whole binary.
    let home = empty_home();
    let run_dir = state_dir_in(home.path())
        .join("runs")
        .join("räumungsort.bänke")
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
fn doctor_returns_immediately_without_polling() {
    // Like `validate`, `doctor` is `run` MINUS the supervisor: it must NOT block
    // in the polling loop even on a config with an interval service.
    let home = home_with_config(VALID);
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
    let home = home_with_config(VALID);
    assert_piped_output_ignores_term(&home, &["doctor"], 0);
}

#[test]
fn piped_validate_card_is_byte_identical_with_and_without_term() {
    // The stderr half: an invalid config (no `on_run`) renders its §18.1 finding to stderr
    // and the `✗ invalid` verdict to stdout, which colours its glyph on a terminal. Piped,
    // both must stay plain — and identical whatever `TERM` says.
    let home = home_with_config(INVALID);
    assert_piped_output_ignores_term(&home, &["validate"], 1);
}

/// Spawn `afkd validate` with `HOME`/CWD at `home`, **stdout on a pty slave** and
/// **stderr on an ordinary pipe** — the mixed shape that proves the two streams are
/// decided from their own handles. `NO_COLOR` is removed, then `env` is applied on top.
/// The parent's copy of the slave fd is dropped with the `Command`, so a post-exit drain
/// of the master reaches end-of-stream instead of blocking forever.
fn spawn_validate_with_stdout_on_pty(home: &TempDir, env: &[(&str, &str)]) -> (Daemon, PtyMaster) {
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
        .stdout(Stdio::from(slave))
        .stderr(Stdio::piped());
    let child = Daemon::new(cmd.spawn().expect("spawn afkd validate"));
    // `cmd` still holds the slave fd it dup'd into the child; while any copy stays open
    // the master never sees end-of-stream. Drop it before anyone reads the master.
    drop(cmd);
    (child, PtyMaster { fd: master })
}

/// A `validate`-invalid home whose verdict and finding are a handful of bytes — far under
/// the pty's buffer, so the child never blocks on an undrained master.
fn home_with_invalid_config() -> TempDir {
    home_with_config(INVALID)
}

#[test]
fn a_tty_stdout_is_coloured_while_a_piped_stderr_stays_plain() {
    // Colour survives on a real terminal, and the two handles are decided independently:
    // one run, stdout on a pty and stderr on a pipe. A single shared `is_terminal()`
    // answer would fail this whichever way it resolved. The coloured glyph is the
    // verdict's `✗` on stdout; the §18.1 finding on stderr is plain text either way, so
    // the escape-free stderr is the piped half.
    let home = home_with_invalid_config();
    let (child, master) = spawn_validate_with_stdout_on_pty(&home, &[("TERM", "xterm")]);
    let out = child
        .into_child()
        .wait_with_output()
        .expect("await validate");
    assert_eq!(out.status.code(), Some(1), "an invalid config exits 1");

    let tty_stdout = master.read_all();
    assert!(
        tty_stdout.windows(5).any(|w| w == b"\x1b[31m"),
        "the verdict's `✗` is red on a tty stdout: {:?}",
        String::from_utf8_lossy(&tty_stdout)
    );
    assert!(
        !out.stderr.contains(&ESC),
        "the piped stderr finding stays plain: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains(": error: "),
        "the finding still reached the piped stderr"
    );
}

#[test]
fn no_color_suppresses_colour_on_a_tty_stdout() {
    // The tty branch stays `ColorChoice::Auto`, not `Always`: on a real terminal
    // `NO_COLOR` still suppresses the escape.
    let home = home_with_invalid_config();
    let (child, master) =
        spawn_validate_with_stdout_on_pty(&home, &[("TERM", "xterm"), ("NO_COLOR", "1")]);
    let out = child
        .into_child()
        .wait_with_output()
        .expect("await validate");
    assert_eq!(out.status.code(), Some(1), "an invalid config exits 1");

    let tty_stdout = master.read_all();
    assert!(
        !tty_stdout.contains(&ESC),
        "NO_COLOR suppresses colour even on a tty: {:?}",
        String::from_utf8_lossy(&tty_stdout)
    );
    // The verdict still rendered — the assertion above is about escapes, not silence.
    assert!(
        String::from_utf8_lossy(&tty_stdout).contains('✗'),
        "the plain verdict is still written"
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
fn first_sigint_while_busy_lets_the_run_finish_then_exits_zero() {
    // The graceful-quit-WHILE-BUSY contract: the FIRST SIGINT takes no new work but lets
    // the run in flight run to its end — the in-flight command and every statement after
    // it — and only then does the daemon exit 0. A guarded `on_run` marks "started" and
    // sleeps in one `$` line (so the run is genuinely inside the sleep when the drain
    // lands), then marks "finished". We wait for "started", send ONE SIGINT, and assert
    // exit 0 with `finished.marker` PRESENT: the drain waited for the whole run, not just
    // the running command. (That a service stop drains a run the same way is
    // `e2e_plugin_hooks`' `a_service_stop_lets_the_run_in_flight_its_on_done_and_on_stop_finish`;
    // that a drain also runs each service's `on_stop` is `e2e_lifecycle`'s
    // `one_interrupt_runs_every_services_on_stop_once`.)
    let home = home_with_config(
        r#"import "core"; import "core:interval"

worker :: service(interval) {
  every 200ms

  on_run(run: core.Run) {
    if sh("test ! -f started.marker").ok {
      $ touch started.marker; sleep 1
      $ touch finished.marker
    }
  }
}
"#,
    );
    let child = spawn_bare(&home, &[]);

    // Wait until a run is genuinely in flight (started, now in its sleep).
    assert!(
        wait_path(&home.path().join("started.marker"), Duration::from_secs(10)),
        "the first run never started"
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
        "a graceful drain lets the run in flight run to its end; stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn forced_quit_kills_the_in_flight_childs_process_group_no_orphan_survives() {
    // Reaping children on a forced quit: the mechanism is a process-group SIGKILL via
    // `kill_all` on the FORCED (second-SIGINT) path — each `$` line runs in its own
    // group (ShellCommandRunner), so the forced quit reaps the in-flight child and no
    // orphan survives. A guarded run records the shell's own pid (the group leader) then
    // `exec`s a long `sleep`; after the forced quit we poll that pid until it is gone.
    let home = home_with_config(
        r#"import "core"; import "core:interval"

worker :: service(interval) {
  every 200ms

  on_run(run: core.Run) {
    if sh("test ! -f started.marker").ok {
      $ touch started.marker
      $ echo $$ > child.pid; exec sleep 30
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
    cmd_with_home(&home_with_config(NO_SERVICE))
        .assert()
        .code(1)
        .stderr(predicate::str::contains(
            "No runnable service is configured.",
        ));
}

#[test]
fn run_with_an_explicit_path_loads_that_file() {
    // `afkd PATH` loads the named file (not the default daemon.afkd).
    // A service-less config there short-circuits to the no-service refusal (exit
    // 1) BEFORE the supervisor would ever block — proving the positional reached
    // `load` and ran THAT file (an empty dir would instead read-error).
    let dir = dir_with(&[("other.afkd", NO_SERVICE)]);
    // The run bootstraps `~/.config/afkd/` first (ADR-0020 §3), even with an explicit
    // `[PATH]`; pin HOME at the temp dir so the seeding is deterministic and never
    // touches the developer's real `$HOME`.
    cmd_in(&dir)
        .env("HOME", dir.path())
        .env_remove("AFKD_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME")
        .arg("other.afkd")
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
    let conf = config_dir_in(home.path()).join("daemon.afkd");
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
    // at a fresh temp dir, a bare `afkd` (no `[PATH]`) bootstraps `<AFKD_HOME>/daemon.afkd`
    // — flat, no `.afkd` and no `afkd` leaf — then loads the seeded default, and every
    // other family collapses into that same directory. We spawn, poll for the seeded
    // config, then kill it (the seeding precedes any supervise). Output is nulled; we
    // assert only on the on-disk seed.
    let home = empty_home();
    let conf = home.path().join("daemon.afkd");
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
        "run seeded `$AFKD_HOME/daemon.afkd` even with `$HOME` removed (the escape hatch)"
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
    cmd_in(&cwd_with_config(INVALID))
        .arg("a.conf")
        .arg("b.conf")
        .arg("c.conf")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("refusing unrecognized input"))
        .stderr(predicate::str::contains("b.conf"));
}

// --- run mode: configuration faults (ADR-0002 categories, all exit 1) ------

/// Every fault renders its §18.1 findings — each `file:line:col: error: …` headline
/// (carrying the fault-specific `reason`) to stderr and the `: invalid — N error(s)`
/// verdict to stdout — and exits with the failure code. This is byte-for-byte what
/// `afkd validate` produces on the same tree: the run path validates up front and never
/// supervises on a fault.
///
/// The fault config is the **default** one (no `[PATH]`), so it is seeded under a
/// controlled home at `<home>/.config/afkd/`: `daemon.afkd` is the entry the command
/// resolves (ADR-0020 §2), and any package files (e.g. `a/a.afkd`) sit beside it, where
/// an `import` finds them (lang-v2 §3.4).
fn assert_run_fault(config_files: &[(&str, &str)], reason: &str) {
    let home = TempDir::new().expect("tempdir");
    for (name, content) in config_files {
        write_sibling(home.path(), name, content);
    }
    cmd_with_home(&home)
        .assert()
        .code(1)
        .stderr(predicate::str::contains(": error: "))
        .stderr(predicate::str::contains(reason))
        .stdout(predicate::str::contains(": invalid"));
}

#[test]
fn run_on_a_fresh_home_bootstraps_instead_of_read_erroring() {
    // ADR-0020 §3: the run (and ONLY the run) seeds `~/.config/afkd/daemon.afkd` BEFORE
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
    let conf = config_dir_in(home.path()).join("daemon.afkd");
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
    // The finding names the problem and carries ONE specific did-you-mean hint. Unknown
    // keys are checked over both the service keys and the kind's keys (lang-v2 §12.2);
    // the typo is a near-miss of the service key `work_dir`, so the hint steers at it.
    cmd_with_home(&home_with_config(
        r#"import "core"; import "core:interval"

s :: service(interval) {
  work_dr "/x"
  every   1s

  on_run(run: core.Run) {
    $ true
  }
}
"#,
    ))
    .assert()
    .code(1)
    .stderr(predicate::str::contains(
        "daemon.afkd:4:3: error: unknown setting \"work_dr\" for service(interval)",
    ))
    .stderr(predicate::str::contains("hint: did you mean \"work_dir\"?"))
    .stdout(predicate::str::contains(": invalid"));
}

#[test]
fn a_run_config_fault_has_no_blanket_fix_boilerplate() {
    // The old two-line "check the file exists / is valid" boilerplate is gone:
    // the finding alone pinpoints the fault.
    cmd_with_home(&home_with_config(UNCLOSED))
        .assert()
        .code(1)
        .stderr(predicate::str::contains("error: unclosed `{`"))
        .stderr(predicate::str::contains("Check that the configuration file exists.").not())
        .stderr(predicate::str::contains("Verify the file is valid configuration.").not());
}

#[test]
fn run_and_validate_render_the_identical_card_for_a_trigger_fault() {
    // A trigger (webhook) missing its required `secret` is a load fault, and
    // `run_mode` validates up front, so a headless `afkd` run and `afkd validate` render
    // byte-for-byte the SAME findings — stdout, stderr, and exit code all equal.
    let home = home_with_config(
        r#"import "core"; import "core:webhook"

s :: service(webhook) {
  on_run(run: core.Run, request: webhook.Request) {
    $ true
  }
}
"#,
    );
    let run = cmd_with_home(&home).assert().code(1);
    let validate = cmd_with_home(&home).arg("validate").assert().code(1);
    let r = run.get_output();
    let v = validate.get_output();
    assert_eq!(r.stdout, v.stdout, "run and `validate` stdout must match");
    assert_eq!(r.stderr, v.stderr, "run and `validate` stderr must match");
    let stderr = String::from_utf8_lossy(&r.stderr);
    assert!(
        stderr.contains(
            "daemon.afkd:3:1: error: missing required setting \"secret\" for service(webhook)"
        ),
        "the trigger fault is reported: {stderr}"
    );
}

#[test]
fn run_and_doctor_report_all_findings_source_ordered() {
    // A config with TWO faults renders BOTH, in source order (line 3 before line 9),
    // through both a headless run and `doctor` — not just the first error the old
    // single-`Err` banner showed. The `— 2 errors` verdict confirms the accumulating pass
    // is used. The run arm passes no subcommand, so it is the plain implicit-run headless
    // path (ADR-0029).
    let home = home_with_config(
        r#"import "core"

a :: service(bogus) {
  on_run(run: core.Run) {
    $ true
  }
}

b :: service(alsobad) {
  on_run(run: core.Run) {
    $ true
  }
}
"#,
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
fn run_with_an_import_cycle_is_reported() {
    // The one multi-file load through the run path: `main` imports `a`, which imports `b`,
    // which imports `a` back (lang-v2 §3.4).
    assert_run_fault(
        &[
            ("daemon.afkd", "\n\nimport \"a\"\n"),
            ("a/a.afkd", "\n\nimport \"b\"\n"),
            ("b/b.afkd", "\n\nimport \"a\"\n"),
        ],
        "b/b.afkd:3:8: error: import cycle: a -> b -> a",
    );
}

// --- ADR-0020 §2 / ADR-0075: the default config is ~/.config/afkd/daemon.afkd -----------

#[test]
fn no_path_validate_resolves_the_home_default_config() {
    // The load-bearing ADR-0020 §2 behaviour: with no `[PATH]`, `validate` resolves
    // `$HOME/.config/afkd/daemon.afkd` — NOT a CWD-relative file. We seed the config under
    // a controlled home and run from an UNRELATED CWD, so a pass proves the default
    // came from `$HOME`, not the working directory. The confirmation echoes the full
    // resolved home path (and a stray CWD `daemon.afkd` would be ignored), and a clean
    // config prints the verdict with nothing on stderr.
    let home = home_with_config(VALID);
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
        .stdout(predicate::str::contains(default_entry_in(&home)))
        .stdout(predicate::str::contains("valid"))
        .stderr("");
}

#[test]
fn a_home_with_only_a_v1_afkd_conf_is_refused_naming_daemon_afkd() {
    // lang-v2 §2.1, §3.2: afkd never reads a v1 `afkd.conf`. A home holding only one fails
    // every load with one error naming `daemon.afkd` — `validate` and the daemon run alike,
    // and the run seeds no starter config in its place — and the file named outright is
    // refused by its name. Once `daemon.afkd` exists it is the entry, and a leftover
    // `top.conf` or `plugins/@s/n.conf` is neither read nor named.
    let home = empty_dir();
    let conf_dir = config_dir_in(home.path());
    std::fs::create_dir_all(&conf_dir).expect("mk the config dir");
    let v1 = conf_dir.join("afkd.conf");
    std::fs::write(
        &v1,
        "# orion — 監視\nservice s {\n  trigger none\n  run { run_cmd \"true\" }\n}\n",
    )
    .expect("write afkd.conf");
    let entry = conf_dir.join("daemon.afkd").display().to_string();
    let rows = |stderr: &str| stderr.lines().filter(|l| l.contains('✗')).count();

    // (a) `validate` on the default path, and (c) the daemon run: one row, naming
    // `daemon.afkd`, and a stopped-early verdict.
    for verb in [Some("validate"), None] {
        let mut cmd = cmd_with_home(&home);
        if let Some(verb) = verb {
            cmd.arg(verb);
        }
        let out = cmd.timeout(Duration::from_secs(30)).assert().code(1);
        let out = out.get_output();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(rows(&stderr), 1, "{verb:?}: one row in:\n{stderr}");
        assert!(
            stderr.contains(&format!(
                "Main config not found: {entry}  → Create it, or pass a path"
            )),
            "{verb:?}: {stderr}"
        );
        assert!(
            stdout.contains(&format!(
                "✗ {entry}: invalid — 1 error (stopped early; fix and re-run)"
            )),
            "{verb:?}: {stdout}"
        );
        assert!(!stderr.contains("afkd.conf"), "{verb:?}: {stderr}");
    }

    // (b) The v1 file named outright is refused by its name.
    let out = cmd_with_home(&home)
        .arg("validate")
        .arg(&v1)
        .assert()
        .code(1);
    let out = out.get_output();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(rows(&stderr), 1, "one row in:\n{stderr}");
    assert!(
        stderr.contains(&format!(
            "Not a .afkd config file: {}  → Rewrite it as daemon.afkd; afkd no longer reads a \
             v1 config",
            v1.display()
        )),
        "{stderr}"
    );

    // (d) Nothing was seeded beside the v1 file.
    assert!(
        !conf_dir.join("daemon.afkd").exists(),
        "no starter config was seeded beside afkd.conf"
    );

    std::fs::write(
        conf_dir.join("daemon.afkd"),
        "#!/usr/bin/env afkd\n// 監視\nimport \"core\"\nimport \"core:manual\"\n\nhello :: service(manual) {\n  on_run(run: core.Run) {\n    $ true\n  }\n}\n",
    )
    .expect("write daemon.afkd");
    std::fs::write(conf_dir.join("top.conf"), "endpoint \"orion:8788\"\n").expect("top.conf");
    std::fs::create_dir_all(conf_dir.join("plugins/@examples")).expect("mk plugins/");
    std::fs::write(
        conf_dir.join("plugins/@examples/web_ui.conf"),
        "port 9090\n",
    )
    .expect("web_ui.conf");
    let out = cmd_with_home(&home).arg("validate").assert().code(0);
    let out = out.get_output();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stdout.contains(&format!("✓ {entry}: valid")), "{stdout}");
    for leftover in ["top.conf", "web_ui.conf", "afkd.conf"] {
        assert!(!stderr.contains(leftover), "{leftover} named in:\n{stderr}");
    }
}

#[test]
fn no_path_command_with_home_unset_fails_exit_1_naming_home() {
    // ADR-0020 §2/§7, ADR-0075: with NO anchor set at all (`cmd_in` removes `$AFKD_HOME`
    // and the three `$XDG_*_HOME`, and we remove `$HOME`) the default cannot be formed.
    // The structured `HomeUnset` fault flows through the same config banner the other
    // faults use ⇒ exit 1, with a message naming the vars so the operator knows what to
    // set — and naming the directory it failed to resolve. (We also clear the
    // CWD so there is no relative `daemon.afkd` to mask the point — the default no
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
    let dir = dir_with(&[("other.afkd", VALID)]);
    let explicit = dir.path().join("other.afkd");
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
        .stdout(predicate::str::contains("other.afkd: valid"));
}

#[test]
fn run_with_explicit_path_and_no_home_anchor_fails_exit_1() {
    // ADR-0020 §9: `afkd` ALWAYS bootstraps the resolved home BEFORE loading, even with
    // an explicit `[PATH]` (the positional overrides only WHICH file is loaded, not
    // whether a config directory is seeded). So with NO anchor set at all, the
    // bootstrap's `HomeUnset` aborts the run at exit 1 — naming the vars — BEFORE the
    // explicit file is ever loaded.
    let dir = dir_with(&[("other.afkd", INVALID)]);
    let explicit = dir.path().join("other.afkd").display().to_string();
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
    let cfg = dir_with(&[("other.afkd", NO_SERVICE)]);
    let explicit = cfg.path().join("other.afkd").display().to_string();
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
        afkd_home.path().join("daemon.afkd").is_file(),
        "run seeded the $AFKD_HOME directory before loading the explicit path"
    );
}

#[test]
fn no_path_validate_resolves_the_afkd_home_default_config() {
    // ADR-0075: with `$HOME` removed and `$AFKD_HOME` set, the no-`[PATH]` default
    // resolves `$AFKD_HOME/daemon.afkd` — used verbatim, so the override anchors the
    // default with no leaf at all. Seed the config flat under the override directory and
    // run from an UNRELATED CWD, proving the default came from `$AFKD_HOME`, not the
    // working directory.
    let home = afkd_home_with_config(VALID);
    let elsewhere = empty_dir();
    cmd_with_afkd_home(&home)
        .current_dir(elsewhere.path())
        .arg("validate")
        .assert()
        .code(0)
        .stdout(predicate::str::contains(flat_entry_in(&home)))
        .stdout(predicate::str::contains("valid"));
}

#[test]
fn afkd_home_overrides_home_when_both_set() {
    // ADR-0075: when BOTH vars are set, `$AFKD_HOME` wins outright. Seed a VALID default
    // **flat** under the override directory and an INVALID one under `$HOME`'s config dir;
    // a clean validate of the override's path (exit 0, echoing the override's `daemon.afkd`)
    // proves `$HOME` was ignored — had `$HOME` won, the invalid config would have exit-1'd.
    let override_home = afkd_home_with_config(VALID);
    let home = home_with_config(INVALID);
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
        .stdout(predicate::str::contains(flat_entry_in(&override_home)))
        .stdout(predicate::str::contains("valid"));
}

// --- The bundled `telegram` skill helpers (helper behavior) ------------------
//
// Direct behavior tests for the `telegram` skill's `send_message.py` and
// `list_messages.py`. The guard paths run with no network; the network paths
// drive each script against a loopback stub via the `TELEGRAM_API_BASE` testing
// seam. The scripts are invoked through `python3` explicitly (not by exec bit); no
// live Telegram call is ever made, and `env_clear()` keeps the developer's real
// creds out of the test.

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

/// Serve one loopback HTTP reply, capturing the request (head + body) so the test can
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
