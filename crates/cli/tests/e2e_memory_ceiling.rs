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
//!
//! Set **`AFKD_LIVE_MEMORY=require`** to turn each skip into a failure, as
//! `AFKD_LIVE_SANDBOX=require` does for the bwrap tests. CI sets it, since the runner is the
//! only host these cases run on: a skip there would pass as green, so a green Test step
//! would prove nothing. Every child process the cases start runs against a deadline, and
//! every failure prints the run logs, `afk runs` and `daemon.log` it saw.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use crate::common::*;

const BUDGET: Duration = Duration::from_secs(60);

/// The tight jail's ceilings, as the config writes them and as `memory.max` and
/// `memory.swap.max` read them.
const TIGHT_MEMORY: u64 = 64 << 20;
const TIGHT_SWAP: u64 = 16 << 20;

/// The unit's own caps, which bound the default ceiling at 80 % of each.
const UNIT_MEMORY: u64 = 2 << 30;
const UNIT_SWAP: u64 = 512 << 20;

/// The config every case runs: a tight jail, a hog that allocates 300M under it, a calm
/// run beside it, and two that wait, one under the jail and one under no jail at all.
/// `tail` holds a newline-free stream whole, so the hog needs nothing beyond coreutils.
///
/// Every service keeps its runs (`keep_runs Always`): under the default, `On_Fail`, a clean
/// run's dir would live under the host temp dir, shared by name with any other daemon's
/// `runs/<service>`, and be deleted when the run ends, so calm's `run.log` would never reach
/// `$AFKD_HOME/runs/` for the test to read.
fn config(work: &Path) -> String {
    let work = work.display();
    format!(
        r#"import "afkd"; import "svc:manual"

tight :: jail {{
  network    []
  read_only  "/usr", "/etc"
  read_write "{work}"
  memory     "64M"
  swap       "16M"
}}

hog :: service(manual) {{
  work_dir "{work}"
  keep_runs Always
  jail     tight
  on_run proc(run: afkd.Run) {{
    $ echo "膨張 — swelling"; head -c 300M /dev/zero | tail > /dev/null
  }}
}}

calm :: service(manual) {{
  work_dir "{work}"
  keep_runs Always
  jail     tight
  on_run proc(run: afkd.Run) {{
    $ sleep 2; echo "穏やか — done"
  }}
}}

held :: service(manual) {{
  work_dir "{work}"
  keep_runs Always
  jail     tight
  on_run proc(run: afkd.Run) {{
    $ sleep 30
  }}
}}

free :: service(manual) {{
  work_dir "{work}"
  keep_runs Always
  on_run proc(run: afkd.Run) {{
    $ sleep 30
  }}
}}
"#
    )
}

/// The budget for a call made only to build a failure message, so a failing case never
/// waits long on the daemon that already failed it.
const SEEN_BUDGET: Duration = Duration::from_secs(10);

/// The least time left in a wait for another call to be worth making. Under it a wait has
/// run out its budget, which is a timeout, not a hang of the call that would be starved.
const MIN_CALL: Duration = Duration::from_secs(2);

/// Runs `cmd` with stdin closed and stdout and stderr piped, and collects its output within
/// `budget`. A command that gives no answer in time is killed with `SIGKILL` and reported as
/// an `Err` naming it, so no call on a stuck daemon or user manager can hang the test binary.
fn output_within(cmd: &mut Command, budget: Duration) -> Result<Output, String> {
    let name = format!("{cmd:?}");
    let child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{name} could not start: {e}"))?;
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(budget) {
        Ok(Ok(out)) => Ok(out),
        Ok(Err(e)) => Err(format!("{name} could not be read: {e}")),
        Err(_) => {
            // SAFETY: `kill` with a valid signal number. The thread may reap the child
            // between the timeout and this call, so `pid` could in theory name another
            // process: the same small race `common::wait_or_kill` accepts.
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
            Err(format!("{name} gave no answer within {budget:?}"))
        }
    }
}

