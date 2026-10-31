//! Live memory-ceiling tests: the real binary as a transient systemd
//! **user** unit with `Delegate=yes` and `OOMPolicy=continue`, started `--managed`, so its
//! runs get real cgroups under the unit's own and a real kernel OOM kill.
//!
//! Gated, and loudly skipped when the host cannot: cgroup v2 must offer the memory
//! controller, the user manager must run a delegated transient unit, and `bwrap` must be
//! able to confine. The builder's own sandbox has no `/sys` and no user bus, so there these
//! skip; the hermetic proof is `afkd_system`'s `cgroup`, `subprocess`, `command` and `agent`
//! tests over a fake tree, and `e2e_doctor` / `e2e_headless` / `e2e_service_sandbox` for the
//! uncapped verdict through the real daemon.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use common::*;

mod common;

const BUDGET: Duration = Duration::from_secs(60);

/// The tight sandbox's ceilings, as the config writes them and as `memory.max` and
/// `memory.swap.max` read them.
const TIGHT_MEMORY: u64 = 64 << 20;
const TIGHT_SWAP: u64 = 16 << 20;

/// The unit's own caps, which bound the default ceiling at half of each.
const UNIT_MEMORY: u64 = 2 << 30;
const UNIT_SWAP: u64 = 512 << 20;

/// The config every case runs: a tight sandbox, a hog that allocates 300M under it, a calm
/// run beside it, and two that wait, one under the sandbox and one under no sandbox at all.
/// `tail` holds a newline-free stream whole, so the hog needs nothing beyond coreutils.
fn config(work: &Path) -> String {
    let work = work.display();
    format!(
        r#"import "core"; import "service:manual"

tight :: sandbox {{
  network    off
  read_only  "/usr", "/etc"
  read_write "{work}"
  memory     "64M"
  swap       "16M"
}}

hog :: service(manual) {{
  work_dir "{work}"
  sandbox  tight
  on_run proc(run: core.Run) {{
    $ echo "膨張 — swelling"; head -c 300M /dev/zero | tail > /dev/null
  }}
}}

calm :: service(manual) {{
  work_dir "{work}"
  sandbox  tight
  on_run proc(run: core.Run) {{
    $ sleep 2; echo "穏やか — done"
  }}
}}

held :: service(manual) {{
  work_dir "{work}"
  sandbox  tight
  on_run proc(run: core.Run) {{
    $ sleep 30
  }}
}}

free :: service(manual) {{
  work_dir "{work}"
  on_run proc(run: core.Run) {{
    $ sleep 30
  }}
}}
"#
    )
}

