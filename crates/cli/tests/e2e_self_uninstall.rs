//! End-to-end `afk self-uninstall` through the real binary: a sandbox home with a seeded
//! config, two killed runs that left their worktrees and `afkd/run/` branches in a scratch
//! repo (one of them a `keep_runs On_Fail` run whose record lives in temp), each service
//! working in a plain directory so only its trace names the repo, an installed
//! conf pack the config imports, its settings file, a user unit with its `wants` link, and
//! a live daemon.
//!
//! `--yes` must leave nothing of afkd's but the configuration, `--yes --config` nothing at
//! all — each checked against a recursive listing of the home taken before afkd was ever
//! there — and off a terminal without `--yes` nothing may change, the daemon included. A
//! closed stdout ends the listing and not the removal: `--yes` still removes all it would.
//!
//! Every afk and afkd spawned here runs a **copy** of its binary from `.local/bin` inside the
//! home (the verb unlinks both, the daemon's own included), with `$TMPDIR` pinned inside the
//! home too, so neither the build nor the host's own `<temp>/afkd/runs` can be touched.
//! `systemctl` is a stub that records its arguments, so the developer's user manager is never
//! reached. Skips loudly without `git`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use tempfile::TempDir;

use crate::common::*;

/// The sentence the plugins item carries: plugins go even while the kept config uses them.
const BYPASS: &str =
    "removed even where your configuration still uses them — afkd itself is going away";

/// One sandbox: the home, the scratch repo the services cut their worktrees of, the plain
/// directory they work in, the directory their runs stamp their sleepers' pids into, and the
/// stub `systemctl` (kept outside the home, so it is no part of the listing).
struct Sandbox {
    home: TempDir,
    repo: TempDir,
    /// The services' `work_dir`: no repository, and outside the home.
    work: TempDir,
    markers: TempDir,
    stub: TempDir,
    /// Where the operator's own `topic` worktree of the repo lives.
    elsewhere: TempDir,
    /// The home's recursive listing before afkd was installed in it.
    before: Vec<String>,
}

impl Sandbox {
    /// Empty directories, the stub `systemctl`, and no afkd yet.
    fn new() -> Self {
        let sandbox = Self {
            home: TempDir::new().expect("home"),
            repo: TempDir::new().expect("repo"),
            work: TempDir::new().expect("work"),
            markers: TempDir::new().expect("markers"),
            stub: TempDir::new().expect("stub"),
            elsewhere: TempDir::new().expect("elsewhere"),
            before: Vec::new(),
        };
        let stub = sandbox.stub.path().join("systemctl");
        write_executable(
            &stub,
            format!(
                "#!/bin/sh\necho \"$@\" >> {}\n",
                sandbox.stub.path().join("systemctl.log").display()
            ),
        );
        sandbox
    }

    fn home(&self) -> &Path {
        self.home.path()
    }

    /// The installed copy of `afk`, which every verb runs.
    fn bin(&self) -> PathBuf {
        self.home().join(".local/bin/afk")
    }

    /// The installed copy of `afkd`, which the daemon runs, as a unit's `ExecStart` does.
    fn daemon_bin(&self) -> PathBuf {
        self.home().join(".local/bin/afkd")
    }

    /// Puts a fresh copy of each built binary, `afk` and `afkd`, where an install script
    /// would.
    fn install_binary(&self) {
        let bin = self.bin();
        std::fs::create_dir_all(bin.parent().expect("a bin dir")).expect("mk the bin dir");
        copy_executable(&afk_path(), &bin);
        copy_executable(&afkd_path(), &self.daemon_bin());
    }

    /// `afk <args>` under the sandbox: `$HOME`, `$TMPDIR` inside it, every other anchor
    /// cleared, the stub `systemctl` first on `PATH`, stdin null (no terminal).
    fn command(&self, args: &[&str]) -> Command {
        self.command_of(&self.bin(), args)
    }

