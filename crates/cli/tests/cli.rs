//! End-to-end tests of the `afkd` binary: the contract only a real process shows —
//! the EXACT exit code each mode maps to (0 success / 1 failure / 2 usage / 3 host not
//! ready, per ADR-0003), process lifecycle under real signals, the per-stream colour
//! decision on real fds, and the byte parity between commands that render the same card.
//! Parse outcomes, help text and diagnostic wording are pinned below the process boundary,
//! in `args.rs`, `render.rs` and the language conformance suite; a case here keeps one
//! binary-level instance of each shape.
//!
//! The boundary is mocked at the filesystem. The **default** config is absolute, not
//! CWD-relative (ADR-0020 §2), and lives in afkd's config directory (ADR-0075) —
//! `$HOME/.config/afkd/daemon.afk` (reference §12.2) — so a no-`[PATH]`
//! invocation must NOT depend on the developer's real `$HOME`: every such test runs the
//! binary with `HOME` pointed at a fresh temp home and every other anchor cleared, seeded
//! (or not) under `<home>/.config/afkd/`. Tests that operate on a *specific* file instead
//! pass the explicit positional `[PATH]` (ADR-0018), which overrides the default and needs
//! no `$HOME` control; it must end in `.afk` (reference §1.1). No real worker is ever
//! contacted — the run mode only describes services and the fault paths never reach
//! the worker seam.

use assert_cmd::Command;
use predicates::prelude::*;
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};
use std::time::Duration;
use tempfile::TempDir;

use crate::common::{
    self, afk_path, afkd_path, bin_dir_with_stubs, plant_telegram_plugin, write_sibling, Daemon,
};

/// The compile-time version string the binary prints (e.g. `0.1.0`).
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// An `afk` command whose working directory is `dir`. Used for the routing/info
/// paths (help, version, no-args, unrecognized) that never load a config, and for
/// explicit-`[PATH]` tests where the positional — not `$HOME` or the CWD —
/// selects the file.
fn cmd_in(dir: &TempDir) -> Command {
    command_in("afk", dir)
}

/// [`cmd_in`] for the `afkd` binary: the daemon's own routing paths and bare run.
fn daemon_in(dir: &TempDir) -> Command {
    command_in("afkd", dir)
}

/// The command `bin`, `afk` or `afkd`, whose working directory is `dir` and which has no anchor.
fn command_in(bin: &str, dir: &TempDir) -> Command {
    let mut c = Command::cargo_bin(bin).expect("binary builds");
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

/// Clears every anchor except `$HOME` (ADR-0075) — the one place the four variables are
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
/// the run corpus's parent included (ADR-0075).
fn state_dir_in(home: &Path) -> PathBuf {
    home.join(".local").join("state").join("afkd")
}

/// An empty directory — no configuration file present.
fn empty_dir() -> TempDir {
    TempDir::new().expect("tempdir")
}

/// A directory seeded with the named files, holding a config file the test names on the
/// command line as its `[PATH]`.
fn dir_with(files: &[(&str, &str)]) -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    for (name, content) in files {
        std::fs::write(dir.path().join(name), content).expect("write seed file");
    }
    dir
}

/// A directory whose CWD-level `daemon.afk` holds `content`. Used only where the config
/// is **never loaded** — the info paths (help/version, which ignore any config) — to prove
/// a present-but-ignored config does not perturb them; it is NOT the ADR-0020 §2 default
/// (that is `$HOME`-derived — see [`home_with_config`]).
fn cwd_with_config(content: &str) -> TempDir {
    dir_with(&[("daemon.afk", content)])
}

/// A controlled **home** directory for the default-config tests: a fresh temp dir
/// whose `.config/afkd/daemon.afk` holds `content` (`common::dir_with_config`). Pointing
/// the binary's `HOME` at this dir (via [`cmd_with_home`]) makes a no-`[PATH]` command
/// resolve the ADR-0020 §2 default to this seeded file — deterministic and independent
/// of the developer's real `$HOME`.
fn home_with_config(content: &str) -> TempDir {
    common::dir_with_config(content)
}

/// The `$AFKD_HOME` counterpart of [`home_with_config`]: a fresh temp dir whose **flat**
/// `daemon.afk` holds `content` (ADR-0075 — the override names afkd's directory itself,
/// so both families collapse into it with no leaf and no dot-directory).
fn afkd_home_with_config(content: &str) -> TempDir {
    let home = TempDir::new().expect("tempdir");
    std::fs::write(home.path().join("daemon.afk"), content).expect("write default config");
    home
}

/// An empty controlled **home**: `$HOME/.config/afkd/` either absent or without a
/// `daemon.afk`, so a no-`[PATH]` command resolves the ADR-0020 §2 default and
/// then read-fails on it (exit 1).
fn empty_home() -> TempDir {
    TempDir::new().expect("tempdir")
}

/// The default entry path under an `$AFKD_HOME` directory — `<home>/daemon.afk`, flat
/// (ADR-0075: the override is used verbatim). The `$AFKD_HOME` counterpart of
/// [`default_entry_in`].
fn flat_entry_in(home: &TempDir) -> String {
    home.path().join("daemon.afk").display().to_string()
}

/// An `afk` command whose `HOME` is `home` (and whose CWD is also `home`, kept
/// neutral). A no-`[PATH]` invocation resolves its default config to
/// `<home>/.config/afkd/daemon.afk` (ADR-0020 §2, ADR-0075, reference §12.2).
fn cmd_with_home(home: &TempDir) -> Command {
    command_with_home("afk", home)
}

/// [`cmd_with_home`] for the `afkd` binary: the daemon's bare run and its refusals.
fn daemon_with_home(home: &TempDir) -> Command {
    command_with_home("afkd", home)
}

/// The command `bin`, `afk` or `afkd`, whose `HOME` and CWD are `home`.
fn command_with_home(bin: &str, home: &TempDir) -> Command {
    let mut c = Command::cargo_bin(bin).expect("binary builds");
    c.current_dir(home.path());
    c.env("HOME", home.path());
    // ADR-0075: `$AFKD_HOME` and each `$XDG_*_HOME` override `$HOME`, so a stray value in
    // the developer's environment would shadow the controlled `$HOME` this helper pins.
    // Remove them so the test resolves the config seeded under `<home>/.config/afkd/`.
    clear_anchors(&mut c);
    c
}

/// The default entry path under a controlled home — `<home>/.config/afkd/daemon.afk`,
/// which [`home_with_config`] seeds — as a display string, for asserting it appears in a
/// renderer's output.
fn default_entry_in(home: &TempDir) -> String {
    common::daemon_afk(home.path()).display().to_string()
}

/// An interval service touching `ran.marker` on every run: the headless run-mode tests
/// wait for the marker, then signal.
const TOUCH_RAN: &str = r#"import "afkd"; import "svc:interval"

s :: service(interval) {
  every 100ms

  on_run proc(run: afkd.Run) {
    $ touch ran.marker
  }
}
"#;

/// A clean config: one interval service that does nothing observable.
const VALID: &str = r#"import "afkd"; import "svc:interval"

s :: service(interval) {
  every 1s

  on_run proc(run: afkd.Run) {
    $ true
  }
}
"#;

/// A config with exactly one error: a service with no `on_run` (reference §10.1).
const INVALID: &str = r#"import "svc:interval"

s :: service(interval) {
  every 1s
}
"#;

/// A valid config with no service at all — only a proc.
const NO_SERVICE: &str = r"

w :: proc() {
  $ true
}
";

// --- routing modes ---------------------------------------------------------