/// Why this host cannot run the live cases, or `None` when it can.
fn unusable() -> Option<String> {
    let controllers =
        std::fs::read_to_string("/sys/fs/cgroup/cgroup.controllers").unwrap_or_default();
    if !controllers.split_whitespace().any(|c| c == "memory") {
        return Some("cgroup v2 offers no memory controller here (or there is no /sys)".into());
    }
    let delegated = Command::new("systemd-run")
        .args([
            "--user",
            "--wait",
            "--quiet",
            "--collect",
            "-p",
            "Delegate=yes",
            "true",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !delegated {
        return Some("the user manager cannot run a delegated transient unit".into());
    }
    if !sandbox_confinement_usable() {
        return Some("bwrap cannot confine here".into());
    }
    None
}

/// The gate: run, or say loudly why not.
fn live(case: &str) -> bool {
    match unusable() {
        None => true,
        Some(why) => {
            eprintln!(
                "SKIP e2e_memory_ceiling::{case}: {why}. The hermetic proof is afkd_system's \
                 cgroup/subprocess/command/agent tests over a fake tree."
            );
            false
        }
    }
}

/// One live daemon: a transient user unit holding the real binary, `--managed`, rooted in a
/// fresh `AFKD_HOME`. Stopped when dropped, so a failing case leaves no unit behind.
struct Unit {
    name: String,
    home: tempfile::TempDir,
}

impl Unit {
    fn start() -> Self {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let home = tempfile::TempDir::new().expect("a home");
        let afkd = home.path().join("afkd");
        let work = home.path().join("work");
        std::fs::create_dir_all(&afkd).expect("mk AFKD_HOME");
        std::fs::create_dir_all(&work).expect("mk the work dir");
        std::fs::write(afkd.join("daemon.afkd"), config(&work)).expect("write the config");
        let name = format!(
            "afkd-e2e-mem-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::var("PATH").unwrap_or_default();
        let status = Command::new("systemd-run")
            .args(["--user", "--quiet", "--collect", "--unit", &name])
            .args(["-p", "Delegate=yes", "-p", "OOMPolicy=continue"])
            .args(["-p", &format!("MemoryMax={UNIT_MEMORY}")])
            .args(["-p", &format!("MemorySwapMax={UNIT_SWAP}")])
            .args(["-p", &format!("WorkingDirectory={}", work.display())])
            .arg(format!("--setenv=AFKD_HOME={}", afkd.display()))
            .arg(format!("--setenv=PATH={path}"))
            .arg(bin_path())
            .arg("--managed")
            .status()
            .expect("run systemd-run");
        assert!(status.success(), "systemd-run could not start {name}");
        let unit = Self { name, home };
        assert!(
            wait_for(&unit.afkd_home().join("sock"), BUDGET),
            "{} never bound its control socket; daemon.log:\n{}",
            unit.name,
            unit.daemon_log()
        );
        unit
    }

    fn afkd_home(&self) -> PathBuf {
        self.home.path().join("afkd")
    }

    fn daemon_log(&self) -> String {
        std::fs::read_to_string(self.afkd_home().join("daemon.log")).unwrap_or_default()
    }

    /// One client invocation against this daemon.
    fn afkd(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(bin_path());
        clear_layout_env(&mut cmd)
            .env("AFKD_HOME", self.afkd_home())
            .args(args)
            .output()
            .expect("run the afkd client")
    }

    fn systemctl(&self, args: &[&str]) -> String {
        let out = Command::new("systemctl")
            .arg("--user")
            .args(args)
            .arg(format!("{}.service", self.name))
            .output()
            .expect("run systemctl");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    /// Every run leaf under the unit's `runs/`, with its `memory.max` and `memory.swap.max`.
    fn leaves(&self) -> Vec<(PathBuf, u64, u64)> {
        let group = self.systemctl(&["show", "-p", "ControlGroup", "--value"]);
        let runs = PathBuf::from(format!("/sys/fs/cgroup{group}/runs"));
        let read = |path: PathBuf| {
            std::fs::read_to_string(path)
                .ok()
                .and_then(|text| text.trim().parse::<u64>().ok())
        };
        std::fs::read_dir(runs)
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|e| e.path().is_dir())
                    .filter_map(|e| {
                        let dir = e.path();
                        let memory = read(dir.join("memory.max"))?;
                        let swap = read(dir.join("memory.swap.max"))?;
                        Some((dir, memory, swap))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The first `run.log` of `service` holding `needle`, waited for up to [`BUDGET`].
    fn run_log_with(&self, service: &str, needle: &str) -> Option<String> {
        let deadline = Instant::now() + BUDGET;
        let runs = self.afkd_home().join("runs").join(service);
        loop {
            let found = std::fs::read_dir(&runs).ok().and_then(|entries| {
                entries
                    .flatten()
                    .filter_map(|e| std::fs::read_to_string(e.path().join("run.log")).ok())
                    .find(|body| body.contains(needle))
            });
            if found.is_some() || Instant::now() >= deadline {
                return found;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// `afkd runs SERVICE`, waited for until its newest row reads `outcome`.
    fn wait_for_outcome(&self, service: &str, outcome: &str) -> String {
        let deadline = Instant::now() + BUDGET;
        loop {
            let out = String::from_utf8_lossy(&self.afkd(&["runs", service]).stdout).into_owned();
            if out.lines().nth(1).is_some_and(|row| row.ends_with(outcome))
                || Instant::now() >= deadline
            {
                return out;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

impl Drop for Unit {
    fn drop(&mut self) {
        let _ = Command::new("systemctl")
            .args(["--user", "stop", &format!("{}.service", self.name)])
            .status();
    }
}

/// Two runs under the tight sandbox at once; the one that allocates past its 64M is
/// OOM-killed alone and its log says so, the other finishes, and the daemon stays up.
#[test]
fn one_run_over_its_ceiling_dies_alone() {
    if !live("one_run_over_its_ceiling_dies_alone") {
        return;
    }
    let unit = Unit::start();
    let log = unit.daemon_log();
    assert!(
        log.contains("memory: each run capped at"),
        "a delegated unit caps its runs; daemon.log:\n{log}"
    );
    for service in ["hog", "calm"] {
        let out = unit.afkd(&["run", service]);
        assert!(out.status.success(), "afkd run {service}: {out:?}");
    }

    let hog = unit.run_log_with("hog", "out of memory");
    assert!(
        hog.as_deref()
            .is_some_and(|body| body.contains("out of memory: killed at its 64M memory ceiling")),
        "hog's run.log names the OOM; got:\n{hog:?}\ndaemon.log:\n{}",
        unit.daemon_log()
    );
    let runs = unit.wait_for_outcome("hog", "failed");
    assert!(
        runs.lines()
            .nth(1)
            .is_some_and(|row| row.ends_with("failed")),
        "{runs}"
    );

    let calm = unit.run_log_with("calm", "穏やか — done");
    assert!(calm.is_some(), "calm ran to its end beside the hog");
    let runs = unit.wait_for_outcome("calm", "ok");
    assert!(
        runs.lines().nth(1).is_some_and(|row| row.ends_with("ok")),
        "{runs}"
    );

    assert_eq!(
        unit.systemctl(&["is-active"]),
        "active",
        "the unit survived"
    );
    assert!(
        unit.afkd(&["status"]).status.success(),
        "the daemon still answers"
    );
}

/// Live: a leaf carries both ceilings, so a run cannot swap past its memory one;
/// and a run under no sandbox gets the default, half the unit's own caps or less.
#[test]
fn a_run_cannot_swap_past_its_ceiling() {
    if !live("a_run_cannot_swap_past_its_ceiling") {
        return;
    }
    let unit = Unit::start();
    for service in ["held", "free"] {
        let out = unit.afkd(&["run", service]);
        assert!(out.status.success(), "afkd run {service}: {out:?}");
    }
    let deadline = Instant::now() + BUDGET;
    let leaves = loop {
        let leaves = unit.leaves();
        if leaves.len() >= 2 || Instant::now() >= deadline {
            break leaves;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(
        leaves
            .iter()
            .any(|(_, memory, swap)| (*memory, *swap) == (TIGHT_MEMORY, TIGHT_SWAP)),
        "the sandboxed run's leaf carries both of its ceilings: {leaves:?}"
    );
    let free = leaves
        .iter()
        .find(|(_, memory, _)| *memory != TIGHT_MEMORY)
        .unwrap_or_else(|| panic!("no default-capped leaf: {leaves:?}"));
    assert!(
        free.1 * 2 <= UNIT_MEMORY && free.2 * 2 <= UNIT_SWAP,
        "the default is at most half the unit's caps: {free:?}"
    );

    // With swap on the host, a memory cap alone would let the hog swap its 300M and finish;
    // the swap cap is what kills it.
    let swap_total = std::fs::read_to_string("/proc/meminfo")
        .unwrap_or_default()
        .lines()
        .find_map(|l| l.strip_prefix("SwapTotal:"))
        .and_then(|rest| rest.split_whitespace().next()?.parse::<u64>().ok())
        .unwrap_or(0);
    if swap_total == 0 {
        eprintln!(
            "NOTE e2e_memory_ceiling::a_run_cannot_swap_past_its_ceiling: this host has no \
             swap, so the swap half is vacuous here; the leaf's memory.swap.max is still read"
        );
    }
    let out = unit.afkd(&["run", "hog"]);
    assert!(out.status.success(), "afkd run hog: {out:?}");
    assert!(
        unit.run_log_with("hog", "out of memory: killed at its 64M memory ceiling")
            .is_some(),
        "the hog is killed at its ceiling, swap or no swap; daemon.log:\n{}",
        unit.daemon_log()
    );
    assert_eq!(
        unit.systemctl(&["is-active"]),
        "active",
        "the unit survived"
    );
}
