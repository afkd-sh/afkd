//! Live memory-ceiling and run-scope tests: the real binary as a transient systemd **user**
//! unit, so each of its runs is a transient scope of its own on the same user manager, with a
//! real `MemoryMax=` and `MemorySwapMax=`, a real kernel OOM kill and a real `BindsTo=` on
//! the unit (ADR-0058).
//!
//! Gated, and loudly skipped when the host cannot: cgroup v2 must offer the memory
//! controller, the user manager must run a transient scope with `OOMPolicy=` and both
//! ceilings, and `bwrap` must be able to confine. A jail with no `/sys` and no
//! user bus is such a host; the hermetic proof is `afkd_system`'s `cgroup`,
//! `subprocess`, `command` and `agent` tests over a fake manager, and `e2e_doctor` /
//! `e2e_headless` / `e2e_service_sandbox` for the uncapped verdict through the real daemon.
//! [`the_live_config_is_valid`] is not live: it validates the config every case runs, so the
//! afk text is checked where the others skip.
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

/// The budget for each wait on the live daemon.
const BUDGET: Duration = Duration::from_secs(60);

/// How long a process a run left behind, or a scope, may take to go once its end is ordered.
const GONE: Duration = Duration::from_secs(5);

/// The tight jail's ceilings, as the config writes them and as `MemoryMax=` and
/// `MemorySwapMax=` read them.
const TIGHT_MEMORY: u64 = 64 << 20;
const TIGHT_SWAP: u64 = 16 << 20;

/// The unit's own caps, which bound the default ceiling at 80 % of each.
const UNIT_MEMORY: u64 = 2 << 30;
const UNIT_SWAP: u64 = 512 << 20;

/// The config every case runs: a tight jail, a hog that allocates 300M under it, a calm
/// run beside it, two that wait, one under the jail and one under no jail at all, and three
/// that leave a process behind: `leaver` a backgrounded one, `drained` a detached one after a
/// step that outlasts a stop, and `keeper` a detached one that ignores `SIGTERM`. The four
/// `left_*` leave a process in a session of its own holding a command's output: after a
/// command that ends, one past its limit, one in a cancelled branch and one in a jailed
/// block. That process is a shell whose `$0` is `<service>.left` in the work dir, and the
/// command goes on only once it is up.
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

leaver :: service(manual) {{
  work_dir "{work}"
  keep_runs Always
  on_run proc(run: afkd.Run) {{
    $ sleep 300 > /dev/null 2>&1 & echo $! > {work}/leaver.pid
  }}
}}

drained :: service(manual) {{
  work_dir "{work}"
  keep_runs Always
  on_run proc(run: afkd.Run) {{
    $ sleep 4
    $ echo "後 — after the drain"
    if Err(e) := sh("echo $$ > {work}/drained.pid; exec sleep 300", detached=true, capture=false) {{
      fail("detached: #{{e.message}}")
    }}
  }}
}}

keeper :: service(manual) {{
  work_dir "{work}"
  keep_runs Always
  on_run proc(run: afkd.Run) {{
    if Err(e) := sh("echo $$ > {work}/keeper.pid; trap '' TERM; while :; do sleep 1; done", detached=true, capture=false) {{
      fail("detached: #{{e.message}}")
    }}
  }}
}}

left_ended :: service(manual) {{
  work_dir "{work}"
  keep_runs Always
  on_run proc(run: afkd.Run) {{
    $ setsid sh -c 'touch $0.up; while :; do sleep 1; done' {work}/left_ended.left & until [ -e {work}/left_ended.left.up ]; do sleep 0.1; done
    $ touch {work}/left_ended.returned; sleep 30
  }}
}}

left_overdue :: service(manual) {{
  work_dir "{work}"
  keep_runs Always
  on_run proc(run: afkd.Run) {{
    _ = sh("setsid sh -c 'touch $0.up; while :; do sleep 1; done' {work}/left_overdue.left & sleep 300", timeout=2s)
    $ touch {work}/left_overdue.returned; sleep 30
  }}
}}

left_cancelled :: service(manual) {{
  work_dir "{work}"
  keep_runs Always
  on_run proc(run: afkd.Run) {{
    parallel {{
      $ setsid sh -c 'touch $0.up; while :; do sleep 1; done' {work}/left_cancelled.left & sleep 300
      $ until [ -e {work}/left_cancelled.left.up ]; do sleep 0.1; done; false
    }}
  }}
}}

