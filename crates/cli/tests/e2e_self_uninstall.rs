//! End-to-end `afkd self-uninstall` through the real binary: a sandbox home with a seeded
//! config, two killed runs that left their worktrees and `afkd/run/` branches in a scratch
//! repo (one of them a `keep_runs on_fail` run whose record lives in temp), an installed
//! conf pack the config imports, its settings file, a user unit with its `wants` link, and
//! a live daemon.
//!
//! `--yes` must leave nothing of afkd's but the configuration, `--yes --config` nothing at
//! all — each checked against a recursive listing of the home taken before afkd was ever
//! there — and off a terminal without `--yes` nothing may change, the daemon included. A
//! run still in flight when the verb starts is drained by its stop, and the worktree and
//! branch its own teardown removes are not reported as left behind.
//!
//! Every afkd spawned here runs a **copy** of the binary from inside the home (the verb
//! unlinks its own binary), with `$TMPDIR` pinned inside the home too, so neither the build
//! nor the host's own `<temp>/afkd/runs` can be touched. `systemctl` is a stub that records
//! its arguments, so the developer's user manager is never reached. Skips loudly without
//! `git`.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use tempfile::TempDir;

use common::*;

/// The sentence the plugins item carries: plugins go even while the kept config uses them.
const BYPASS: &str =
    "removed even where your configuration still uses them — afkd itself is going away";

/// One sandbox: the home, the scratch repo the services run in, the directory their runs
/// stamp their sleepers' pids into, and the stub `systemctl` (kept outside the home, so it
/// is no part of the listing).
struct Sandbox {
    home: TempDir,
    repo: TempDir,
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
        let sandbox = Sandbox {
            home: TempDir::new().expect("home"),
            repo: TempDir::new().expect("repo"),
            markers: TempDir::new().expect("markers"),
            stub: TempDir::new().expect("stub"),
            elsewhere: TempDir::new().expect("elsewhere"),
            before: Vec::new(),
        };
        let stub = sandbox.stub.path().join("systemctl");
        write(
            &stub,
            &format!(
                "#!/bin/sh\necho \"$@\" >> {}\n",
                sandbox.stub.path().join("systemctl.log").display()
            ),
        );
        std::fs::set_permissions(&stub, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .expect("chmod stub");
        sandbox
    }

    fn home(&self) -> &Path {
        self.home.path()
    }

    /// The installed copy of the binary every invocation runs.
    fn bin(&self) -> PathBuf {
        self.home().join(".local/bin/afkd")
    }

    /// Put a fresh copy of the built binary where an install script would.
    fn install_binary(&self) {
        let bin = self.bin();
        std::fs::create_dir_all(bin.parent().expect("a bin dir")).expect("mk the bin dir");
        std::fs::copy(bin_path(), bin).expect("copy the afkd binary");
    }