#[test]
fn info_flags_ignore_a_broken_config() {
    // Decision 6: the info modes never load a config, so a broken one beside them cannot
    // perturb them — exit 0, with the usage or the version line on stdout. The help
    // screen's contents are pinned in `render.rs`. The version line is the whole of stdout:
    // the bare version, or on a build stamped as a nightly the version and its commit.
    let dir = cwd_with_config("this is { not ) valid config");
    for flag in ["--help", "-h"] {
        cmd_in(&dir)
            .arg(flag)
            .assert()
            .code(0)
            .stdout(predicate::str::contains("afk [-v] FILE [ARGS...]"));
        daemon_in(&dir)
            .arg(flag)
            .assert()
            .code(0)
            .stdout(predicate::str::contains("afkd [PATH]"));
    }
    let line = match option_env!("AFKD_NIGHTLY_COMMIT") {
        Some(commit) if !commit.is_empty() => format!("{VERSION} (nightly {commit})\n"),
        _ => format!("{VERSION}\n"),
    };
    for flag in ["--version", "-V"] {
        cmd_in(&dir).arg(flag).assert().code(0).stdout(line.clone());
        daemon_in(&dir)
            .arg(flag)
            .assert()
            .code(0)
            .stdout(line.clone());
    }
}

#[test]
fn help_names_the_v2_entry_file_never_afkd_conf() {
    // reference §12.2: afkd refuses the v1 `afkd.conf` entry file, so help that names it sends
    // the reader to a file afkd does not read. The examples name `daemon.afk`, the file
    // afkd loads when no PATH is given.
    for flag in ["--help", "-h"] {
        let out = cmd_in(&empty_dir()).arg(flag).output().expect("spawn afk");
        assert_eq!(out.status.code(), Some(0), "afk {flag} exits 0");
        let help = String::from_utf8(out.stdout).expect("help is UTF-8");
        let stale: Vec<&str> = help.lines().filter(|l| l.contains("afkd.conf")).collect();
        assert!(
            stale.is_empty(),
            "afk {flag} names the v1 entry file: {stale:#?}"
        );
        for invocation in ["afk validate", "afk doctor"] {
            // `row` keeps a gutter of at least two spaces, so the label match cannot catch a
            // longer invocation that starts with this one.
            let label = format!("{invocation}  ");
            let rows: Vec<&str> = help
                .lines()
                .filter(|l| l.trim_start().starts_with(&label))
                .collect();
            assert_eq!(
                rows.len(),
                1,
                "afk {flag}: one `{invocation}` row: {rows:#?}"
            );
            assert!(
                rows[0].contains("daemon.afk"),
                "afk {flag}: the `{invocation}` row names daemon.afk: {:?}",
                rows[0]
            );
        }
    }
}

#[test]
fn usage_refusals_exit_2() {
    // One binary-level instance of each refusal shape `main` maps to exit 2 — an unknown
    // switch, a switch given a value it does not take, long and short, a verb missing its
    // operand, a positional past the one `[PATH]` — before anything loads. The parse outcomes
    // themselves are pinned in `args.rs`.
    for (args, needle) in [
        (&["--bogus"][..], "refusing unrecognized input"),
        (&["--managed=1"], "refusing unrecognized input: --managed=1"),
        (&["-h=x"], "refusing unrecognized input: -h=x"),
        (&["run"], "run needs a service"),
        (&["trace"], "trace needs a run"),
        (&["validate", "a.conf", "b.conf"], "b.conf"),
        (&["lint", "@orion"], "lint reads this host's own files"),
    ] {
        cmd_with_home(&empty_home())
            .args(args)
            .assert()
            .code(2)
            .stderr(predicate::str::contains(needle));
    }
    // The daemon's own refusals, under its own name: a flag it does not take, and a word that
    // is afk's, with the call to type.
    for (args, needle) in [
        (
            &["--bogus"][..],
            "afkd: refusing unrecognized input: --bogus",
        ),
        (
            &["--managed"],
            "afkd: refusing unrecognized input: --managed",
        ),
        (&["--install", "a.afk"], "afk --install FILE"),
        (&["lint"], "afk lint"),
    ] {
        daemon_with_home(&empty_home())
            .args(args)
            .assert()
            .code(2)
            .stderr(predicate::str::contains(needle));
    }
}

#[test]
fn jail_eval_without_its_channel_exits_1_naming_the_variable() {
    // The process a jail's code runs in is started by the daemon, which hands it a descriptor
    // named by `AFKD_JAIL_CHANNEL`; started by hand it has none, and says so before it reads
    // anything else.
    daemon_with_home(&empty_home())
        .env_remove("AFKD_JAIL_CHANNEL")
        .arg("jail-eval")
        .assert()
        .code(1)
        .stderr(predicate::str::contains("AFKD_JAIL_CHANNEL"));
}

#[test]
fn a_missing_main_config_is_a_finding_on_every_path() {
    // ADR-0029: `help` and `./run` are not command words, so each is the daemon's `[PATH]`;
    // with `afk validate` and `afk doctor` on an empty home, every path reaches the load
    // and reports the missing (or misnamed) main file as one finding on the card, exit 1 —
    // never a usage refusal. `./run` is a real file the load refuses by its name, which is
    // what proves the word was taken as a path and not as the verb.
    for (daemon, args, planted, needle) in [
        (false, &["validate"][..], None, "Main config not found"),
        (false, &["doctor"], None, "Main config not found"),
        (true, &["help"], None, "Main config not found"),
        (
            true,
            &["./run"],
            Some(("run", "gibberish } {")),
            "Not a .afk config file: ./run",
        ),
    ] {
        let home = empty_home();
        if let Some((name, content)) = planted {
            std::fs::write(home.path().join(name), content).expect("plant the file");
        }
        let mut cmd = if daemon {
            daemon_with_home(&home)
        } else {
            cmd_with_home(&home)
        };
        cmd.args(args)
            .assert()
            .code(1)
            .stderr(predicate::str::contains(needle))
            .stdout(predicate::str::contains(": invalid — 1 error"));
    }
}

#[test]
fn a_json_run_on_an_invalid_config_keeps_its_stdout_for_records() {
    // Under `--log-format=json` the run's stdout holds JSON records alone, so an invalid
    // config prints no human verdict: its findings are JSON objects on stderr, one per error,
    // and exit 1 is the verdict. The errors span two files, one with a non-ASCII name; the
    // console run of the same config still prints its verdict on stdout.
    let home = empty_home();
    let dir = dir_with(&[
        ("daemon.afk", INVALID),
        (
            "媒体.afk",
            "import \"svc:interval\"\n\nt :: service(interval) {\n  every 1s\n}\n",
        ),
    ]);
    let entry = dir.path().join("daemon.afk").display().to_string();

    let out = daemon_with_home(&home)
        .arg("--log-format=json")
        .arg(&entry)
        .assert()
        .code(1);
    let out = out.get_output();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stdout, "", "no verdict on a JSON run's stdout");
    let mut files = Vec::new();
    for line in stderr.lines() {
        let v: serde_json::Value =
            serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line:?}"));
        assert!(v.is_object(), "{line:?}");
        for key in ["file", "severity", "message"] {
            assert!(v[key].is_string(), "no {key} in {line:?}");
        }
        assert_eq!(v["severity"], "error", "{line:?}");
        files.push(v["file"].as_str().expect("a file").to_owned());
    }
    assert_eq!(files.len(), 2, "one object per error in:\n{stderr}");
    assert!(
        files.iter().any(|f| f.ends_with("媒体.afk")),
        "the non-ASCII file is named: {files:?}"
    );

    daemon_with_home(&home)
        .arg(&entry)
        .assert()
        .code(1)
        .stdout(predicate::str::contains(": invalid — 2 errors"));
}

