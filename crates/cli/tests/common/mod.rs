//! Shared helpers for the end-to-end **service-run** tests (`e2e_*.rs`).
//!
//! Unlike `cli.rs` (which asserts routing/usage/config-fault behaviour without
//! ever letting a service do work), these suites spawn the real `afkd run`
//! binary against a seeded `afkd.conf` and prove the supervisor actually
//! **fires a trigger, executes steps, and produces observable side effects** —
//! the layer that was previously untested end-to-end.
//!
//! ## Beating interval non-determinism
//!
//! An `interval` trigger fires repeatedly until interrupted, so naive
//! append-and-count assertions are flaky. Every config here uses a **sentinel
//! guard** — `if run_cmd "test ! -f done.marker" { …work…; run_cmd "touch done.marker" }`
//! — so only the *first* fire does work and every later fire is a no-op. This is
//! race-free because fires are serial (no overlap, ADR-0016 §4): by the second
//! tick the marker exists, so the artifact is stable no matter how many fires
//! happen before we interrupt. The trailing marker doubles as the **observable
//! completion signal**: once it exists, the work it follows is fully written, so
//! interrupting is safe.
//!
//! ## No hangs on failure
//!
//! Every wait is bounded by [`wait_or_kill`]: if the supervisor fails to drain
//! (e.g. a `sleep` that does not ride the stop token), the watchdog SIGKILLs it
//! and the test fails loudly rather than hanging the whole test binary.
#![allow(dead_code)]

pub mod loopback;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use tempfile::TempDir;

/// The marker every guarded config touches **last**; its appearance means the
/// fire's observable work has fully completed.
pub const DONE: &str = "done.marker";

/// The path to the freshly built `afkd` binary.
pub fn bin_path() -> PathBuf {
    assert_cmd::cargo::cargo_bin("afkd")
}

/// A directory that doubles as the controlled `$HOME`, seeded with the **default**
/// config at `<dir>/.afkd/afkd.conf` (ADR-0020 §2). The no-`[PATH]` spawn
/// helpers point `HOME` at this dir, so `afkd run`/`validate` resolve the default
/// to this seeded file while the run's CWD stays `dir` (where sentinels/artifacts
/// land), keeping these suites independent of the developer's real `$HOME`.
pub fn dir_with_config(config: &str) -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    let conf = dir.path().join(".afkd").join("afkd.conf");
    std::fs::create_dir_all(conf.parent().expect("has parent")).expect("mk .afkd");
    std::fs::write(&conf, config).expect("write default config");
    dir
}

/// Write `body` to `<dir>/.afkd/<rel>` — a file sitting **beside** the default
/// config seeded by [`dir_with_config`]. `include` targets resolve relative to
/// the main config file's directory (`<dir>/.afkd/`), so this is where an
/// included `.conf` must land to be spliced in.
pub fn write_sibling(dir: &Path, rel: &str, body: &str) {
    let path = dir.join(".afkd").join(rel);
    std::fs::create_dir_all(path.parent().expect("has parent")).expect("mk sibling dir");
    std::fs::write(&path, body).expect("write sibling file");
}

/// A working directory whose `name` config file holds `config` — for the
/// `run PATH` case (ADR-0018), where the config is deliberately NOT the default,
/// so only an explicit positional can locate it (the positional overrides the
/// `$HOME` default, so these tests need no controlled home).
pub fn dir_with_named_config(name: &str, config: &str) -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    std::fs::write(dir.path().join(name), config).expect("write config");
    dir
}

/// Spawn `afkd run` in `dir`, piping stdout/stderr for later inspection.
pub fn spawn_run(dir: &Path) -> Child {
    spawn_with_args(dir, &["run"])
}

/// Spawn `afkd` with explicit `args` in `dir`, piping stdout/stderr. `HOME` is
/// pinned to `dir` so a no-`[PATH]` command resolves the ADR-0020 §2 default to
/// `<dir>/.afkd/afkd.conf` ([`dir_with_config`]); an explicit `run PATH`
/// ignores it harmlessly.
pub fn spawn_with_args(dir: &Path, args: &[&str]) -> Child {
    Command::new(bin_path())
        .current_dir(dir)
        .env("HOME", dir)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn afkd")
}

/// Run a one-shot subcommand (e.g. `validate`) in `dir` and collect its output.
/// `HOME` is pinned to `dir` so a no-`[PATH]` subcommand resolves the ADR-0020 §2
/// default to `<dir>/.afkd/afkd.conf`.
pub fn run_subcommand(dir: &Path, sub: &str) -> Output {
    Command::new(bin_path())
        .current_dir(dir)
        .env("HOME", dir)
        .arg(sub)
        .output()
        .expect("run afkd subcommand")
}