/// The time left until `deadline`, which a call inside a wait is given in place of a whole
/// budget, so the wait as a whole cannot outlast it.
fn left(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

/// Why this host cannot run the live cases, or `None` when it can.
fn unusable() -> Option<String> {
    let controllers =
        std::fs::read_to_string("/sys/fs/cgroup/cgroup.controllers").unwrap_or_default();
    if !controllers.split_whitespace().any(|c| c == "memory") {
        return Some("cgroup v2 offers no memory controller here (or there is no /sys)".into());
    }
    let delegated = output_within(
        Command::new("systemd-run").args([
            "--user",
            "--wait",
            "--quiet",
            "--collect",
            "-p",
            "Delegate=yes",
            "true",
        ]),
        BUDGET,
    );
    match delegated {
        Ok(out) if out.status.success() => {}
        Ok(out) => {
            return Some(format!(
                "the user manager cannot run a delegated transient unit: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Err(why) => {
            return Some(format!(
                "the user manager cannot run a delegated transient unit: {why}"
            ));
        }
    }
    if !sandbox_confinement_usable_within(BUDGET) {
        return Some("bwrap cannot confine here".into());
    }
    None
}

/// The gate: run, or say loudly why not.
fn live(case: &str) -> bool {
    match unusable() {
        None => true,
        Some(why) => {
            skip_or_fail(case, &why);
            false
        }
    }
}

/// Announces a skip of `case` on `why` — loudly by default, **fatally** under
/// `AFKD_LIVE_MEMORY=require`. Without the escalation these cases pass while asserting
/// nothing on a host that cannot run them, so nothing tells "the memory ceiling held" from
/// "the test quietly stopped running"; CI sets the variable and finds out.
fn skip_or_fail(case: &str, why: &str) {
    assert!(
        std::env::var_os("AFKD_LIVE_MEMORY").is_none_or(|v| v != "require"),
        "AFKD_LIVE_MEMORY=require, but e2e_memory_ceiling::{case} cannot run here: {why}"
    );
    eprintln!(
        "SKIP e2e_memory_ceiling::{case}: {why}. The hermetic proof is afkd_system's \
         cgroup/subprocess/command/agent tests over a fake tree."
    );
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
        std::fs::write(afkd.join("daemon.afk"), config(&work)).expect("write the config");
        let name = format!(
            "afkd-e2e-mem-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::var("PATH").unwrap_or_default();
        // Held from here on, so a `systemd-run` that gives no answer still has its unit
        // stopped, whether or not it got as far as creating it.
        let unit = Self { name, home };
        let name = &unit.name;
        // `TimeoutStopSec` makes systemd escalate to SIGKILL on its own when a stop hangs.
        let started = output_within(
            Command::new("systemd-run")
                .args(["--user", "--quiet", "--collect", "--unit", name.as_str()])
                .args(["-p", "Delegate=yes", "-p", "OOMPolicy=continue"])
                .args(["-p", "TimeoutStopSec=10s"])
                .args(["-p", &format!("MemoryMax={UNIT_MEMORY}")])
                .args(["-p", &format!("MemorySwapMax={UNIT_SWAP}")])
                .args(["-p", &format!("WorkingDirectory={}", work.display())])
                .arg(format!("--setenv=AFKD_HOME={}", afkd.display()))
                .arg(format!("--setenv=PATH={path}"))
                .arg(afkd_path())
                .arg("--managed"),
            BUDGET,
        );
        let started = started.unwrap_or_else(|why| panic!("systemd-run for {name}: {why}"));
        assert!(
            started.status.success(),
            "systemd-run could not start {name}: {}",
            String::from_utf8_lossy(&started.stderr)
        );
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

    /// One client invocation against this daemon, `Err` when it gives no answer within
    /// `budget`: past its handshake the client reads with no timeout of its own.
    fn try_afkd(&self, args: &[&str], budget: Duration) -> Result<Output, String> {
        let mut cmd = Command::new(afk_path());
        clear_layout_env(&mut cmd)
            .env("AFKD_HOME", self.afkd_home())
            .args(args);
        output_within(&mut cmd, budget)
    }

    /// [`try_afkd`](Self::try_afkd), panicking with the daemon's log when it gives no answer.
    fn afkd(&self, args: &[&str], budget: Duration) -> Output {
        self.try_afkd(args, budget)
            .unwrap_or_else(|why| panic!("afk {args:?}: {why}\ndaemon.log:\n{}", self.daemon_log()))
    }

    /// `systemctl --user ARGS UNIT`'s trimmed stdout, `Err` when it gives no answer within
    /// `budget`.
    fn try_systemctl(&self, args: &[&str], budget: Duration) -> Result<String, String> {
        let mut cmd = Command::new("systemctl");
        cmd.arg("--user")
            .args(args)
            .arg(format!("{}.service", self.name));
        output_within(&mut cmd, budget)
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    /// [`try_systemctl`](Self::try_systemctl), panicking with the daemon's log when it gives
    /// no answer.
    fn systemctl(&self, args: &[&str], budget: Duration) -> String {
        self.try_systemctl(args, budget).unwrap_or_else(|why| {
            panic!(
                "systemctl {args:?}: {why}\ndaemon.log:\n{}",
                self.daemon_log()
            )
        })
    }

    /// Every run leaf under the unit's `runs/`, with its `memory.max` and `memory.swap.max`;
    /// `Err` when `systemctl` gives no answer within `budget`.
    fn leaves(&self, budget: Duration) -> Result<Vec<(PathBuf, u64, u64)>, String> {
        let group = self.try_systemctl(&["show", "-p", "ControlGroup", "--value"], budget)?;
        let runs = PathBuf::from(format!("/sys/fs/cgroup{group}/runs"));
        let read = |path: PathBuf| {
            std::fs::read_to_string(path)
                .ok()
                .and_then(|text| text.trim().parse::<u64>().ok())
        };
        Ok(std::fs::read_dir(runs).map_or_default(|entries| {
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
        }))
    }

    /// What a failing case saw, for its message: for each of `services` every
    /// `runs/<service>/*/run.log` and `afk runs <service>`, then `daemon.log` and the run
    /// leaves. Each call it makes is bounded by [`SEEN_BUDGET`] and a failure of one is
    /// printed in its place, so this never hangs or panics.
    fn seen(&self, services: &[&str]) -> String {
        use std::fmt::Write as _;
        let mut out = String::new();
        for service in services {
            let dir = self.afkd_home().join("runs").join(service);
            let mut logs: Vec<PathBuf> = std::fs::read_dir(&dir).map_or_default(|entries| {
                entries
                    .flatten()
                    .map(|e| e.path().join("run.log"))
                    .filter(|log| log.is_file())
                    .collect()
            });
            logs.sort();
            if logs.is_empty() {
                let _ = writeln!(out, "--- no run.log under {}/*/", dir.display());
            }
            for log in logs {
                let body = std::fs::read_to_string(&log).unwrap_or_default();
                let _ = writeln!(out, "--- {}:\n{body}", log.display());
            }
            let mut traces: Vec<PathBuf> = std::fs::read_dir(&dir).map_or_default(|entries| {
                entries
                    .flatten()
                    .map(|e| e.path().join("trace.jsonl"))
                    .filter(|trace| trace.is_file())
                    .collect()
            });
            traces.sort();
            for trace in traces {
                let body = std::fs::read_to_string(&trace).unwrap_or_default();
                let failed: Vec<&str> = body
                    .lines()
                    .filter(|line| line.starts_with(r#"{"ev":"failed""#))
                    .collect();
                let _ = writeln!(
                    out,
                    "--- {} failed events:\n{}",
                    trace.display(),
                    failed.join("\n")
                );
            }
            let listing = match self.try_afkd(&["runs", service], SEEN_BUDGET) {
                Ok(o) => format!(
                    "{}{}",
                    String::from_utf8_lossy(&o.stdout),
                    String::from_utf8_lossy(&o.stderr)
                ),
                Err(why) => why,
            };
            let _ = writeln!(out, "--- afk runs {service}:\n{listing}");
        }
        let _ = writeln!(out, "--- daemon.log:\n{}", self.daemon_log());
        let leaves = match self.leaves(SEEN_BUDGET) {
            Ok(leaves) => format!("{leaves:?}"),
            Err(why) => why,
        };
        let _ = writeln!(out, "--- leaves: {leaves}");
        out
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

    /// The first `trace.jsonl` of `service` with a `failed` event whose `error` is `reason`
    /// whole, waited for up to [`BUDGET`]. The run.log cuts each line at the narration's
    /// width, and the trace keeps the event's text uncut.
    fn failed_with(&self, service: &str, reason: &str) -> Option<String> {
        let deadline = Instant::now() + BUDGET;
        let runs = self.afkd_home().join("runs").join(service);
        loop {
            let found = std::fs::read_dir(&runs).ok().and_then(|entries| {
                entries
                    .flatten()
                    .filter_map(|e| std::fs::read_to_string(e.path().join("trace.jsonl")).ok())
                    .find(|trace| {
                        trace
                            .lines()
                            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                            .any(|event| event["ev"] == "failed" && event["error"] == reason)
                    })
            });
            if found.is_some() || Instant::now() >= deadline {
                return found;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// `afk runs SERVICE`, waited for until its newest row reads `outcome`, for up to
    /// [`BUDGET`] in all. The deadline is checked before each call, and a call is only made
    /// with at least [`MIN_CALL`] left, so a plain timeout returns the last real answer and
    /// only a client that gave no answer in a meaningful share of the budget is reported as
    /// a hang: then what comes back is that reason, which no row can match, so the caller's
    /// assert fails with it.
    fn wait_for_outcome(&self, service: &str, outcome: &str) -> String {
        let deadline = Instant::now() + BUDGET;
        let mut last = String::new();
        while left(deadline) >= MIN_CALL {
            last = match self.try_afkd(&["runs", service], left(deadline)) {
                Ok(out) => String::from_utf8_lossy(&out.stdout).into_owned(),
                Err(why) => return why,
            };
            if last
                .lines()
                .nth(1)
                .is_some_and(|row| row.ends_with(outcome))
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        last
    }
}

impl Drop for Unit {
    /// Stops the unit within [`BUDGET`], and when that gets no answer SIGKILLs it, also
    /// bounded, saying so on stderr. Never panics: it may run during an unwind.
    fn drop(&mut self) {
        let unit = format!("{}.service", self.name);
        let stopped = output_within(
            Command::new("systemctl").args(["--user", "stop", &unit]),
            BUDGET,
        );
        let Err(why) = stopped else {
            return;
        };
        eprintln!("e2e_memory_ceiling: stopping {unit} failed ({why}); sending SIGKILL");
        let killed = output_within(
            Command::new("systemctl").args(["--user", "kill", "--signal=SIGKILL", &unit]),
            BUDGET,
        );
        match killed {
            Ok(out) if out.status.success() => eprintln!("e2e_memory_ceiling: killed {unit}"),
            Ok(out) => eprintln!(
                "e2e_memory_ceiling: killing {unit} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
            Err(why) => eprintln!("e2e_memory_ceiling: killing {unit} failed: {why}"),
        }
    }
}

/// Two runs under the tight jail at once; the one that allocates past its 64M is
/// OOM-killed alone, its run.log names the OOM and its trace keeps the whole reason, the
/// other finishes, and the daemon stays up.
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
        let out = unit.afkd(&["run", service], BUDGET);
        assert!(out.status.success(), "afk run {service}: {out:?}");
    }
    let services = ["hog", "calm"];

    let hog = unit.run_log_with("hog", "out of memory");
    assert!(
        hog.is_some(),
        "hog's run.log names the OOM\n{}",
        unit.seen(&services)
    );
    let trace = unit.failed_with("hog", "out of memory: killed at its 64M memory ceiling");
    assert!(
        trace.is_some(),
        "hog's trace keeps the whole OOM reason\n{}",
        unit.seen(&services)
    );
    let runs = unit.wait_for_outcome("hog", "failed");
    assert!(
        runs.lines()
            .nth(1)
            .is_some_and(|row| row.ends_with("failed")),
        "hog's newest run failed; afk runs hog said:\n{runs}\n{}",
        unit.seen(&services)
    );

    let calm = unit.run_log_with("calm", "穏やか — done");
    assert!(
        calm.is_some(),
        "calm ran to its end beside the hog\n{}",
        unit.seen(&services)
    );
    let runs = unit.wait_for_outcome("calm", "ok");
    assert!(
        runs.lines().nth(1).is_some_and(|row| row.ends_with("ok")),
        "calm's newest run is ok; afk runs calm said:\n{runs}\n{}",
        unit.seen(&services)
    );

    assert_eq!(
        unit.systemctl(&["is-active"], BUDGET),
        "active",
        "the unit survived\n{}",
        unit.seen(&services)
    );
    assert!(
        unit.afkd(&["status"], BUDGET).status.success(),
        "the daemon still answers\n{}",
        unit.seen(&services)
    );
}

/// Live: a leaf carries both ceilings, so a run cannot swap past its memory one;
/// and a run under no jail gets the default, 80 % of the unit's own caps or less. The hog's
/// trace keeps the whole OOM reason.
#[test]
fn a_run_cannot_swap_past_its_ceiling() {
    if !live("a_run_cannot_swap_past_its_ceiling") {
        return;
    }
    let unit = Unit::start();
    for service in ["held", "free"] {
        let out = unit.afkd(&["run", service], BUDGET);
        assert!(out.status.success(), "afk run {service}: {out:?}");
    }
    let services = ["held", "free", "hog"];
    let deadline = Instant::now() + BUDGET;
    // The deadline is checked before each call, so a second leaf that never comes ends the
    // wait with the last real listing for the asserts below, not with a call starved of
    // time and reported as a hang.
    let mut leaves = Vec::new();
    while left(deadline) >= MIN_CALL {
        leaves = unit.leaves(left(deadline)).unwrap_or_else(|why| {
            panic!("listing the run leaves: {why}\n{}", unit.seen(&services))
        });
        if leaves.len() >= 2 {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        leaves
            .iter()
            .any(|(_, memory, swap)| (*memory, *swap) == (TIGHT_MEMORY, TIGHT_SWAP)),
        "the jailed run's leaf carries both of its ceilings: {leaves:?}\n{}",
        unit.seen(&services)
    );
    let free = leaves
        .iter()
        .find(|(_, memory, _)| *memory != TIGHT_MEMORY)
        .unwrap_or_else(|| {
            panic!(
                "no default-capped leaf: {leaves:?}\n{}",
                unit.seen(&services)
            )
        });
    assert!(
        free.1 * 5 <= UNIT_MEMORY * 4 && free.2 * 5 <= UNIT_SWAP * 4,
        "the default is at most 80 % of the unit's caps: {free:?}\n{}",
        unit.seen(&services)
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
    let out = unit.afkd(&["run", "hog"], BUDGET);
    assert!(out.status.success(), "afk run hog: {out:?}");
    assert!(
        unit.failed_with("hog", "out of memory: killed at its 64M memory ceiling")
            .is_some(),
        "the hog is killed at its ceiling, swap or no swap\n{}",
        unit.seen(&services)
    );
    assert_eq!(
        unit.systemctl(&["is-active"], BUDGET),
        "active",
        "the unit survived\n{}",
        unit.seen(&services)
    );
}