left_jailed :: service(manual) {{
  work_dir "{work}"
  keep_runs Always
  on_run proc(run: afkd.Run) {{
    jailed tight {{
      $ setsid sh -c 'touch $0.up; while :; do sleep 1; done' {work}/left_jailed.left & until [ -e {work}/left_jailed.left.up ]; do sleep 0.1; done
    }}
    $ touch {work}/left_jailed.returned; sleep 30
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

/// Whether `check` holds within `budget`, tried every 100 ms.
fn within(budget: Duration, mut check: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + budget;
    loop {
        if check() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Whether the process `pid` is still there: a zombie is gone, as far as its scope goes.
fn alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().next())
            != Some("Z")
    })
}

/// Whether some process has `arg` as one of its arguments, whole.
fn running_with(arg: &Path) -> bool {
    std::fs::read_dir("/proc")
        .expect("read /proc")
        .flatten()
        .filter_map(|entry| std::fs::read(entry.path().join("cmdline")).ok())
        .any(|cmdline| {
            cmdline
                .split(|&byte| byte == 0)
                .any(|one| one == arg.as_os_str().as_encoded_bytes())
        })
}

/// The pid a run wrote to `file`, waited for up to [`BUDGET`].
fn pid_in(file: &Path) -> Option<u32> {
    let mut pid = None;
    within(BUDGET, || {
        pid = std::fs::read_to_string(file)
            .ok()
            .and_then(|text| text.trim().parse().ok());
        pid.is_some()
    });
    pid
}

/// `systemctl --user ARGS`'s trimmed stdout, `Err` when it gives no answer within `budget`.
fn systemctl_user(args: &[&str], budget: Duration) -> Result<String, String> {
    output_within(Command::new("systemctl").arg("--user").args(args), budget)
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// Why this host cannot run the live cases, or `None` when it can.
fn unusable() -> Option<String> {
    let controllers =
        std::fs::read_to_string("/sys/fs/cgroup/cgroup.controllers").unwrap_or_default();
    if !controllers.split_whitespace().any(|c| c == "memory") {
        return Some("cgroup v2 offers no memory controller here (or there is no /sys)".into());
    }
    let scope = output_within(
        Command::new("systemd-run").args([
            "--user",
            "--scope",
            "--quiet",
            "--collect",
            "-p",
            "OOMPolicy=continue",
            "-p",
            "MemoryMax=64M",
            "-p",
            "MemorySwapMax=16M",
            "true",
        ]),
        BUDGET,
    );
    match scope {
        Ok(out) if out.status.success() => {}
        Ok(out) => {
            return Some(format!(
                "the user manager cannot run a capped transient scope: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Err(why) => {
            return Some(format!(
                "the user manager cannot run a capped transient scope: {why}"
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
         cgroup/subprocess/command/agent tests over a fake manager."
    );
}

/// One live daemon: a transient user unit holding the real binary, rooted in a fresh
/// `AFKD_HOME`. Stopped when dropped, so a failing case leaves no unit behind.
struct Unit {
    name: String,
    home: tempfile::TempDir,
    /// The daemon's `MainPID` once it was up, which names its scopes: `afkd-<pid>-*`.
    main_pid: u32,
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
        let mut unit = Self {
            name,
            home,
            main_pid: 0,
        };
        let name = &unit.name;
        // `TimeoutStopSec` makes systemd escalate to SIGKILL on its own when a stop hangs, and
        // is the bound a restart is measured against. The restart is the unit's, as the
        // packaged one's is: `Restart=always`, a second after the daemon exits.
        let started = output_within(
            Command::new("systemd-run")
                .args(["--user", "--quiet", "--collect", "--unit", name.as_str()])
                .args(["-p", "Restart=always", "-p", "RestartSec=1"])
                .args(["-p", "TimeoutStopSec=10s"])
                .args(["-p", &format!("MemoryMax={UNIT_MEMORY}")])
                .args(["-p", &format!("MemorySwapMax={UNIT_SWAP}")])
                .args(["-p", &format!("WorkingDirectory={}", work.display())])
                .arg(format!("--setenv=AFKD_HOME={}", afkd.display()))
                .arg(format!("--setenv=PATH={path}"))
                .arg(afkd_path()),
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
        unit.main_pid = unit
            .main_pid_now(BUDGET)
            .unwrap_or_else(|why| panic!("{}'s MainPID: {why}", unit.name));
        unit
    }

    fn afkd_home(&self) -> PathBuf {
        self.home.path().join("afkd")
    }

    /// The directory the config's services work in and leave their pid files in.
    fn work(&self) -> PathBuf {
        self.home.path().join("work")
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
        let unit = format!("{}.service", self.name);
        systemctl_user(&[args, &[unit.as_str()]].concat(), budget)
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

    /// The unit's `MainPID` now, which a restart changes; `Err` when `systemctl` gives no
    /// answer within `budget` or the unit has no main process.
    fn main_pid_now(&self, budget: Duration) -> Result<u32, String> {
        let pid = self.try_systemctl(&["show", "-p", "MainPID", "--value"], budget)?;
        match pid.parse::<u32>() {
            Ok(pid) if pid != 0 => Ok(pid),
            _ => Err(format!("no main process: {pid:?}")),
        }
    }

    /// Every run scope of the daemon whose `MainPID` was `main_pid`, loaded in the user
    /// manager, with its `MemoryMax=` and `MemorySwapMax=`; `Err` when `systemctl` gives no
    /// answer within `budget`.
    fn scopes_of(main_pid: u32, budget: Duration) -> Result<Vec<(String, u64, u64)>, String> {
        let mut scopes = Vec::new();
        for name in Self::scope_names(main_pid, budget)? {
            let shown = systemctl_user(
                &["show", "-p", "MemoryMax", "-p", "MemorySwapMax", &name],
                budget,
            )?;
            let property = |key: &str| {
                shown
                    .lines()
                    .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
                    .and_then(|value| value.parse::<u64>().ok())
            };
            // A scope that went between the listing and the read has no ceilings to give.
            if let (Some(memory), Some(swap)) = (property("MemoryMax"), property("MemorySwapMax")) {
                scopes.push((name, memory, swap));
            }
        }
        Ok(scopes)
    }

    /// [`scopes_of`](Self::scopes_of) this daemon's first life.
    fn scopes(&self, budget: Duration) -> Result<Vec<(String, u64, u64)>, String> {
        Self::scopes_of(self.main_pid, budget)
    }

    /// Whether no scope of the daemon whose `MainPID` was `main_pid` is loaded, within `budget`.
    fn no_scope_of(main_pid: u32, budget: Duration) -> bool {
        within(budget, || {
            Self::scope_names(main_pid, SEEN_BUDGET).is_ok_and(|names| names.is_empty())
        })
    }

    /// The names of the run scopes of the daemon whose `MainPID` was `main_pid` that are loaded
    /// in the user manager; `Err` when `systemctl` gives no answer within `budget`.
    fn scope_names(main_pid: u32, budget: Duration) -> Result<Vec<String>, String> {
        let pattern = format!("afkd-{main_pid}-*");
        let listing = systemctl_user(
            &[
                "list-units",
                "--all",
                "--plain",
                "--no-legend",
                "--type=scope",
                &pattern,
            ],
            budget,
        )?;
        Ok(listing
            .lines()
            .filter_map(|line| line.split_whitespace().next())
            .map(str::to_owned)
            .collect())
    }

    /// What a failing case saw, for its message: for each of `services` every
    /// `runs/<service>/*/run.log` and `afk runs <service>`, then `daemon.log` and the run
    /// scopes. Each call it makes is bounded by [`SEEN_BUDGET`] and a failure of one is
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
        let scopes = match self.scopes(SEEN_BUDGET) {
            Ok(scopes) => format!("{scopes:?}"),
            Err(why) => why,
        };
        let _ = writeln!(out, "--- scopes: {scopes}");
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

/// Not live: the config every case runs is valid afk, so a slip in its text reddens the
/// builder and not only the one host that runs the cases.
#[test]
fn the_live_config_is_valid() {
    let dir = dir_with_config(&config(Path::new("/var/tmp/afkd-live-work")));
    let out = run_subcommand(dir.path(), "validate");
    assert!(
        out.status.success(),
        "afk validate refused the config:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Two runs under the tight jail at once; the one that allocates past its 64M is
/// OOM-killed alone, its run.log names the OOM and its trace keeps the whole reason, the
/// other finishes, and the daemon stays up. With swap on the host a memory cap alone would
/// let the hog swap its 300M and finish, so its kill proves the swap cap too.
#[test]
fn one_run_over_its_ceiling_dies_alone() {
    if !live("one_run_over_its_ceiling_dies_alone") {
        return;
    }
    let unit = Unit::start();
    let log = unit.daemon_log();
    assert!(
        log.contains("memory: each run capped at"),
        "a daemon under a user manager caps its runs; daemon.log:\n{log}"
    );
    for service in ["hog", "calm"] {
        let out = unit.afkd(&["run", service], BUDGET);
        assert!(out.status.success(), "afk run {service}: {out:?}");
    }
    let services = ["hog", "calm"];
    // With swap on the host, the swap cap is what kills the hog.
    let swap_total = std::fs::read_to_string("/proc/meminfo")
        .unwrap_or_default()
        .lines()
        .find_map(|l| l.strip_prefix("SwapTotal:"))
        .and_then(|rest| rest.split_whitespace().next()?.parse::<u64>().ok())
        .unwrap_or(0);
    if swap_total == 0 {
        eprintln!(
            "NOTE e2e_memory_ceiling::one_run_over_its_ceiling_dies_alone: this host has no \
             swap, so the hog's kill proves only the memory cap here"
        );
    }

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

/// Live: a jailed run's scope carries both of its jail's ceilings, and a run under no jail
/// gets the default, 80 % of the unit's own caps or less.
#[test]
fn a_runs_scope_carries_its_jails_ceilings_or_the_default() {
    if !live("a_runs_scope_carries_its_jails_ceilings_or_the_default") {
        return;
    }
    let unit = Unit::start();
    for service in ["held", "free"] {
        let out = unit.afkd(&["run", service], BUDGET);
        assert!(out.status.success(), "afk run {service}: {out:?}");
    }
    let services = ["held", "free"];
    let deadline = Instant::now() + BUDGET;
    // The deadline is checked before each call, so a second scope that never comes ends the
    // wait with the last real listing for the asserts below, not with a call starved of
    // time and reported as a hang.
    let mut scopes = Vec::new();
    while left(deadline) >= MIN_CALL {
        scopes = unit.scopes(left(deadline)).unwrap_or_else(|why| {
            panic!("listing the run scopes: {why}\n{}", unit.seen(&services))
        });
        if scopes.len() >= 2 {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        scopes
            .iter()
            .any(|(_, memory, swap)| (*memory, *swap) == (TIGHT_MEMORY, TIGHT_SWAP)),
        "the jailed run's scope carries both of its ceilings: {scopes:?}\n{}",
        unit.seen(&services)
    );
    let free = scopes
        .iter()
        .find(|(_, memory, _)| *memory != TIGHT_MEMORY)
        .unwrap_or_else(|| {
            panic!(
                "no default-capped scope: {scopes:?}\n{}",
                unit.seen(&services)
            )
        });
    assert!(
        free.1 * 5 <= UNIT_MEMORY * 4 && free.2 * 5 <= UNIT_SWAP * 4,
        "the default is at most 80 % of the unit's caps: {free:?}\n{}",
        unit.seen(&services)
    );
}

/// Live: a run that backgrounds a process and ends has none left, since its scope is killed
/// with it, and no scope of the daemon is left loaded.
#[test]
fn a_run_that_leaves_a_process_behind_has_none_left_once_it_ends() {
    if !live("a_run_that_leaves_a_process_behind_has_none_left_once_it_ends") {
        return;
    }
    let unit = Unit::start();
    let out = unit.afkd(&["run", "leaver"], BUDGET);
    assert!(out.status.success(), "afk run leaver: {out:?}");
    let runs = unit.wait_for_outcome("leaver", "ok");
    assert!(
        runs.lines().nth(1).is_some_and(|row| row.ends_with("ok")),
        "leaver's run is ok; afk runs leaver said:\n{runs}\n{}",
        unit.seen(&["leaver"])
    );
    let pid = pid_in(&unit.work().join("leaver.pid"))
        .unwrap_or_else(|| panic!("the run wrote no pid\n{}", unit.seen(&["leaver"])));
    assert!(
        within(GONE, || !alive(pid)),
        "the process the run left behind (pid {pid}) outlived it\n{}",
        unit.seen(&["leaver"])
    );
    assert!(
        Unit::no_scope_of(unit.main_pid, GONE),
        "a run scope is still loaded\n{}",
        unit.seen(&["leaver"])
    );
}

/// Live: what a command leaves behind goes with its scope when the command ends, past its
/// limit, in a cancelled branch and in a jail: in each run that goes on, while it still does.
#[test]
fn a_command_takes_what_it_left_with_it_however_it_ends() {
    if !live("a_command_takes_what_it_left_with_it_however_it_ends") {
        return;
    }
    let unit = Unit::start();
    let services = [
        "left_ended",
        "left_overdue",
        "left_cancelled",
        "left_jailed",
    ];
    for service in services {
        let out = unit.afkd(&["run", service], BUDGET);
        assert!(out.status.success(), "afk run {service}: {out:?}");
    }
    for service in services {
        let left = unit.work().join(format!("{service}.left"));
        // The cancelled branch fails its run; the others go on past the command.
        if service == "left_cancelled" {
            let runs = unit.wait_for_outcome(service, "failed");
            assert!(
                runs.lines()
                    .nth(1)
                    .is_some_and(|row| row.ends_with("failed")),
                "{runs}\n{}",
                unit.seen(&[service])
            );
        } else {
            assert!(
                wait_for(&unit.work().join(format!("{service}.returned")), BUDGET),
                "{service}'s command never returned\n{}",
                unit.seen(&[service])
            );
        }
        assert!(
            unit.work().join(format!("{service}.left.up")).exists(),
            "{service} left no process\n{}",
            unit.seen(&[service])
        );
        assert!(
            within(GONE, || !running_with(&left)),
            "what {service}'s command left outlived it\n{}",
            unit.seen(&[service])
        );
    }
}

/// Live: a stop of the unit lets the run in flight finish, and its last steps are still given
/// a scope of their own while the unit drains; then every scope goes with the unit, the
/// process the run detached among them.
#[test]
fn stopping_the_unit_finishes_the_run_in_flight_then_stops_every_scope() {
    if !live("stopping_the_unit_finishes_the_run_in_flight_then_stops_every_scope") {
        return;
    }
    let unit = Unit::start();
    let out = unit.afkd(&["run", "drained"], BUDGET);
    assert!(out.status.success(), "afk run drained: {out:?}");
    let first = within(BUDGET, || {
        unit.scopes(SEEN_BUDGET)
            .is_ok_and(|scopes| !scopes.is_empty())
    });
    assert!(
        first,
        "the run's first step never got a scope\n{}",
        unit.seen(&["drained"])
    );

    unit.systemctl(&["stop"], BUDGET);

    let after = unit.run_log_with("drained", "後 — after the drain");
    assert!(
        after.is_some(),
        "the run in flight finished its steps through the stop\n{}",
        unit.seen(&["drained"])
    );
    let pid = pid_in(&unit.work().join("drained.pid"))
        .unwrap_or_else(|| panic!("the run detached nothing\n{}", unit.seen(&["drained"])));
    assert!(
        within(Duration::from_secs(10), || !alive(pid)),
        "the process the run detached (pid {pid}) outlived the unit\n{}",
        unit.seen(&["drained"])
    );
    assert!(
        Unit::no_scope_of(unit.main_pid, Duration::from_secs(10)),
        "a scope of the stopped daemon is still loaded\n{}",
        unit.seen(&["drained"])
    );
}

/// Live: a run leaves a detached process that ignores `SIGTERM`, and the unit's daemon is told
/// to end: systemd restarts it at once, well inside the unit's `TimeoutStopSec`, since the
/// process is in a scope that dies with the daemon and not in the unit's own cgroup, which
/// systemd would wait on until the stop timeout.
#[test]
fn a_restart_is_immediate_though_a_run_left_a_process_behind() {
    if !live("a_restart_is_immediate_though_a_run_left_a_process_behind") {
        return;
    }
    let unit = Unit::start();
    let out = unit.afkd(&["run", "keeper"], BUDGET);
    assert!(out.status.success(), "afk run keeper: {out:?}");
    let pid = pid_in(&unit.work().join("keeper.pid"))
        .unwrap_or_else(|| panic!("the run kept nothing\n{}", unit.seen(&["keeper"])));
    assert!(alive(pid), "the kept process runs");

    let asked = Instant::now();
    unit.systemctl(&["kill", "--kill-whom=main", "--signal=SIGTERM"], BUDGET);
    let restarted = within(GONE, || {
        unit.main_pid_now(SEEN_BUDGET)
            .is_ok_and(|now| now != unit.main_pid)
    });
    assert!(
        restarted,
        "no new main process within {GONE:?}\n{}",
        unit.seen(&["keeper"])
    );
    assert!(
        asked.elapsed() < Duration::from_secs(10),
        "the restart waited out the stop timeout: {:?}",
        asked.elapsed()
    );
    assert!(
        within(GONE, || !alive(pid)),
        "the process the run kept (pid {pid}) outlived its daemon\n{}",
        unit.seen(&["keeper"])
    );
    let answers = within(BUDGET, || {
        unit.try_afkd(&["status"], SEEN_BUDGET)
            .is_ok_and(|out| out.status.success())
    });
    assert!(
        answers,
        "the restarted daemon does not answer\n{}",
        unit.seen(&["keeper"])
    );
}