/// Send SIGINT to a process by pid (the conventional keyboard interrupt that the
/// signal handler turns into a graceful drain → exit 0).
pub fn interrupt(pid: u32) {
    Command::new("kill")
        .arg("-INT")
        .arg(pid.to_string())
        .status()
        .expect("send SIGINT");
}

/// Poll for `path` to exist, up to `budget`. Returns whether it appeared.
pub fn wait_for(path: &Path, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    loop {
        if path.exists() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Wait for `child` to exit within `budget`, collecting its output. If it does
/// not, SIGKILL it and panic — so a stuck supervisor fails the test loudly
/// instead of hanging the test binary forever.
pub fn wait_or_kill(child: Child, budget: Duration) -> Output {
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(budget) {
        Ok(res) => res.expect("collect child output"),
        Err(_) => {
            let _ = Command::new("kill").arg("-9").arg(pid.to_string()).status();
            panic!("afkd run (pid {pid}) did not exit within {budget:?}");
        }
    }
}

/// The canonical run/observe/interrupt cycle: spawn `afkd run`, wait until
/// `sentinel` (relative to `dir`) appears — proving a fire completed its
/// observable work — then SIGINT and return the collected output. Panics if the
/// sentinel never appears within ten seconds.
pub fn run_observing(dir: &Path, sentinel: &str) -> Output {
    run_observing_with_args(dir, &["run"], sentinel)
}

/// The run/observe/interrupt cycle for a **bare** `afkd` (ADR-0029): no `run`
/// word, no `[PATH]`. `HOME` is pinned to `dir` by [`spawn_with_args`], so the
/// empty args resolve the seeded default config ([`dir_with_config`]).
pub fn run_observing_bare(dir: &Path, sentinel: &str) -> Output {
    run_observing_with_args(dir, &[], sentinel)
}

/// The run/observe/interrupt cycle with explicit `args` — e.g. `run PATH`
/// (ADR-0018). Spawns `afkd args…`, waits for `sentinel` to appear, then SIGINTs
/// and returns the collected output. Panics if the sentinel never appears.
pub fn run_observing_with_args(dir: &Path, args: &[&str], sentinel: &str) -> Output {
    let child = spawn_with_args(dir, args);
    let appeared = wait_for(&dir.join(sentinel), Duration::from_secs(10));
    interrupt(child.id());
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert!(
        appeared,
        "sentinel `{sentinel}` never appeared; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// Read a produced artifact (relative to `dir`), trimmed of trailing newline.
pub fn read_trimmed(dir: &Path, name: &str) -> String {
    std::fs::read_to_string(dir.join(name))
        .unwrap_or_else(|e| panic!("read {name}: {e}"))
        .trim_end()
        .to_string()
}

/// Whether `git` is on PATH (the worktree suite skips loudly if it is not).
pub fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Whether `python3` is on PATH (the bundled-skill suite skips loudly if it is
/// not — the `git_available` idiom, so a python-less CI image stays green).
pub fn python3_available() -> bool {
    Command::new("python3")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// The absolute path to the first `python3` on `PATH`. A bundled-skill test
/// invokes the interpreter **by absolute path** so the child's own `PATH` can be
/// set independently (e.g. a stub `git` present, or an empty dir so `git` is
/// absent) without disturbing how python itself is located. Panics if none
/// resolves — callers gate on [`python3_available`] first.
pub fn python3_path() -> PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|dir| dir.join("python3"))
        .find(|candidate| candidate.is_file())
        .expect("python3 on PATH (gate on python3_available first)")
}

/// The workspace-root `skills/<rel>` path — `CARGO_MANIFEST_DIR` (the `cli` crate)
/// joined with `../../skills`. Lets a bundled-skill test run the real skill script
/// (e.g. `skill_path("gitea/post_comment.py")`). Breaks loudly (file-not-found) if
/// the skills tree moves, rather than silently passing.
pub fn skill_path(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../skills")
        .join(rel)
}

/// Turn `dir` into a git repo with one commit, so `HEAD` exists for
/// `in_worktree HEAD`. Commits whatever already lives in `dir` (the seeded
/// `afkd.conf` plus a seed file).
pub fn git_init_repo(dir: &Path) {
    let git = |args: &[&str]| {
        let ok = Command::new("git")
            .current_dir(dir)
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(ok, "git {args:?} failed");
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "e2e@example.com"]);
    git(&["config", "user.name", "e2e"]);
    std::fs::write(dir.join("seed.txt"), "seed\n").expect("write seed");
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "seed"]);
}