#[test]
fn no_anchor_fails_exit_1_naming_the_directory() {
    // ADR-0020 §2/§7/§9, ADR-0075: with NO anchor at all (`cmd_in` removes `$HOME`,
    // `$AFKD_HOME` and both `$XDG_*_HOME`) the directory a command needs cannot be formed,
    // so it exits 1 naming the variables that could have anchored it and the directory it
    // failed to resolve. A bare run and a run on an explicit `[PATH]` both bootstrap
    // first, so even the explicit file is never loaded; `validate` reaches the same banner
    // without bootstrapping; and `trace` needs the **state** directory, not the config one.
    let config_dir = [
        "Could not load configuration:",
        "$AFKD_HOME (afkd's own directory)",
        "$XDG_CONFIG_HOME",
        "$HOME",
        "afkd's config directory (~/.config/afkd)",
    ];
    let dir = dir_with(&[("other.afk", INVALID)]);
    let explicit = dir.path().join("other.afk").display().to_string();
    for (daemon, args, needles) in [
        (true, vec![], &config_dir[..]),
        (false, vec!["validate"], &config_dir),
        (true, vec![explicit.as_str()], &config_dir),
        (
            false,
            vec!["trace", "no_such_service/260101-000000"],
            &[
                "no afkd directory anchor is set",
                "$XDG_STATE_HOME",
                "afkd's state directory (~/.local/state/afkd)",
                "to resolve a run under its runs/",
            ],
        ),
    ] {
        let dir = empty_dir();
        let mut cmd = if daemon {
            daemon_in(&dir)
        } else {
            cmd_in(&dir)
        };
        let out = cmd.args(&args).assert().code(1);
        let stderr = String::from_utf8_lossy(&out.get_output().stderr);
        for needle in needles {
            assert!(
                stderr.contains(needle),
                "{args:?}: no {needle:?} in:\n{stderr}"
            );
        }
    }
}

// --- headless run ----------------------------------------------------------