    /// `program args…` under the sandbox, as [`command`](Self::command) runs `afk`.
    fn command_of(&self, program: &Path, args: &[&str]) -> Command {
        let path = format!(
            "{}:{}",
            self.stub.path().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut cmd = Command::new(program);
        clear_layout_env(&mut cmd)
            .current_dir(self.home())
            .env("HOME", self.home())
            .env("TMPDIR", self.home().join("tmp"))
            .env("PATH", path)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    /// Runs a one-shot `afk <args>` to completion.
    fn run(&self, args: &[&str]) -> (String, String, Option<i32>) {
        let out = self.command(args).output().expect("run afk");
        (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
            out.status.code(),
        )
    }

    /// Spawns the installed `afkd` as the daemon, killed and reaped on drop.
    fn daemon(&self) -> Daemon {
        let mut cmd = self.command_of(&self.daemon_bin(), &[]);
        arm_pdeathsig(&mut cmd);
        Daemon::new(cmd.spawn().expect("spawn afkd"))
    }

    /// Waits until `afk status` reports the daemon up, and it has rotated the log the
    /// daemon before it left — the last path a start adds, so a listing taken after this
    /// is the one the daemon keeps while it idles.
    fn wait_until_running(&self) {
        let deadline = Instant::now() + Duration::from_secs(20);
        let rotated = state_dir(self.home()).join("daemon.log.old");
        while !rotated.exists() || self.run(&["status"]).2 != Some(0) {
            assert!(Instant::now() < deadline, "the daemon never came up");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Starts exactly one run of each service by hand, once the daemon has loaded its
    /// config. A run is never retried: a second one would cut a second branch.
    fn run_each(&self, services: &[&str]) {
        let home = self.home();
        let deadline = Instant::now() + Duration::from_secs(20);
        let log = || std::fs::read_to_string(daemon_log(home)).unwrap_or_default();
        while !(socket_path(home).exists() && log().contains("loaded:")) {
            assert!(
                Instant::now() < deadline,
                "the daemon never loaded its config:\n{}",
                log()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        for service in services {
            let (out, err, code) = self.run(&["run", service]);
            assert_eq!(
                code,
                Some(0),
                "afk run {service}:\nstdout:\n{out}\nstderr:\n{err}"
            );
        }
    }

    fn listing(&self) -> Vec<String> {
        listing(self.home())
    }

    /// The listing `--yes` leaves: the home before afkd, and the configuration.
    fn config_only(&self) -> Vec<String> {
        let mut expected = self.before.clone();
        expected.extend(
            [
                ".config/afkd",
                ".config/afkd/daemon.afk",
                ".config/afkd/plugins",
                ".config/afkd/plugins/@local",
                ".config/afkd/plugins/@local/notes.afk",
            ]
            .map(String::from),
        );
        expected.sort();
        expected
    }

    /// Every `afkd/run/` branch in the scratch repo.
    fn run_branches(&self) -> String {
        git_out(
            self.repo.path(),
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/heads/afkd/run/",
            ],
        )
    }

    /// The scratch repo's worktree paths, main checkout first.
    fn worktrees(&self) -> Vec<PathBuf> {
        git_out(self.repo.path(), &["worktree", "list", "--porcelain"])
            .lines()
            .filter_map(|line| line.strip_prefix("worktree "))
            .map(PathBuf::from)
            .collect()
    }
}

/// `dir`'s recursive listing, each path relative to it, sorted.
fn listing(dir: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, found: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let rel = path.strip_prefix(root).expect("under root");
            found.push(rel.display().to_string());
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                walk(root, &path, found);
            }
        }
    }
    let mut found = Vec::new();
    walk(dir, dir, &mut found);
    found.sort();
    found
}

fn git_out(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn write(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().expect("a parent")).expect("mk parent");
    std::fs::write(path, body).expect("write file");
}

/// The two services: each works in the plain directory `work`, cuts a worktree of `repo`
/// and parks a sleeper in it until its marker exists, so a `SIGKILL`ed daemon leaves the
/// worktree and its branch behind. `work` is no repository and no service's `work_dir` is
/// one, so a killed run's repo is found only through the `Worktree` node in its
/// `trace.jsonl`. The sleeper's pid is the marker's content (`sh` execs into `sleep`), so
/// the test can reap it. `beta` keeps its runs only on a fault, so its live scratch — and
/// its `trace.jsonl` — is in temp. `every` is long (`1h`): an interval's first run comes
/// after one full period, so the interval never runs inside the test and each run is
/// started by hand. The `test ! -f` guard only keeps any extra run from cutting a worktree.
fn services(repo: &Path, work: &Path, markers: &Path, every: &str) -> String {
    let service = |name: &str, extra: &str| {
        let pid = markers.join(format!("{name}.pid"));
        let pid = pid.display();
        format!(
            r#"{name} :: service(interval) {{
  every {every}
  work_dir "{work}"{extra}

  on_run proc(run: afkd.Run) {{
    match sh("test ! -f {pid}") {{
      Ok(_) => {{
        with git.worktree("HEAD", repo="{repo}") {{
          $ sh -c 'echo $$ > {pid}; exec sleep 20'
        }}
      }}
      Err(_) => {{ }}
    }}
  }}
}}
"#,
            repo = repo.display(),
            work = work.display()
        )
    };
    format!(
        "import \"afkd\"; import \"std:git\"; import \"svc:interval\"\nimport \"@local/notes\"\n\n{}\n{}",
        service("alpha", ""),
        service("beta", "\n  keep_runs On_Fail")
    )
}