    /// `afkd <args>` under the sandbox: `$HOME`, `$TMPDIR` inside it, every other anchor
    /// cleared, the stub `systemctl` first on `PATH`, stdin null (no terminal).
    fn command(&self, args: &[&str]) -> Command {
        let path = format!(
            "{}:{}",
            self.stub.path().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut cmd = Command::new(self.bin());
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

    /// Run a one-shot `afkd <args>` to completion.
    fn run(&self, args: &[&str]) -> (String, String, Option<i32>) {
        let out = retry_busy(|| self.command(args).output());
        (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
            out.status.code(),
        )
    }

    /// Spawn the daemon, killed and reaped on drop.
    fn daemon(&self) -> Daemon {
        let mut cmd = self.command(&[]);
        arm_pdeathsig(&mut cmd);
        Daemon::new(retry_busy(|| cmd.spawn()))
    }

    /// Wait until `afkd status` reports the daemon up, and it has rotated the log the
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

    fn listing(&self) -> Vec<String> {
        listing(self.home())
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

/// Retry a spawn while the kernel still reports the freshly copied binary busy
/// (`ETXTBSY`): a parallel test's fork can briefly hold the write descriptor open.
fn retry_busy<T>(mut spawn: impl FnMut() -> std::io::Result<T>) -> T {
    for _ in 0..5 {
        match spawn() {
            Err(err) if err.raw_os_error() == Some(libc::ETXTBSY) => {
                std::thread::sleep(Duration::from_millis(50))
            }
            other => return other.expect("spawn afkd"),
        }
    }
    spawn().expect("spawn afkd")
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

/// The two services: each cuts a worktree and parks a sleeper in it until its marker
/// exists, so a SIGKILLed daemon leaves the worktree and its branch behind. The sleeper's
/// pid is the marker's content (`sh` execs into `sleep`), so the test can reap it. `beta`
/// keeps its runs only on a fault, so its live scratch — and its `run.log` — is in temp.
fn services(repo: &Path, markers: &Path, every: &str) -> String {
    let service = |name: &str, extra: &str| {
        let pid = markers.join(format!("{name}.pid"));
        let pid = pid.display();
        format!(
            r#"{name} :: service(interval) {{
  every {every}
  work_dir "{repo}"{extra}

  on_run(run: core.Run) {{
    if sh("test ! -f {pid}").ok {{
      with git.worktree("HEAD") {{
        $ sh -c 'echo $$ > {pid}; exec sleep 20'
      }}
    }}
  }}
}}
"#,
            repo = repo.display()
        )
    };
    format!(
        "import \"core\"; import \"core:git\"; import \"core:interval\"\nimport \"@local/notes\"\n\n{}\n{}",
        service("alpha", ""),
        service("beta", "\n  keep_runs on_fail")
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

/// Seed the sandbox and leave a daemon running in it, or `None` without `git`.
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
    let config = daemon_afkd(home);
    write(&config, &services(repo, sandbox.markers.path(), "1s"));
    write(
        &plugins_root(home).join("@local/notes.afkd"),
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

    // Daemon 1: both runs park in their worktrees, and the daemon is killed under them.
    let mut first = sandbox.daemon();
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
        "the keep_runs on_fail run's scratch is in temp: {:?}",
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
    write(&config, &services(repo, sandbox.markers.path(), "1h"));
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

    let mut expected = sandbox.before.clone();
    expected.extend(
        [
            ".config/afkd",
            ".config/afkd/daemon.afkd",
            ".config/afkd/plugins",
            ".config/afkd/plugins/@local",
            ".config/afkd/plugins/@local/notes.afkd",
        ]
        .map(String::from),
    );
    expected.sort();
    assert_eq!(
        sandbox.listing(),
        expected,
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
        "installed plugins".to_string(),
        "the systemd user unit afkd.service, which runs afkd".to_string(),
        format!("the afkd binary {}", sandbox.bin().display()),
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

/// A run still in flight when the verb starts, its worktree mid-edit: the survey lists the
/// worktree as kept, the stop drains the run, and the run's own teardown takes the worktree
/// and branch. Removal must then find them gone rather than report them left behind.
#[test]
fn a_run_the_stop_drains_takes_its_worktree_and_is_not_reported_kept() {
    if !git_available() {
        eprintln!("SKIP e2e_self_uninstall: `git` not found on PATH");
        return;
    }
    let sandbox = Sandbox::new();
    let repo = sandbox.repo.path();
    git_init_repo(repo);
    sandbox.install_binary();
    let marker = sandbox.markers.path().join("notes.pid");
    write(
        &daemon_afkd(sandbox.home()),
        &format!(
            r##"import "core"; import "core:git"; import "core:interval"

notes :: service(interval) {{
  every 1s
  work_dir "{repo}"

  on_run(run: core.Run) {{
    if sh("test ! -f {pid}").ok {{
      with git.worktree("HEAD") {{
        $ sh -c 'echo 会議ノートの下書き > draft.md; echo $$ > {pid}; exec sleep 6'
      }}
    }}
  }}
}}
"##,
            repo = repo.display(),
            pid = marker.display()
        ),
    );
    let daemon = sandbox.daemon();
    assert!(
        wait_for(&marker, Duration::from_secs(30)),
        "the run never started"
    );
    sleeper(&marker);
    let [_, worktree] = &sandbox.worktrees()[..] else {
        panic!("one run worktree: {:?}", sandbox.worktrees());
    };
    let status = git_out(worktree, &["status", "--porcelain"]);
    assert!(status.contains("draft.md"), "the run is mid-edit: {status}");

    let (out, err, code) = sandbox.run(&["self-uninstall", "--yes"]);
    let both = format!("stdout:\n{out}\nstderr:\n{err}");
    assert!(
        out.contains(&format!(
            "worktree {}: has uncommitted changes",
            worktree.display()
        )),
        "the survey saw the run mid-edit: {both}"
    );
    assert_eq!(code, Some(0), "{both}");
    assert!(!err.contains("skipped"), "nothing was left behind: {both}");
    let drained: Output = wait_or_kill(daemon, Duration::from_secs(70));
    assert_eq!(
        drained.status.code(),
        Some(0),
        "the daemon drained gracefully"
    );

    assert_eq!(sandbox.run_branches(), "", "no afkd/run/ branch is left");
    let main = repo.canonicalize().expect("canonical repo");
    assert_eq!(sandbox.worktrees(), [main]);
    assert!(!repo.join(".afkd").exists(), "{both}");
}