/// Spawns a bare (headless) `afkd args…` against `home` — the server/daemon path (no
/// `-i`, no PTY). `HOME` is pinned to `home`, `TMPDIR` inside it, and `AFKD_HOME`
/// cleared; stdin is null, stdout/stderr piped. The caller drives shutdown with
/// [`kill_with`] and reaps via [`reap`].
fn spawn_bare(home: &TempDir, args: &[&str]) -> Daemon {
    Daemon::new(
        StdCommand::new(afkd_path())
            .current_dir(home.path())
            .envs(common::home_env(home.path()))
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

/// Sends `signum` to `child` — a best-effort `kill(2)` (e.g. `libc::SIGINT` /
/// `libc::SIGTERM` to drain the headless supervisor).
fn kill_with(child: &std::process::Child, signum: libc::c_int) {
    // SAFETY: `kill` with the just-spawned child's pid and a valid signal number.
    unsafe {
        libc::kill(child.id() as libc::pid_t, signum);
    }
}

/// Polls for `path` to exist, up to `budget`. Returns whether it appeared.
fn wait_path(path: &Path, budget: Duration) -> bool {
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

/// Waits for `child` to exit within `budget`, collecting its output; SIGKILL + panic
/// if it does not, so a stuck supervisor fails loudly instead of hanging the suite.
fn reap(child: Daemon, budget: Duration) -> std::process::Output {
    let child = Daemon::into_child(child);
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    if let Ok(res) = rx.recv_timeout(budget) {
        res.expect("collect child output")
    } else {
        let _ = StdCommand::new("kill")
            .arg("-9")
            .arg(pid.to_string())
            .status();
        panic!("afkd (pid {pid}) did not exit within {budget:?}");
    }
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
    // Plant the `skills/` tier by hand and remove it again, so the probe below shows that
    // the second daemon writes no skills tier when it is absent, and that the live daemon
    // does not recreate it (ADR-0062 §13).
    let skills = config_dir_in(home.path()).join("skills");
    std::fs::create_dir_all(&skills).expect("plant the tier by hand");
    std::fs::remove_dir_all(&skills).expect("remove it again");
    // The second must refuse rather than start a rival supervisor.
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
    // The lock is taken BEFORE `bootstrap_home`, so a refused second `afkd` mutates
    // NOTHING under the config dir: it never recreates the `skills/` tier removed above.
    // Bootstrap-then-lock would let the second's bootstrap recreate it.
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
    // A bare `afkd` with an EMPTY home bootstraps `~/.config/afkd/` (ADR-0020, ADR-0075) and then
    // supervises the seeded `welcome` service headlessly; a SIGINT drains it (exit 0).
    let home = empty_home();
    let child = spawn_bare(&home, &[]);
    // Bootstrap seeds the default config before the supervisor arms.
    let seeded = wait_path(
        &config_dir_in(home.path()).join("daemon.afk"),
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
        "a bare run seeds ~/.config/afkd/daemon.afk; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "SIGINT drains the seeded run → exit 0"
    );
    // The status file outlives the daemon by design (ADR-0059) — `afk status` crosses
    // it against the run-lock to report "not running". A clean drain stamps the exit
    // into it, so a raw read of the dead daemon's file is self-describing rather than
    // frozen mid-state with a live-looking pid. Read the post-drain file and prove the
    // `run_headless` join→map→mark_exited wiring stamped a graceful, non-zero exit.
    let status = std::fs::read_to_string(state_dir_in(home.path()).join("status.json"))
        .expect("the status snapshot survives the drain");
    // Parse the pretty-printed file structurally rather than scraping compact
    // substrings — a real end-to-end consumer reading the on-disk snapshot, and
    // formatting-proof (the file is written with `to_string_pretty`).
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
    // ADR-0075: the retired dotfolder is created nowhere, and the daemon's own state
    // landed in its XDG home rather than beside the config.
    assert!(
        !home.path().join(".afkd").exists(),
        "the retired dotfolder is created nowhere"
    );
    assert!(
        state_dir_in(home.path()).join("lock").is_file(),
        "the run lock lands in the state dir"
    );
}

// --- validate and doctor (ADR-0010, ADR-0014): load + construct, then report ---
//
// `validate` drives the SAME load + `build_services` path `run` reaches, minus the
// supervisor: it constructs the runtime, discards it, and reports. `doctor` shares that
// front half (an invalid config short-circuits to the same card, exit 1), then reports
// host readiness (exit 3 when the host is not ready).

#[test]
fn validate_and_doctor_return_without_polling() {
    // The load-bearing property: each is `run` MINUS the supervisor, so neither may block
    // in the polling loop. Both run on a config with an interval service under a short
    // budget — a `run` would block here until interrupted, and assert_cmd kills the child
    // and fails the assert when the budget runs out.
    let home = home_with_config(VALID);
    for verb in ["validate", "doctor"] {
        cmd_with_home(&home)
            .arg(verb)
            .timeout(Duration::from_secs(5))
            .assert()
            .code(0);
    }
}

#[test]
fn doctor_short_circuits_an_invalid_config_through_the_card() {
    // An unknown service kind is a load error: `doctor`'s front-half is `validate`'s, so it
    // surfaces the SAME §18.1 findings `validate` produces and exits 1 — it never reaches
    // the readiness pass (ADR-0014 §3). Both run with an empty `PATH`, which would fail a
    // probe: the exit is 1 (config), not 3 (host), and the output is byte-for-byte
    // `validate`'s on the same file.
    let home = home_with_config(
        r#"import "afkd"

s :: service(bogus) {
  on_run proc(run: afkd.Run) {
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
        stderr.contains("daemon.afk:3:14: error: unknown service kind \"bogus\""),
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
fn doctor_prints_no_lint_finding() {
    // A config that is VALID but breaks a lint rule (an agent on a model afkd does not know)
    // prints the host readiness section and no finding: a guess is `afk lint`'s, not
    // `doctor`'s. The `claude` agent declares a `claude` executable probe, so running under
    // an empty PATH fails it (exit 3) and the host section is non-trivial.
    //
    // The claim is about both streams, so it is proven on ONE combined stream: this spawns
    // `/bin/sh -c '<bin> doctor 2>&1'` to fold stderr into stdout; the child inherits the
    // empty PATH (the shell is found by its absolute path, not PATH).
    let home = home_with_config(
        r#"import "afkd"; import "svc:interval"; import "ai:claude"

bot :: agent(claude) {
  model "gpt-5"
}

s :: service(interval) {
  every 1s
  jail unconfined
  on_run proc(run: afkd.Run) {
    _ = ask bot("x")
  }
}
"#,
    );
    let empty = TempDir::new().expect("tempdir for an empty PATH");
    let bin = afk_path();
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
    assert!(
        combined.contains("claude"),
        "the claude host row prints: {combined}"
    );
    assert!(
        !combined.contains("warning") && !combined.contains("gpt-5"),
        "no lint finding prints: {combined}"
    );
    // Still no config verdict under `doctor` (that block is `validate`'s).
    assert!(
        !combined.contains(": valid"),
        "no config verdict: {combined}"
    );
}

/// How many of `doctor`'s check lines are a `jail` row: `✓ jail …` or `✗ jail …`,
/// not the verdict line that names a failed one.
fn sandbox_rows(checks: &str) -> usize {
    checks
        .lines()
        .filter(|line| line.split_whitespace().nth(1) == Some("jail"))
        .count()
}

#[test]
fn doctor_reads_a_package_local_jail_setting_exactly_as_the_qualified_one() {
    // `doctor`'s readiness probe resolves each service's jail against a registry keyed on
    // the **qualified** identity, so the name is resolved at load and both spellings name the
    // same policy. A bare package-local reference that found nothing would have `doctor`
    // report that the config needs no confinement backend at all (`0 of 0`), green-lighting
    // a service whose confined run could not start.
    //
    // Asserted as a PARITY test over one fixture rather than two hand-written expected
    // strings: the two configs differ only in where the service sits and so how its
    // `jail` setting spells the policy — bare `scratch` inside package `ops`, qualified
    // `ops.scratch` from `main` — so every check line `doctor` prints, and its exit code,
    // must be byte-identical, whatever this host's confinement backend answers. The
    // `work_dir` sits under the bound path, so no reference §8.2 warning leaks a temp path
    // into the compared lines.
    let doctor_output = |package_local: bool| -> (Option<i32>, String) {
        let home = TempDir::new().expect("tempdir");
        let root = home.path().display();
        let scratch = format!(
            r#"scratch :: jail {{
  network    []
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
  jail     {reference}

  on_run proc(run: afkd.Run) {{
    $ true
  }}
}}
"#
            )
        };
        if package_local {
            write_sibling(home.path(), "daemon.afk", "\n\nimport \"ops\"\n");
            write_sibling(
                home.path(),
                "ops/ops.afk",
                &format!(
                    "import \"afkd\"; import \"svc:interval\"\n\n{scratch}\n{}",
                    writer("scratch")
                ),
            );
        } else {
            write_sibling(
                home.path(),
                "daemon.afk",
                &format!(
                    "import \"afkd\"; import \"svc:interval\"\n\nimport \"ops\"\n\n{}",
                    writer("ops.scratch")
                ),
            );
            write_sibling(home.path(), "ops/ops.afk", &format!("\n\n{scratch}"));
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
            .filter(|l| l.contains("jail") || l.contains("ready"))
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
    // …and the shared reading is a real check, not a shared blind spot where no jail
    // row is printed: one jail row beside the memory row every report ends with. The
    // *verdict* is left to the host's backend (`2 of 2` here, `1 of 2` where nothing can
    // confine); what this pins is that the bare reference is probed at all, under the
    // policy's resolved identity.
    assert_eq!(
        sandbox_rows(&bare_checks),
        1,
        "the bare reference must be probed: {bare_checks}"
    );
    assert!(bare_checks.contains("of 2 checks"), "{bare_checks}");
    assert!(
        bare_checks.contains("jail") && bare_checks.contains("ops.scratch"),
        "the row names the resolved policy: {bare_checks}"
    );
}

#[test]
fn doctor_probes_a_jailed_block_exactly_as_the_jail_setting() {
    // `doctor` and the run-time confiner selection find a service's jail in v2 code too:
    // a walk that read only v1 `in_sandbox` steps would read a service confined only by
    // `jailed` as needing no backend (`0 of 0`), and its confined spawns would fail
    // closed at run time.
    //
    // A PARITY test, built like the package-local one above: the two configs differ only
    // in how the service applies `scratch` — the `jail` setting, or a `jailed scratch`
    // block after an unconfined command — so every check line `doctor`
    // prints, and its exit code, must be identical whatever this host's backend answers.
    let doctor_output = |scoped: bool| -> (Option<i32>, String) {
        let home = TempDir::new().expect("tempdir");
        let root = home.path().display();
        let (setting, body) = if scoped {
            (
                "",
                "$ echo \"before — ünïcode\"\n    jailed scratch {\n      $ printf 'a\\nb' > out.txt\n    }",
            )
        } else {
            ("  jail     scratch\n", "$ printf 'a\\nb' > out.txt")
        };
        write_sibling(
            home.path(),
            "daemon.afk",
            &format!(
                r#"import "afkd"; import "svc:interval"

scratch :: jail {{
  network    []
  read_write [ "{root}/out" ]
  read_only  [ "/usr", "/etc" ]
}}

writer :: service(interval) {{
  every 1h

  work_dir "{root}/out"
{setting}
  on_run proc(run: afkd.Run) {{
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
            .filter(|l| l.contains("jail") || l.contains("ready"))
            .collect::<Vec<_>>()
            .join("\n");
        (output.status.code(), checks)
    };

    let (scoped_code, scoped_checks) = doctor_output(true);
    let (setting_code, setting_checks) = doctor_output(false);
    assert_eq!(
        scoped_checks, setting_checks,
        "a `jailed` block and the `jail` setting must read alike"
    );
    assert_eq!(scoped_code, setting_code);
    // …and the shared reading is a real check, not a shared blind spot where no jail
    // row is printed.
    assert_eq!(
        sandbox_rows(&scoped_checks),
        1,
        "the `jailed` block must be probed: {scoped_checks}"
    );
    assert!(scoped_checks.contains("of 2 checks"), "{scoped_checks}");
    assert!(
        scoped_checks.contains("jail") && scoped_checks.contains("scratch"),
        "the row names the policy: {scoped_checks}"
    );
}

/// The three shipped examples that define the `repo_only` jail: the tour, and the
/// jail and constants lessons.
const SANDBOX_EXAMPLES: [&str; 3] = [
    "tour/daemon.afk",
    "gallery/06-jail/daemon.afk",
    "gallery/24-constants/daemon.afk",
];

#[test]
fn doctor_confines_the_shipped_example_sandboxes() {
    // Each composes the scratch dir every jail binds (reference §8.1) against the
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
            .find(|l| l.contains("jail") && l.contains("repo_only"))
            .unwrap_or_else(|| panic!("{file}: a row for repo_only: {combined}"))
            .to_owned();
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

/// A `daemon.afk` declaring a `claude` agent `bot` that names `skills`, and a service
/// `discuss` sending to it, rooted at `root` so a skill planted under `<root>/.afkd/skills/`
/// resolves from the project tier.
fn skills_config(root: &Path, skills: &[&str]) -> String {
    let skills = skills
        .iter()
        .map(|skill| format!("\"{skill}\""))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        r#"import "afkd"; import "svc:interval"; import "ai:claude"

bot :: agent(claude) {{ skills [ {skills} ] }}

discuss :: service(interval) {{
  every    1s
  work_dir "{root}"
  jail     unconfined

  on_run proc(_run: afkd.Run) {{
    _ = ask bot("x")
  }}
}}
"#,
        root = root.display(),
    )
}

/// A controlled home whose `daemon.afk` is [`skills_config`] over `skills`, rooted at the
/// home itself, so a skill planted with [`plant_skill`] resolves from
/// `<home>/.config/afkd/skills/<name>/`. Parameterized on the names so the same fixture
/// drives a typo and its correct spelling.
fn home_declaring_skills(skills: &[&str]) -> TempDir {
    let home = TempDir::new().expect("tempdir");
    write_sibling(
        home.path(),
        "daemon.afk",
        &skills_config(home.path(), skills),
    );
    home
}

/// Plants an override skill `<name>` under `<home>/.config/afkd/skills/<name>/` declaring
/// `requires-executables: [<exe>]` (ADR-0044). Only the manifest frontmatter is
/// written — `doctor` reads the declaration, no `.py` is needed.
fn plant_skill(home: &TempDir, name: &str, exe: &str) {
    plant_skill_manifest(
        home,
        name,
        &format!("---\nname: {name}\nrequires-executables: [{exe}]\n---\n"),
    );
}

/// Plants an override skill `<name>` under `<home>/.config/afkd/skills/<name>/` whose
/// `SKILL.md` is `text` as given.
fn plant_skill_manifest(home: &TempDir, name: &str, text: &str) {
    let skill = config_dir_in(home.path()).join("skills").join(name);
    std::fs::create_dir_all(&skill).expect("mk skill dir");
    std::fs::write(skill.join("SKILL.md"), text).expect("write SKILL.md");
}

/// Installs a plugin under `home`'s plugins root at its install name `plugin` (such as
/// `@local/inbox`), carrying `skills`, and declaring `requires-executables: [<exe>]` on each
/// (ADR-0044, ADR-0082). A proto 2 `conf-pack` shape, because a skill is data:
/// the shape rules that gate `exec` do not apply, and the shape with no executable is the
/// one that proves it. Its skills are named `<plugin>/<skill>` (reference §7.2).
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
fn lint_finds_only_a_skill_nothing_supplies() {
    // ADR-0017 §5, ADR-0082: the load may not stat, so a skill name no installed
    // plugin carries is an `unknown-skill` finding of `afk lint`, never an error, since a
    // skills root on the running host may still hold it, placed at the name in the list.
    // `validate` prints none of it: its stderr is byte-empty either way. The suppression set
    // is an EXACT inventory, not a prefix rule: a plugin's skill named by its bare leaf
    // (`telegram`) is found though `@afkd/telegram` is installed, a typo in the leaf
    // (`triag`) is found though `@local/inbox` is installed, and so is a name whose plugin is
    // not installed at all, while two plugin-supplied names stay clean together.
    let warning = |name: &str| {
        format!("warning: unknown-skill: skill \"{name}\" is not provided by an installed plugin")
    };
    let bare = format!("daemon.afk:3:33: {}", warning("telegram"));
    for (skills, plugin, expected) in [
        (&["telegram"][..], true, Some(bare)),
        (
            &["@afkd/telegram/telegram", "@local/inbox/triage"],
            true,
            None,
        ),
        (
            &["@local/inbox/triag"],
            true,
            Some(warning("@local/inbox/triag")),
        ),
        (
            &["@local/outbox/triage"],
            true,
            Some(warning("@local/outbox/triage")),
        ),
    ] {
        let home = home_declaring_skills(skills);
        if plugin {
            install_plugin_with_skills(&home, "@local/inbox", &["triage"], "git");
            plant_telegram_plugin(home.path());
        }
        cmd_with_home(&home)
            .arg("validate")
            .assert()
            .code(0)
            .stdout(predicate::str::contains(": valid"))
            .stderr("");
        let out = cmd_with_home(&home)
            .arg("lint")
            .assert()
            .code(i32::from(expected.is_some()));
        let stderr = String::from_utf8_lossy(&out.get_output().stderr);
        match expected {
            Some(warning) => assert!(
                stderr.contains(&warning) && stderr.contains("note: afk doctor also looks in"),
                "{skills:?}: no {warning:?} with its note in:\n{stderr}"
            ),
            None => assert_eq!(stderr, "", "{skills:?}: a supplied name is clean"),
        }
    }
}

#[test]
fn doctor_passes_a_skill_supplied_only_by_a_skills_root() {
    // End to end: a name no installed plugin carries but a physical skills root DOES. `afk lint`
    // finds it (the load may not stat, so it cannot know better) while `validate` passes it
    // silently and `doctor`, which may stat, passes it: an operator whose skills live in
    // `~/.config/afkd/skills` is nudged, never blocked.
    let home = home_declaring_skills(&["team/helper"]);
    plant_skill(&home, "team/helper", "git");
    let bin = bin_dir_with_stubs(&["claude", "git"]);
    cmd_with_home(&home)
        .arg("validate")
        .assert()
        .code(0)
        .stdout(predicate::str::contains(": valid"))
        .stderr("");
    cmd_with_home(&home)
        .arg("lint")
        .assert()
        .code(1)
        .stderr(predicate::str::contains(
            "warning: unknown-skill: skill \"team/helper\" is not provided",
        ));
    cmd_with_home(&home)
        .env("PATH", bin.path())
        .arg("doctor")
        .assert()
        .code(0)
        .stdout(predicate::str::contains("✓ skill"))
        .stdout(predicate::str::contains("team/helper"))
        .stdout(predicate::str::contains("found at"))
        .stdout(predicate::str::contains("✓ ready — 4 of 4 checks passed"));
}

#[test]
fn doctor_reads_skill_executables_only_inside_the_frontmatter_fence() {
    // End to end: `doctor` probes the executables a skill's frontmatter declares and nothing
    // else. A `---` inside a frontmatter value does not end the block, so the `git` declared
    // after it is probed; a skill with no frontmatter whose prose mentions the key declares
    // nothing and is not a malformed manifest.
    let fenced = "---\nname: team/helper\ndescription: run it --- then stop\n\
                  requires-executables: [git]\n---\n\n# Helper\n\nTags a release.\n";
    let unfenced = "# Helper\n\nThis skill shells out a lot.\n\
                    requires-executables: python3 and git, see below\n\n## Usage\n\n\
                    ---\n\nRun `release.py` from the repo root.\n";
    let bin = bin_dir_with_stubs(&["claude", "git"]);
    for (manifest, git_row, ready) in [
        (fenced, true, "✓ ready — 4 of 4 checks passed"),
        (unfenced, false, "✓ ready — 3 of 3 checks passed"),
    ] {
        let home = home_declaring_skills(&["team/helper"]);
        plant_skill_manifest(&home, "team/helper", manifest);
        let out = cmd_with_home(&home)
            .env("PATH", bin.path())
            .arg("doctor")
            .assert()
            .code(0)
            .stdout(predicate::str::contains(ready));
        let stdout = String::from_utf8_lossy(&out.get_output().stdout);
        let stderr = String::from_utf8_lossy(&out.get_output().stderr);
        assert_eq!(
            stdout.contains("✓ git"),
            git_row,
            "{manifest:?}: the git row in:\n{stdout}"
        );
        assert!(
            !stdout.contains("inline list") && !stderr.contains("inline list"),
            "{manifest:?}: a malformed-manifest problem in:\n{stdout}{stderr}"
        );
    }
}

#[test]
fn trace_renders_a_run_by_path_and_by_service_run() {
    // ADR-0068 §5, ADR-0075: `afk trace` renders a past run's tree to
    // stdout with NO daemon and NO socket, from the committed fixture named two ways — as a
    // file path, which needs no anchor at all (`cmd_in` removes every one), and as
    // `<service>/<run>` under the **state** directory's `runs/`, planted beneath a
    // packaged, non-ASCII service name where the run writer would have minted it. The
    // run prints as the narration tree it wrote — the root, the proc, its two commands and
    // the failing one's `✗` line beneath it — and exit is 0 (a run's own failures are not
    // the tool's).
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("trace")
        .join("trace.jsonl");
    let home = empty_home();
    let run = "räumungsort.bänke/260819-013510-card-wxw3zjrN-1";
    let run_dir = state_dir_in(home.path()).join("runs").join(run);
    std::fs::create_dir_all(&run_dir).expect("mk the run dir under the state dir");
    std::fs::copy(&fixture, run_dir.join("trace.jsonl")).expect("plant the trace fixture");

    for (leg, mut cmd, target) in [
        (
            "by path",
            cmd_in(&empty_dir()),
            fixture.display().to_string(),
        ),
        ("by service/run", cmd_with_home(&home), run.to_owned()),
    ] {
        let out = cmd.arg("trace").arg(&target).assert().code(0);
        let stdout = String::from_utf8_lossy(&out.get_output().stdout);
        assert_eq!(
            stdout,
            "on_run\n  nightly\n    $ echo hi\n    $ false\n      ✗ false failed: exit status 1\n",
            "{leg}"
        );
    }
}

/// The committed `trace.jsonl` fixture's text: one ended run, whose tree prints as
/// [`FIXTURE_TREE`].
fn trace_fixture_body() -> String {
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("trace")
        .join("trace.jsonl");
    std::fs::read_to_string(fixture).expect("read the trace fixture")
}

/// What `afk trace` prints for the fixture run, below any line naming it.
const FIXTURE_TREE: &str =
    "on_run\n  nightly\n    $ echo hi\n    $ false\n      ✗ false failed: exit status 1\n";

/// Writes `body` as the `trace.jsonl` of the run `<service>/<run>` under the runs base `runs`.
fn plant_trace_run(runs: &Path, pair: &str, body: &str) {
    let dir = runs.join(pair);
    std::fs::create_dir_all(&dir).expect("mk the run dir");
    std::fs::write(dir.join("trace.jsonl"), body).expect("plant the trace");
}

/// Runs `afk trace arg` against `home`, with `TMPDIR` pinned to `tmp`, an empty dir, so the live
/// runs base is not the host's `/tmp/afkd/runs`. Returns the finished assertion.
fn trace_in(home: &TempDir, tmp: &TempDir, arg: &str) -> assert_cmd::assert::Assert {
    cmd_with_home(home)
        .env("TMPDIR", tmp.path())
        .arg("trace")
        .arg(arg)
        .assert()
}

#[test]
fn trace_given_a_service_alone_renders_its_newest_run_named_on_its_first_line() {
    // A service alone picks its newest run, its first line names the run as the
    // `<service>/<run>` that goes back into `afk trace`, and a run with no end, here in the
    // live base, comes before every ended one.
    let body = trace_fixture_body();
    let home = empty_home();
    let tmp = empty_dir();
    let runs = state_dir_in(home.path()).join("runs");
    plant_trace_run(
        &runs,
        "harbor.build_service/261001-090000-card-aaaaaaaa-1",
        &body,
    );
    let newer = "harbor.build_service/261001-100000-card-bbbbbbbb-1";
    plant_trace_run(&runs, newer, &body);

    let out = trace_in(&home, &tmp, "harbor.build_service").code(0);
    let stdout = String::from_utf8_lossy(&out.get_output().stdout);
    assert_eq!(stdout, format!("{newer}\n{FIXTURE_TREE}"));

    let pair = stdout.lines().next().expect("a first line");
    let out = trace_in(&home, &tmp, pair).code(0);
    assert_eq!(
        String::from_utf8_lossy(&out.get_output().stdout),
        FIXTURE_TREE
    );

    let unended = "harbor.build_service/261001-080000-card-cccccccc-1";
    // The fixture's first four lines: began, both opens and the first command's close.
    let began = body.lines().take(4).collect::<Vec<_>>().join("\n") + "\n";
    plant_trace_run(&tmp.path().join("afkd").join("runs"), unended, &began);
    let out = trace_in(&home, &tmp, "harbor.build_service").code(0);
    assert_eq!(
        String::from_utf8_lossy(&out.get_output().stdout),
        format!("{unended}\non_run\n  nightly\n    $ echo hi\n")
    );
}

#[test]
fn trace_given_a_service_with_no_runs_says_so_and_shows_the_pair_form() {
    let home = empty_home();
    let tmp = empty_dir();
    plant_trace_run(
        &state_dir_in(home.path()).join("runs"),
        "harbor.build_service/261001-100000-card-bbbbbbbb-1",
        &trace_fixture_body(),
    );
    trace_in(&home, &tmp, "wharf.build_service")
        .code(1)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains(
            "no runs recorded for wharf.build_service",
        ))
        .stderr(predicate::str::contains("<service>/<run>"));
}

#[test]
fn trace_given_a_misspelt_service_names_the_closest_with_runs() {
    let home = empty_home();
    let tmp = empty_dir();
    plant_trace_run(
        &state_dir_in(home.path()).join("runs"),
        "harbor.build_service/261001-100000-card-bbbbbbbb-1",
        &trace_fixture_body(),
    );
    trace_in(&home, &tmp, "harbor.build_servic")
        .code(1)
        .stderr(predicate::str::contains(
            "did you mean harbor.build_service?",
        ));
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

// --- colour: decided by the stream, not by `$TERM` --------------------------
//
// `termcolor`'s `ColorChoice::Auto` consults `TERM`/`NO_COLOR` and leaves tty
// detection to the caller, so the renderer gates each stream on its own
// `is_terminal()`. The locks below: a redirect is plain whatever `TERM` says (and
// byte-identical either way), a real terminal still gets colour, `NO_COLOR` still
// suppresses it there, and the two streams are decided independently. The pty tests
// reuse the [`PtyMaster`] scaffolding of the run-mode section below and `common::open_pty` —
// they want a tty-shaped fd, not a *controlling* terminal, so no `pre_exec` hook.

/// An ESC byte: the presence of any is the presence of an ANSI escape sequence.
const ESC: u8 = 0x1b;

/// Runs `args` twice against the same `home` — once with `TERM` set, once with it
/// removed, `NO_COLOR` removed from both — and asserts the captured stdout/stderr are
/// byte-identical and escape-free. `TERM` set with `NO_COLOR` unset is precisely the
/// configuration that would write escapes into a pipe if colour followed `TERM`; the same `home`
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
fn piped_output_is_byte_identical_with_and_without_term() {
    // `afk doctor > f` from a shell with `TERM` set must produce a file with no ANSI
    // escapes; assert_cmd gives the child a pipe, so this *is* the redirect. `doctor` on a
    // clean interval-only config (zero probes, exit 0) is the stdout half; `validate` on an
    // invalid one (its §18.1 finding on stderr, the `✗ invalid` verdict on stdout, whose
    // glyph is coloured on a terminal) is the stderr half.
    for (config, verb, code) in [(VALID, "doctor", 0), (INVALID, "validate", 1)] {
        assert_piped_output_ignores_term(&home_with_config(config), &[verb], code);
    }
    // A script's type error and `afk fmt`'s syntax errors, each a §18.1 diagnostic on stderr.
    for (args, code) in [(&["typed.afk"][..], 1), (&["fmt", "broken.afk"], 1)] {
        assert_piped_output_ignores_term(&diagnostic_home(), args, code);
    }
}

/// Spawns `afk validate` with `HOME`/CWD at `home`, **stdout on a pty slave** and
/// **stderr on an ordinary pipe** — the mixed shape that proves the two streams are
/// decided from their own handles. `NO_COLOR` is removed, then `env` is applied on top.
/// The parent's copy of the slave fd is dropped with the `Command`, so a post-exit drain
/// of the master reaches end-of-stream instead of blocking forever.
fn spawn_validate_with_stdout_on_pty(home: &TempDir, env: &[(&str, &str)]) -> (Daemon, PtyMaster) {
    // Both ends are close-on-exec from the start, so a child another test spawns meanwhile
    // never holds the slave open; the child's stdout is a `dup2` of it, which does not carry
    // the flag.
    let (master, slave) = common::open_pty(None);
    let mut cmd = StdCommand::new(afk_path());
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
    let child = Daemon::new(cmd.spawn().expect("spawn afk validate"));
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
    // verdict's `✗` on stdout; the §18.1 finding on the piped stderr stays plain text, so
    // the escape-free stderr is the piped half.
    let home = home_with_invalid_config();
    let (child, master) = spawn_validate_with_stdout_on_pty(&home, &[("TERM", "xterm")]);
    let out = Daemon::into_child(child)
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
    let out = Daemon::into_child(child)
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

/// A script whose type error carries a note and a hint.
const TYPE_ERROR_SCRIPT: &str =
    "import \"std:io\"\n\nmain :: proc(args: list[str]) {\n  f := 1\n  io.println(f)\n}\n";

/// A script beside a service, which it skips, an `afk lint` finding; it prints on stdout only.
const SKIPPING_SCRIPT: &str = "import \"afkd\"; import \"std:io\"; import \"svc:manual\"\n\nhello :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    $ true\n  }\n}\n\nmain :: proc(args: list[str]) {\n  io.println(\"日本 ✓\")\n}\n";

/// A file `afk fmt` refuses: a dangling operator, then an unterminated string with a hint.
const SYNTAX_ERRORS: &str = "x :: 1 +\ny :: \"媒体 open\n";

/// A lane nothing can run on, an `afk lint` finding with a note and a hint.
const PAUSED_LANE: &str = "stray_lane :: queue { capacity 0 }\n";

/// Each command that prints a diagnostic, run in a fresh [`diagnostic_home`]: its arguments,
/// its exit code, and the styled runs a colour terminal gets on its stderr.
const DIAGNOSTIC_RUNS: [(&[&str], i32, &[&str]); 5] = [
    (&["validate", "bad.afk"], 1, &[BOLD_ERROR, BOLD_LOCATION]),
    (&["typed.afk"], 1, &[BOLD_ERROR, BOLD_NOTE, BOLD_HINT]),
    (&["lint", "skip/clash.afk"], 1, &[BOLD_WARNING]),
    (&["fmt", "broken.afk"], 1, &[BOLD_ERROR, BOLD_HINT]),
    (
        &["lint", "lane/stray.afk"],
        1,
        &[BOLD_WARNING, BOLD_NOTE, BOLD_HINT],
    ),
];

/// `error:` in bold red, as a terminal gets it.
const BOLD_ERROR: &str = "\x1b[0m\x1b[1m\x1b[31merror:\x1b[0m";

/// `warning:` in bold yellow.
const BOLD_WARNING: &str = "\x1b[0m\x1b[1m\x1b[33mwarning:\x1b[0m";

/// `note:` in bold blue.
const BOLD_NOTE: &str = "\x1b[0m\x1b[1m\x1b[34mnote:\x1b[0m";

/// `hint:` in bold green.
const BOLD_HINT: &str = "\x1b[0m\x1b[1m\x1b[32mhint:\x1b[0m";

/// `bad.afk`'s location in bold.
const BOLD_LOCATION: &str = "\x1b[0m\x1b[1mbad.afk:3:1\x1b[0m";

/// A home whose daemon config is [`VALID`], with the files [`DIAGNOSTIC_RUNS`] name beside it.
/// Each file `afk lint` reads sits in a directory of its own, since a daemon config's load
/// reads every file beside its entry.
fn diagnostic_home() -> TempDir {
    let home = home_with_config(VALID);
    for (name, text) in [
        ("bad.afk", INVALID),
        ("typed.afk", TYPE_ERROR_SCRIPT),
        ("skip/clash.afk", SKIPPING_SCRIPT),
        ("broken.afk", SYNTAX_ERRORS),
        ("lane/stray.afk", PAUSED_LANE),
    ] {
        let path = home.path().join(name);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("mk the case's dir");
        std::fs::write(path, text).expect("write the case's file");
    }
    home
}

#[test]
fn diagnostics_are_coloured_on_a_tty_stderr() {
    for (args, code, styled) in DIAGNOSTIC_RUNS {
        let home = diagnostic_home();
        let run = common::run_with_stderr_on_pty_with_env(home.path(), args, &[("TERM", "xterm")]);
        let raw = String::from_utf8_lossy(&run.raw);
        assert_eq!(run.code, Some(code), "{args:?}: raw={raw:?}");
        for want in styled {
            assert!(raw.contains(want), "{args:?}: no {want:?} in raw={raw:?}");
        }
    }
}

#[test]
fn diagnostics_stay_plain_on_a_dumb_or_no_color_tty() {
    // The bytes a terminal that takes no colour gets are the pipe's, but for the terminal's
    // own `\n` → `\r\n`.
    for (args, code, _) in DIAGNOSTIC_RUNS {
        let piped = common::run_subcommand_args_with_env(
            diagnostic_home().path(),
            args,
            &[("TERM", "xterm")],
        );
        assert_eq!(piped.status.code(), Some(code), "{args:?}");
        let piped = String::from_utf8_lossy(&piped.stderr).into_owned();
        assert!(!piped.contains('\x1b'), "{args:?}: piped={piped:?}");
        for env in [
            &[("TERM", "dumb")][..],
            &[("TERM", "xterm"), ("NO_COLOR", "1")],
        ] {
            let run = common::run_with_stderr_on_pty_with_env(diagnostic_home().path(), args, env);
            let raw = String::from_utf8_lossy(&run.raw).replace("\r\n", "\n");
            assert_eq!(run.code, Some(code), "{args:?} {env:?}: raw={raw:?}");
            assert_eq!(raw, piped, "{args:?} {env:?}");
        }
    }
}

// --- run mode: supervised run + shutdown -----------------------------------
//
// A bare `afkd` blocks in the headless supervisor until a signal drains it: a first
// SIGINT/SIGTERM drains gracefully (exit 0), and a second SIGINT forces the quit
// (`kill_all` on the child process groups, exit 130). The harness spawns via
// [`spawn_bare`] and drives shutdown with [`kill_with`], synchronizing on on-disk
// markers ([`wait_path`]) rather than fixed sleeps. Timings are generous to stay
// robust on a loaded machine. (The live dashboard's `q`/`q`,`q`,`y` quit keys are the
// `afk top` client's front-end for the same supervisor contract, ADR-0060 [D3].)

/// The **master** of a pseudo-terminal whose slave is handed to a spawned child as a
/// tty-shaped fd (e.g. its stderr, so colour auto-detection sees a terminal). Reading it
/// drains whatever the child wrote to its slave.
struct PtyMaster {
    fd: OwnedFd,
}

impl PtyMaster {
    /// Drains the master and returns the bytes the child wrote to its slave, through
    /// [`common::drain_exited_pty`]. Once the last slave fd is closed a Linux master read
    /// yields the buffered bytes and *then* fails with `EIO` rather than returning `0`, and
    /// both end the drain. A process that still holds the slave cannot keep it waiting past
    /// the helper's bound, so call it only after the child has exited.
    fn read_all(&self) -> Vec<u8> {
        let mut out = Vec::new();
        common::drain_exited_pty(self.fd.as_fd(), |bytes| out.extend_from_slice(bytes));
        out
    }
}

/// Whether a process by pid is still alive (`kill -0` succeeds). A reaped/dead pid
/// returns false. The forced-quit tests read it to show no orphan child survives.
fn pid_alive(pid: i32) -> bool {
    StdCommand::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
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
    // `e2e_plugin_hooks`' `afkd_stop_mid_step_lets_the_claimed_run_land_and_on_done_move_the_card`;
    // that a drain also runs each service's `on_stop` is `e2e_lifecycle`'s
    // `one_interrupt_runs_every_services_on_stop_once`.)
    let home = home_with_config(
        r#"import "afkd"; import "svc:interval"

worker :: service(interval) {
  every 200ms

  on_run proc(run: afkd.Run) {
    match sh("test ! -f started.marker") {
      Ok(_) => {
        $ touch started.marker; sleep 1
        $ touch finished.marker
      }
      Err(_) => { }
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
        r#"import "afkd"; import "svc:interval"

worker :: service(interval) {
  every 200ms

  on_run proc(run: afkd.Run) {
    match sh("test ! -f started.marker") {
      Ok(_) => {
        $ touch started.marker
        $ echo $$ > child.pid; exec sleep 30
      }
      Err(_) => { }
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

// --- run mode: a configuration fault renders validate's card (exit 1) --------

#[test]
fn run_and_validate_render_the_identical_card_for_a_trigger_fault() {
    // A trigger (webhook) missing its required `secret` is a load fault, and
    // `run_mode` validates up front, so a headless `afkd` run and `afk validate` render
    // byte-for-byte the SAME findings — stdout, stderr, and exit code all equal.
    let home = home_with_config(
        r#"import "afkd"; import "svc:webhook"

s :: service(webhook) {
  on_run proc(run: afkd.Run, request: webhook.Request) {
    $ true
  }
}
"#,
    );
    let run = daemon_with_home(&home).assert().code(1);
    let validate = cmd_with_home(&home).arg("validate").assert().code(1);
    let r = run.get_output();
    let v = validate.get_output();
    assert_eq!(r.stdout, v.stdout, "run and `validate` stdout must match");
    assert_eq!(r.stderr, v.stderr, "run and `validate` stderr must match");
    let stderr = String::from_utf8_lossy(&r.stderr);
    assert!(
        stderr.contains(
            "daemon.afk:3:1: error: missing required setting \"secret\" for service(webhook)"
        ),
        "the trigger fault is reported: {stderr}"
    );
}

#[test]
fn validate_names_a_renamed_trigger_key_as_the_config_wrote_it() {
    // The lowering renames a webhook's `secret` to `id` and an fswatch's `match` to `glob`;
    // every finding on those settings, `validate`'s and `afk lint`'s, still
    // names the key the config wrote.
    // The message after the `daemon.afk:<line>` location never holds the lowered key as a
    // word, so a reader is never sent looking for a setting the config does not have.
    let webhook = |secret: &str| {
        format!(
            "import \"afkd\"; import \"svc:webhook\"\n\n// 配備 — deploys on a signed \
             push\ndeploy :: service(webhook) {{\n  secret {secret}\n  on_run proc(run: \
             afkd.Run, request: webhook.Request) {{\n    $ true\n  }}\n}}\n"
        )
    };
    let fswatch = "import \"afkd\"; import \"svc:fswatch\"\n\nwatch :: service(fswatch) \
                   {\n  paths \"docs\"\n  match \"文書/@{run:x}/*.md\"\n  on_run proc(run: \
                   afkd.Run, changes: list[str]) {\n    $ true\n  }\n}\n"
        .to_owned();
    for (config, verb, code, line, want, lowered) in [
        (
            webhook("\"\""),
            "validate",
            1,
            5,
            "Invalid webhook setting `secret`: setting `secret` must not be empty (an empty \
             secret is an open door any request runs)",
            "id",
        ),
        (
            fswatch,
            "validate",
            1,
            5,
            "error: match: the text \"文書/@{run:x}/*.md\"",
            "glob",
        ),
        (
            webhook("\"short-id\""),
            "lint",
            1,
            5,
            ":5:10: warning: short-webhook-secret: webhook secret is shorter than 32 characters",
            "id",
        ),
    ] {
        let home = home_with_config(&config);
        let out = cmd_with_home(&home).arg(verb).assert().code(code);
        let out = out.get_output();
        let output = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let finding = output
            .lines()
            .find(|l| l.contains(want))
            .unwrap_or_else(|| panic!("{want:?} in:\n{output}"));
        let (_, message) = finding
            .split_once(&format!("daemon.afk:{line}"))
            .unwrap_or_else(|| panic!("a daemon.afk:{line} location: {finding}"));
        assert!(
            !message
                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .any(|word| word == lowered),
            "`{lowered}` named in: {finding}"
        );
    }
}

// --- ADR-0020 §2 / ADR-0075: the default config is ~/.config/afkd/daemon.afk -----------

#[test]
fn no_path_validate_resolves_the_home_default_config() {
    // The load-bearing ADR-0020 §2 behaviour: with no `[PATH]`, `validate` resolves
    // `$HOME/.config/afkd/daemon.afk` — NOT a CWD-relative file. We seed the config under
    // a controlled home and run from an UNRELATED CWD, so a pass proves the default
    // came from `$HOME`, not the working directory. The confirmation echoes the full
    // resolved home path (and a stray CWD `daemon.afk` would be ignored), and a clean
    // config prints the verdict with nothing on stderr.
    let home = home_with_config(VALID);
    let elsewhere = empty_dir(); // a different CWD with no config of its own
    Command::cargo_bin("afk")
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
fn a_home_with_only_a_v1_afkd_conf_is_refused_naming_daemon_afk() {
    // reference §1.1, §12.2: afkd never reads a v1 `afkd.conf`. A home holding only one fails
    // every load with one error naming `daemon.afk` — `validate` and the daemon run alike,
    // and the run seeds no starter config in its place — and the file named outright is
    // refused by its name. Once `daemon.afk` exists it is the entry, and a leftover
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
    let entry = conf_dir.join("daemon.afk").display().to_string();
    let rows = |stderr: &str| stderr.lines().filter(|l| l.contains('✗')).count();

    // (a) `validate` on the default path, and (c) the daemon run: one row, naming
    // `daemon.afk`, and a stopped-early verdict.
    for verb in [Some("validate"), None] {
        let mut cmd = match verb {
            Some(verb) => {
                let mut cmd = cmd_with_home(&home);
                cmd.arg(verb);
                cmd
            }
            None => daemon_with_home(&home),
        };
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
            "Not a .afk config file: {}  → Name it with the .afk extension",
            v1.display()
        )),
        "{stderr}"
    );

    // (d) Nothing was seeded beside the v1 file.
    assert!(
        !conf_dir.join("daemon.afk").exists(),
        "no starter config was seeded beside afkd.conf"
    );

    std::fs::write(
        conf_dir.join("daemon.afk"),
        "#!/usr/bin/env afk\n// 監視\nimport \"afkd\"\nimport \"svc:manual\"\n\nhello :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    $ true\n  }\n}\n",
    )
    .expect("write daemon.afk");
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
fn validate_with_explicit_path_still_works_with_home_unset() {
    // `validate` does NOT bootstrap (read-only diagnostic), so an explicit `[PATH]`
    // needs no anchor: with every anchor removed the file is
    // read + validated verbatim (exit 0). This is `validate`'s read path — distinct
    // from `run`, which ALWAYS bootstraps and so requires a home even with an explicit
    // path (see `no_anchor_fails_exit_1_naming_the_directory`).
    let dir = dir_with(&[("other.afk", VALID)]);
    let explicit = dir.path().join("other.afk");
    let explicit_str = explicit.display().to_string();
    assert_eq!(explicit, PathBuf::from(&explicit_str)); // path round-trips as given
    Command::cargo_bin("afk")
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
        .stdout(predicate::str::contains("other.afk: valid"))
        // Nothing on stderr for a clean config.
        .stderr("");
}

#[test]
fn run_with_explicit_path_and_afkd_home_bootstraps_then_loads() {
    // ADR-0075: the `$HOME`-less escape hatch. With `$HOME` removed but
    // `$AFKD_HOME` set, `afkd` bootstraps THAT directory, then loads the explicit `[PATH]`.
    // The named file is service-less, so the run short-circuits to the no-service refusal
    // (exit 1) AFTER a successful bootstrap — proving both the seed and the load ran.
    let afkd_home = TempDir::new().expect("tempdir");
    let cfg = dir_with(&[("other.afk", NO_SERVICE)]);
    let explicit = cfg.path().join("other.afk").display().to_string();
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
    // The bootstrap seeded the `$AFKD_HOME` directory (config template present), flat:
    // the override is afkd's directory itself, so no dot-directory and no XDG leaf is
    // nested inside it, and neither the user `skills/` tier (ADR-0062 §13: it would only
    // ever be empty) nor the retired `skills_system` tier is created.
    assert!(
        afkd_home.path().join("daemon.afk").is_file(),
        "run seeded the $AFKD_HOME directory before loading the explicit path"
    );
    for absent in [".afkd", ".config", "skills", "skills_system"] {
        assert!(
            !afkd_home.path().join(absent).exists(),
            "the bootstrap created `{absent}` inside $AFKD_HOME"
        );
    }
}

#[test]
fn afkd_home_overrides_home_when_both_set() {
    // ADR-0075: when BOTH vars are set, `$AFKD_HOME` wins outright. Seed a VALID default
    // **flat** under the override directory and an INVALID one under `$HOME`'s config dir;
    // a clean validate of the override's path (exit 0, echoing the override's `daemon.afk`)
    // proves `$HOME` was ignored — had `$HOME` won, the invalid config would have exit-1'd.
    let override_home = afkd_home_with_config(VALID);
    let home = home_with_config(INVALID);
    Command::cargo_bin("afk")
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