/// The sleeper a killed run left, by the pid its marker holds — read once it is written.
fn sleeper(marker: &Path) -> i32 {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(pid) = std::fs::read_to_string(marker)
            .ok()
            .and_then(|text| text.trim().parse().ok())
        {
            return pid;
        }
        assert!(
            Instant::now() < deadline,
            "{} never got a pid",
            marker.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Seeds the sandbox and leaves a daemon running in it, or `None` without `git`.
fn seeded() -> Option<(Sandbox, Daemon)> {
    if !git_available() {
        eprintln!("SKIP e2e_self_uninstall: `git` not found on PATH");
        return None;
    }
    let sandbox = Sandbox::new();
    let home = sandbox.home();

    // What the machine held before afkd: files of other tools in every shared base dir,
    // another unit, and a temp tree under a service name this home's config does not have.
    write(&home.join(".config/other/keep.conf"), "colour = \"blue\"\n");
    write(&home.join(".local/bin/other-tool"), "#!/bin/sh\n");
    write(
        &home.join(".local/state/other/keep"),
        "state of another tool\n",
    );
    write(
        &home.join(".config/systemd/user/other.service"),
        "[Service]\nExecStart=/usr/bin/true\n",
    );
    write(
        &home.join("tmp/afkd/runs/gamma/keep"),
        "another home's scratch\n",
    );
    let before = listing(home);

    // The repo, with the operator's own branch and worktree beside afkd's.
    let repo = sandbox.repo.path();
    git_init_repo(repo);
    let topic = sandbox.elsewhere.path().join("topic");
    git_out(
        repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "topic",
            &topic.display().to_string(),
        ],
    );

    sandbox.install_binary();
    // The conf pack the config imports — so the plain `uninstall` would refuse it.
    let source = sandbox.elsewhere.path().join("notes");
    write(&source.join("afkd-plugin.toml"), &conf_pack_manifest());
    for (name, body) in CONF_PACK_FILES {
        write(&source.join(name), body);
    }
    let (out, err, code) = sandbox.run(&["install", &source.display().to_string()]);
    assert_eq!(code, Some(0), "{out}{err}");
    let config = daemon_afk(home);
    let work = sandbox.work.path();
    write(&config, &services(repo, work, sandbox.markers.path(), "1h"));
    write(
        &plugins_root(home).join("@local/notes.afk"),
        "# 会議ノート settings\n",
    );
    let units = home.join(".config/systemd/user");
    write(
        &units.join("afkd.service"),
        "[Unit]\nDescription=afkd\n\n[Service]\nExecStart=%h/.local/bin/afkd --managed\nRestart=always\n",
    );
    std::fs::create_dir_all(units.join("default.target.wants")).expect("mk wants");
    std::os::unix::fs::symlink(
        "../afkd.service",
        units.join("default.target.wants/afkd.service"),
    )
    .expect("link the unit");

    // Daemon 1: its interval (`1h`) never runs inside the test, so each service's one run
    // is started by hand. Both park in their worktrees, and the daemon is killed under them.
    let mut first = sandbox.daemon();
    sandbox.run_each(&["alpha", "beta"]);
    let markers: Vec<PathBuf> = ["alpha", "beta"]
        .iter()
        .map(|name| sandbox.markers.path().join(format!("{name}.pid")))
        .collect();
    for marker in &markers {
        assert!(
            wait_for(marker, Duration::from_secs(30)),
            "{} never ran",
            marker.display()
        );
    }
    let pids: Vec<i32> = markers.iter().map(|marker| sleeper(marker)).collect();
    first.kill().expect("SIGKILL daemon 1");
    let _ = first.wait();
    for pid in pids {
        // Only ever a sleeper of ours: a reused pid is never shot.
        let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        if cmdline.starts_with(b"sleep") {
            // SAFETY: `kill` with a positive pid read back from our own marker.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
    }
    drop(first);
    assert!(
        home.join("tmp/afkd/runs/beta").is_dir(),
        "the keep_runs On_Fail run's scratch is in temp: {:?}",
        listing(home)
    );
    assert_eq!(
        sandbox.run_branches().lines().count(),
        2,
        "{}",
        sandbox.run_branches()
    );
    assert_eq!(sandbox.worktrees().len(), 4, "{:?}", sandbox.worktrees());

    // The plain plugin verb still refuses what the kept config imports.
    let (out, err, code) = sandbox.run(&["uninstall", "@local/notes"]);
    assert_eq!(code, Some(1), "{out}{err}");

    // Daemon 2 runs idle (no tick within the test) and stays up.
    write(&config, &services(repo, work, sandbox.markers.path(), "1h"));
    let second = sandbox.daemon();
    sandbox.wait_until_running();
    Some((Sandbox { before, ..sandbox }, second))
}

#[test]
fn yes_keeps_only_the_config_and_yes_config_leaves_nothing() {
    let Some((sandbox, daemon)) = seeded() else {
        return;
    };
    let home = sandbox.home();

    let (out, err, code) = sandbox.run(&["self-uninstall", "--yes"]);
    assert_eq!(code, Some(0), "stdout:\n{out}\nstderr:\n{err}");
    assert!(out.contains(BYPASS), "{out}");
    assert!(
        out.contains("it is stopped before anything is removed"),
        "the daemon is named: {out}"
    );
    let drained: Output = wait_or_kill(daemon, Duration::from_secs(70));
    assert_eq!(
        drained.status.code(),
        Some(0),
        "the daemon drained gracefully"
    );

    assert!(!sandbox.bin().exists(), "afk is gone: {out}{err}");
    assert!(!sandbox.daemon_bin().exists(), "afkd is gone: {out}{err}");
    assert!(
        sandbox.home().join(".local/bin/other-tool").is_file(),
        "another tool's binary stays"
    );
    assert_eq!(
        sandbox.listing(),
        sandbox.config_only(),
        "stdout:\n{out}\nstderr:\n{err}"
    );

    assert_eq!(sandbox.run_branches(), "", "no afkd/run/ branch is left");
    let main = sandbox.repo.path().canonicalize().expect("canonical repo");
    let topic = sandbox
        .elsewhere
        .path()
        .join("topic")
        .canonicalize()
        .expect("topic");
    assert_eq!(
        sandbox.worktrees(),
        [main, topic],
        "only the operator's worktrees are left"
    );
    assert!(git_out(sandbox.repo.path(), &["branch", "--list", "topic"]).contains("topic"));
    assert!(!sandbox.repo.path().join(".afkd").exists());
    let systemctl = std::fs::read_to_string(sandbox.stub.path().join("systemctl.log"))
        .expect("systemctl was called");
    assert!(systemctl.contains("--user daemon-reload"), "{systemctl}");

    sandbox.install_binary();
    let (out, err, code) = sandbox.run(&["self-uninstall", "--yes", "--config"]);
    assert_eq!(code, Some(0), "stdout:\n{out}\nstderr:\n{err}");
    assert_eq!(sandbox.listing(), sandbox.before, "zero trace: {out}{err}");
    assert!(home.join("tmp/afkd/runs/gamma/keep").is_file());
}

#[test]
fn a_closed_stdout_ends_the_listing_and_not_the_removal() {
    let Some((sandbox, daemon)) = seeded() else {
        return;
    };
    let before = sandbox.listing();
    let closed = |args: &[&str]| {
        let out = sandbox
            .command(args)
            .stdout(closed_stdout())
            .output()
            .expect("run afk");
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    let (code, err) = closed(&["self-uninstall", "--dry-run"]);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(err, "", "a dry run says nothing about a closed stdout");
    assert_eq!(sandbox.listing(), before, "a dry run changed the home");

    let (code, err) = closed(&["self-uninstall", "--yes"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(!err.contains("stdout"), "{err}");
    let drained: Output = wait_or_kill(daemon, Duration::from_secs(70));
    assert_eq!(
        drained.status.code(),
        Some(0),
        "the daemon drained gracefully"
    );
    assert_eq!(sandbox.listing(), sandbox.config_only(), "{err}");
    assert_eq!(sandbox.run_branches(), "", "no afkd/run/ branch is left");
}

#[test]
fn off_a_terminal_without_yes_it_changes_nothing() {
    let Some((sandbox, daemon)) = seeded() else {
        return;
    };
    let before = sandbox.listing();
    let (branches, worktrees) = (sandbox.run_branches(), sandbox.worktrees());

    let (out, err, code) = sandbox.run(&["self-uninstall"]);
    assert_eq!(code, Some(2), "stdout:\n{out}\nstderr:\n{err}");
    assert!(
        err.contains("there is no terminal to ask on: re-run with --yes"),
        "{err}"
    );
    let repo = sandbox.repo.path().canonicalize().expect("canonical repo");
    for row in [
        format!("run worktrees and afkd/run/ branches in {}", repo.display()),
        "installed plugins".to_owned(),
        "the systemd user unit afkd.service, which runs afkd".to_owned(),
        format!(
            "the afk and afkd binaries in {}",
            sandbox.home().join(".local/bin").display()
        ),
        format!(
            "your configuration in {}",
            config_dir(sandbox.home()).display()
        ),
    ] {
        assert!(out.contains(&row), "no `{row}` row:\n{out}");
    }
    let unchanged = |what: &str| {
        assert_eq!(sandbox.listing(), before, "{what} changed the home");
        assert_eq!(
            sandbox.run_branches(),
            branches,
            "{what} changed the branches"
        );
        assert_eq!(
            sandbox.worktrees(),
            worktrees,
            "{what} changed the worktrees"
        );
        assert_eq!(
            sandbox.run(&["status"]).2,
            Some(0),
            "{what} stopped the daemon"
        );
    };
    unchanged("self-uninstall off a terminal");

    for args in [
        &["self-uninstall", "--dry-run"][..],
        &["self-uninstall", "--dry-run", "--yes"],
    ] {
        let (out, err, code) = sandbox.run(args);
        assert_eq!(code, Some(0), "{args:?}: {out}{err}");
        assert!(
            out.contains("dry run, nothing changed: this would remove"),
            "{args:?}: {out}"
        );
        unchanged(&format!("{args:?}"));
    }
    drop(daemon);
}
