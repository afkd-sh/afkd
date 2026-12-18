//! The service manager afkd asks for a scope per run: the [`ServiceManager`] seam, the
//! [`ScopeSpec`] a scope is made from, and [`Systemd`], the adapter over `busctl`.
//!
//! No D-Bus crate: `busctl` makes the call as `systemctl show` answered the old question, and
//! every call is killed at a deadline. A scope is made by `StartTransientUnit` with a holder
//! process in it ([`hold`]), a process afkd forks that holds nothing and waits: a transient
//! scope needs a process to start with, and the holder keeps the scope's cgroup alive until
//! afkd has read its `memory.events`, so that read cannot race systemd removing it.
//!
//! The holder execs a plain `sleep infinity` after the fork. A forked process that never execs
//! carries the daemon's page tables, so the kernel's OOM killer, which ranks by a process's own
//! resident size, would take the holder before a small run process and free nothing, and the
//! scope would lose the cgroup and the `memory.events` that afkd reads.

use std::collections::HashMap;
use std::ffi::CString;
use std::fmt::Debug;
use std::io;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use afkd_engine::host::Host;
use afkd_engine::sync::lock;
use nix::sys::signal::{kill, Signal};
use nix::sys::wait::waitpid;
use nix::unistd::{fork, ForkResult, Pid};

use super::{Manager, CGROUP_MOUNT};
use crate::host::SystemHost;

/// How long a `busctl` call may take before it is killed.
const BUSCTL_DEADLINE: Duration = Duration::from_secs(5);

/// How long a holder may take to show up in its scope.
const SCOPE_DEADLINE: Duration = Duration::from_secs(5);

/// How often a wait polls.
const POLL: Duration = Duration::from_millis(10);

/// systemd's bus name.
const DESTINATION: &str = "org.freedesktop.systemd1";

/// The object of systemd's manager.
const OBJECT: &str = "/org/freedesktop/systemd1";

/// The interface of systemd's manager.
const INTERFACE: &str = "org.freedesktop.systemd1.Manager";

/// `SIGKILL`'s number, for `KillSignal=` and `KillUnit`.
const SIGKILL: &str = "9";

/// What a scope is made from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeSpec {
    /// The unit name, ending in `.scope`.
    pub name: String,
    /// Its `Description=`.
    pub description: String,
    /// Its `MemoryMax=`, in bytes.
    pub memory: u64,
    /// Its `MemorySwapMax=`, in bytes.
    pub swap: u64,
    /// The unit the scope binds to and is ordered before, so that it stops after it: afkd's
    /// own.
    pub unit: String,
}

/// The service manager the daemon's unit is under, as the run scopes ask it.
pub trait ServiceManager: Send + Sync + Debug {
    /// The manager's systemd version, such as 255 for `255.4-1ubuntu8`.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] of a manager that does not answer, or answers with a version
    /// that cannot be read.
    fn version(&self) -> io::Result<u32>;

    /// Starts the scope `spec` describes, with a holder process in it, and returns the scope's
    /// cgroup directory.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] of a scope the manager refuses or that never shows up. No
    /// holder is left behind.
    fn start_scope(&self, spec: &ScopeSpec) -> io::Result<PathBuf>;

    /// Kills everything in the scope `name`, its holder included, with `SIGKILL`.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] of a manager that does not answer. The holder is killed
    /// either way.
    fn end_scope(&self, name: &str) -> io::Result<()>;

    /// Lets the holder of the scope `name` go, and leaves the scope to end with its last
    /// process or with afkd's unit.
    fn release(&self, name: &str);
}

/// The real manager: `busctl` against the system or the user manager.
#[derive(Debug)]
pub struct Systemd {
    /// Which manager's bus `busctl` talks to.
    manager: Manager,
    /// The holder of each scope started and not yet ended or released, by scope name.
    holders: Mutex<HashMap<String, Pid>>,
}

impl Systemd {
    /// An adapter over `manager`'s bus.
    #[must_use]
    pub fn new(manager: Manager) -> Self {
        Self {
            manager,
            holders: Mutex::new(HashMap::new()),
        }
    }

    /// Takes the holder of `name` out of the record.
    fn take_holder(&self, name: &str) -> Option<Pid> {
        lock(&self.holders).remove(name)
    }
}

impl ServiceManager for Systemd {
    fn version(&self) -> io::Result<u32> {
        let out = busctl(&get_property_args(self.manager, "Version"))?;
        parse_version(&out).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("systemd's version is unreadable: {}", out.trim()),
            )
        })
    }

    fn start_scope(&self, spec: &ScopeSpec) -> io::Result<PathBuf> {
        let holder = hold()?;
        let made = busctl(&start_transient_unit_args(self.manager, spec, holder))
            .and_then(|_| wait_for_scope(holder, &spec.name));
        match made {
            Ok(dir) => {
                lock(&self.holders).insert(spec.name.clone(), holder);
                Ok(dir)
            }
            Err(e) => {
                reap(holder);
                Err(e)
            }
        }
    }

    fn end_scope(&self, name: &str) -> io::Result<()> {
        let killed = busctl(&kill_unit_args(self.manager, name));
        if let Some(holder) = self.take_holder(name) {
            reap(holder);
        }
        killed.map(|_| ())
    }

    fn release(&self, name: &str) {
        if let Some(holder) = self.take_holder(name) {
            reap(holder);
        }
    }
}

/// `busctl`'s arguments for `manager`: its bus, then `rest`.
fn busctl_args(manager: Manager, rest: &[&str]) -> Vec<String> {
    let bus = (manager == Manager::User).then_some("--user");
    bus.into_iter()
        .chain(rest.iter().copied())
        .map(str::to_owned)
        .collect()
}

/// The arguments that read the manager's property `name`.
fn get_property_args(manager: Manager, name: &str) -> Vec<String> {
    busctl_args(
        manager,
        &["get-property", DESTINATION, OBJECT, INTERFACE, name],
    )
}

/// The arguments that `SIGKILL` every process of the unit `name`.
fn kill_unit_args(manager: Manager, name: &str) -> Vec<String> {
    busctl_args(
        manager,
        &[
            "call",
            DESTINATION,
            OBJECT,
            INTERFACE,
            "KillUnit",
            "ssi",
            name,
            "all",
            SIGKILL,
        ],
    )
}

/// The arguments that start `spec` as a transient scope on `manager` holding `holder`, in job
/// mode `ignore-dependencies` so it is made even while afkd's unit drains.
fn start_transient_unit_args(manager: Manager, spec: &ScopeSpec, holder: Pid) -> Vec<String> {
    let (memory, swap, holder) = (
        spec.memory.to_string(),
        spec.swap.to_string(),
        holder.as_raw().to_string(),
    );
    let unit = |property| [property, "as", "1", spec.unit.as_str()];
    // The ten properties, each a name, its D-Bus type and its value, then the empty array of
    // auxiliary units.
    let properties: [&[&str]; 10] = [
        &["Description", "s", &spec.description],
        &["PIDs", "au", "1", &holder],
        &["MemoryMax", "t", &memory],
        &["MemorySwapMax", "t", &swap],
        &["OOMPolicy", "s", "continue"],
        &["KillSignal", "i", SIGKILL],
        &unit("BindsTo"),
        &unit("PartOf"),
        &unit("Before"),
        &["CollectMode", "s", "inactive-or-failed"],
    ];
    let mut rest = vec![
        "call",
        DESTINATION,
        OBJECT,
        INTERFACE,
        "StartTransientUnit",
        "ssa(sv)a(sa(sv))",
        &spec.name,
        "ignore-dependencies",
        "10",
    ];
    rest.extend(properties.concat());
    rest.push("0");
    busctl_args(manager, &rest)
}

/// The major version in busctl's `s "255.4-1ubuntu8"`, 255.
fn parse_version(busctl: &str) -> Option<u32> {
    let quoted = busctl.trim().strip_prefix("s \"")?;
    quoted
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

/// The cgroup directory of the scope `name` from a `/proc/<pid>/cgroup` body, when its
/// process is in it: the unified line's path must end in the scope's name.
fn scope_dir(proc_cgroup: &str, name: &str) -> Option<PathBuf> {
    let rel = proc_cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::"))?;
    (rel.rsplit('/').next() == Some(name)).then(|| PathBuf::from(format!("{CGROUP_MOUNT}{rel}")))
}

/// Runs `busctl` with `args`, returning its standard output.
fn busctl(args: &[String]) -> io::Result<String> {
    // coverage: asks the host's real service manager, which a test cannot stand up; the
    // arguments are `start_transient_unit_args`, `get_property_args` and `kill_unit_args`,
    // and the answer `parse_version`, tested apart.
    let mut command = Command::new("busctl");
    command.args(args);
    output_within(command, BUSCTL_DEADLINE)
}

/// Waits until `holder` is in the scope `name`, returning the scope's cgroup directory.
fn wait_for_scope(holder: Pid, name: &str) -> io::Result<PathBuf> {
    // coverage: reads a live process's cgroup, which the scope it joins makes; the match is
    // `scope_dir`.
    let started = Instant::now();
    loop {
        let body = std::fs::read_to_string(format!("/proc/{holder}/cgroup"))?;
        if let Some(dir) = scope_dir(&body, name) {
            return Ok(dir);
        }
        if started.elapsed() > SCOPE_DEADLINE {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "the scope did not take its process in {}s",
                    SCOPE_DEADLINE.as_secs()
                ),
            ));
        }
        std::thread::sleep(POLL);
    }
}

/// Runs `command`, killing it after `deadline`, and returns its standard output.
///
/// A plain `Command`, not the spawn chokepoint's: it runs before and between the runs it makes
/// possible, and leaves no child behind.
///
/// # Errors
///
/// Returns the [`io::Error`] of a command that cannot be spawned or waited on, that misses the
/// deadline, or that exits unsuccessfully, with the first line of what it printed to standard
/// error.
fn output_within(mut command: Command, deadline: Duration) -> io::Result<String> {
    let program = command.get_program().to_string_lossy().into_owned();
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let started = Instant::now();
    loop {
        if child.try_wait()?.is_some() {
            break;
        }
        if started.elapsed() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("{program} gave no answer in {}ms", deadline.as_millis()),
            ));
        }
        std::thread::sleep(POLL);
    }
    // The answer is a few short lines, far inside a pipe's buffer, so reading after the exit
    // cannot deadlock.
    let output = child.wait_with_output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let first = stderr.lines().next().unwrap_or("").trim();
        return Err(io::Error::other(if first.is_empty() {
            format!("{program} failed ({})", output.status)
        } else {
            first.to_owned()
        }));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// What the holder runs: a program that waits for a signal and holds nothing else.
const HOLDER_PROGRAM: &str = "sleep";

/// The argument that makes [`HOLDER_PROGRAM`] wait until it is killed.
const HOLDER_WAIT: &str = "infinity";

/// Forks the holder: a process that leads a session of its own, closes every descriptor it
/// inherited, then execs a plain `sleep infinity` and waits for a `SIGKILL`, so it keeps no
/// file or lock of afkd's open and nothing but the scope's cgroup.
///
/// The holder execs rather than only waiting in the fork. A fork copies the page tables of
/// every anonymous mapping, so a process that never execs counts about the daemon's whole
/// resident set as its own, though the pages stay charged to afkd's cgroup. The kernel's OOM
/// killer picks its victim by that count, not by what the scope is charged, so it would kill
/// the holder first and free nothing, and the scope would lose its holder and its cgroup before
/// afkd read `memory.events`. A freshly exec'd `sleep` is a few hundred kilobytes.
fn hold() -> io::Result<Pid> {
    // Everything the child needs is built here: it may not allocate after the fork.
    let program = SystemHost
        .which(HOLDER_PROGRAM, None)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("no {HOLDER_PROGRAM} on PATH for a scope's holder"),
            )
        })
        .and_then(|path| CString::new(path).map_err(io::Error::other))?;
    let name = CString::new(HOLDER_PROGRAM).map_err(io::Error::other)?;
    let wait = CString::new(HOLDER_WAIT).map_err(io::Error::other)?;
    let argv = [name.as_ptr(), wait.as_ptr(), std::ptr::null()];
    // SAFETY: the child of a multi-threaded process may only make async-signal-safe calls, and
    // it makes four, `setsid(2)`, `close_range(2)`, `execv(3)` and `_exit(2)`, on memory built
    // before the fork: it allocates nothing, takes no lock, drops nothing and never returns into
    // the parent's code. `argv` is a null-terminated array of NUL-terminated strings that
    // outlive the fork in the child's copy of the address space. The exec'd `sleep` ends only by
    // the `SIGKILL` the scope's end sends, which no handler it inherited can catch.
    match unsafe { fork() }? {
        ForkResult::Child => unsafe {
            // SAFETY: `setsid(2)` and `close_range(2)` take plain integers and touch no memory.
            // The holder gets a session and process group of its own and no controlling
            // terminal, so the Ctrl-C or hangup that starts a hand-run daemon's drain, sent to
            // afkd's group or terminal, never reaches it.
            libc::setsid();
            libc::syscall(libc::SYS_close_range, 0_u32, u32::MAX, 0_u32);
            libc::execv(program.as_ptr(), argv.as_ptr());
            // The exec failed: leave without running the parent's exit handlers.
            libc::_exit(127)
        },
        ForkResult::Parent { child } => Ok(child),
    }
}

/// Kills the holder `pid` and reaps it, by its own pid so no other child is waited for. An
/// `ECHILD` means something else reaped it, which leaves nothing to do.
fn reap(pid: Pid) {
    let _ = kill(pid, Signal::SIGKILL);
    let _ = waitpid(pid, None);
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use nix::sys::wait::{WaitPidFlag, WaitStatus};
    use nix::unistd::{getpgid, getsid};

    use super::*;

    fn spec(token: &str) -> ScopeSpec {
        ScopeSpec {
            name: "afkd-4100-1-run.scope".to_owned(),
            description: format!("afkd's run {token}"),
            memory: 64 << 20,
            swap: 0,
            unit: "afkd.service".to_owned(),
        }
    }

    #[test]
    fn a_scope_is_started_with_oom_policy_continue_and_so_no_group_kill() {
        // `OOMPolicy=kill` is what makes systemd set `memory.oom.group=1` and stop the scope at
        // the first OOM kill, taking its cgroup, and so `memory.events`, with it. The scope
        // keeps `continue`: the kernel kills the biggest process alone, and afkd reads the kill.
        let args = start_transient_unit_args(Manager::User, &spec("run"), Pid::from_raw(4107));
        let at = args
            .iter()
            .position(|word| word == "OOMPolicy")
            .expect("the scope sets its OOM policy");
        assert_eq!(args[at..at + 3], ["OOMPolicy", "s", "continue"]);
        assert!(!args.iter().any(|word| word == "kill" || word == "stop"));
    }

    #[test]
    fn start_transient_unit_args_per_manager() {
        // A token with a space and wide text stays one argument, in the description.
        let args = |manager| {
            start_transient_unit_args(
                manager,
                &spec("selfdev.develop.0/261024 計画 1"),
                Pid::from_raw(4107),
            )
        };
        let expected = [
            "call",
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "StartTransientUnit",
            "ssa(sv)a(sa(sv))",
            "afkd-4100-1-run.scope",
            "ignore-dependencies",
            "10",
            "Description",
            "s",
            "afkd's run selfdev.develop.0/261024 計画 1",
            "PIDs",
            "au",
            "1",
            "4107",
            "MemoryMax",
            "t",
            "67108864",
            "MemorySwapMax",
            "t",
            "0",
            "OOMPolicy",
            "s",
            "continue",
            "KillSignal",
            "i",
            "9",
            "BindsTo",
            "as",
            "1",
            "afkd.service",
            "PartOf",
            "as",
            "1",
            "afkd.service",
            "Before",
            "as",
            "1",
            "afkd.service",
            "CollectMode",
            "s",
            "inactive-or-failed",
            "0",
        ];
        assert_eq!(args(Manager::System), expected);
        // The user manager is the same call on the user's bus.
        let mut user = vec!["--user".to_owned()];
        user.extend(expected.map(str::to_owned));
        assert_eq!(args(Manager::User), user);

        assert_eq!(
            kill_unit_args(Manager::User, "afkd-4100-1-run.scope"),
            [
                "--user",
                "call",
                "org.freedesktop.systemd1",
                "/org/freedesktop/systemd1",
                "org.freedesktop.systemd1.Manager",
                "KillUnit",
                "ssi",
                "afkd-4100-1-run.scope",
                "all",
                "9"
            ]
        );
        assert_eq!(
            get_property_args(Manager::System, "Version"),
            [
                "get-property",
                "org.freedesktop.systemd1",
                "/org/freedesktop/systemd1",
                "org.freedesktop.systemd1.Manager",
                "Version"
            ]
        );
    }

    #[test]
    fn parse_version_reads_a_distro_suffix() {
        let cases = [
            ("s \"255.4-1ubuntu8\"\n", Some(255)),
            ("s \"259\"\n", Some(259)),
            ("s \"253~rc1\"", Some(253)),
            ("s \"v255\"", None),
            ("s \"\"", None),
            ("i 255", None),
            ("", None),
        ];
        for (out, version) in cases {
            assert_eq!(parse_version(out), version, "{out:?}");
        }
    }

    #[test]
    fn scope_dir_wants_the_scopes_own_name_last() {
        let unit = concat!("user.slice/user-1000.slice/user@", "1000.service/app.slice");
        let body = format!("0::/{unit}/afkd-4100-1-run.scope\n");
        assert_eq!(
            scope_dir(&body, "afkd-4100-1-run.scope"),
            Some(PathBuf::from(format!(
                "/sys/fs/cgroup/{unit}/afkd-4100-1-run.scope"
            )))
        );
        assert_eq!(scope_dir(&body, "afkd-4100-2-run.scope"), None);
        assert_eq!(
            scope_dir("0::/afkd.service\n", "afkd-4100-1-run.scope"),
            None
        );
        assert_eq!(scope_dir("12:memory:/x.scope\n", "x.scope"), None);
    }

    #[test]
    fn output_within_kills_a_command_past_its_deadline() {
        let mut slow = Command::new("sleep");
        slow.arg("30");
        let started = Instant::now();
        let err = output_within(slow, Duration::from_millis(100)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert_eq!(err.to_string(), "sleep gave no answer in 100ms");
        assert!(started.elapsed() < Duration::from_secs(5));

        let mut failing = Command::new("sh");
        failing.args(["-c", "echo no bus >&2; exit 1"]);
        let err = output_within(failing, Duration::from_secs(5)).unwrap_err();
        assert_eq!(err.to_string(), "no bus");

        let mut fine = Command::new("echo");
        fine.arg("s \"255\"");
        assert_eq!(
            output_within(fine, Duration::from_secs(5)).unwrap(),
            "s \"255\"\n"
        );
    }

    /// Waits until the holder `pid` has exec'd its waiting program, which a fork shows as a new
    /// name in `/proc/<pid>/comm`.
    fn wait_for_exec(pid: Pid) {
        let comm = format!("/proc/{pid}/comm");
        let started = Instant::now();
        while std::fs::read_to_string(&comm).unwrap().trim_end() != HOLDER_PROGRAM {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "the holder never exec'd {HOLDER_PROGRAM}"
            );
            std::thread::sleep(POLL);
        }
    }

    /// The `VmRSS` of the process `pid`, in kilobytes.
    fn resident_kb(pid: Pid) -> u64 {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
        status
            .lines()
            .find_map(|line| line.strip_prefix("VmRSS:"))
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|kb| kb.parse().ok())
            .expect("the holder's status has a VmRSS")
    }

    #[test]
    fn a_holder_stays_small_though_its_parent_is_big() {
        // A fork alone copies the page tables of this process's touched memory, so a holder
        // that never exec'd would be as resident as its parent and the OOM killer's first pick.
        let mut touched = vec![1_u8; 64 << 20];
        let holder = hold().unwrap();
        wait_for_exec(holder);
        let held = resident_kb(holder);
        // Read after the exec so the touched pages cannot be optimised away.
        assert_eq!(touched.pop(), Some(1));
        reap(holder);
        assert!(
            held < 8 << 10,
            "the holder is {held} kB resident next to a parent of over 64 MB"
        );
    }

    #[test]
    fn a_holder_leads_a_session_and_group_of_its_own() {
        // A terminal's Ctrl-C and hangup go to the foreground group and the session; a holder in
        // afkd's own would die of them and lose its scope's cgroup before `memory.events` is read.
        let holder = hold().unwrap();
        wait_for_exec(holder);
        let own_group = getpgid(None).unwrap();
        let own_session = getsid(None).unwrap();
        let held_group = getpgid(Some(holder)).unwrap();
        let held_session = getsid(Some(holder)).unwrap();
        reap(holder);
        assert_eq!(held_group, holder);
        assert_eq!(held_session, holder);
        assert_ne!(held_group, own_group);
        assert_ne!(held_session, own_session);
    }

    #[test]
    fn a_holder_keeps_no_descriptor_and_dies_on_sigkill() {
        let holder = hold().unwrap();
        // The child closes its descriptors and execs a moment after the fork. The new program
        // may open `/dev/null` for the standard three that were closed, as a Rust program's
        // runtime does, and its loader holds a library open until it has mapped it; nothing
        // else may stay open, and nothing of afkd's does.
        wait_for_exec(holder);
        let fds = format!("/proc/{holder}/fd");
        let started = Instant::now();
        loop {
            let others: Vec<PathBuf> = std::fs::read_dir(&fds)
                .unwrap()
                .filter_map(|entry| std::fs::read_link(entry.ok()?.path()).ok())
                .filter(|target| target != Path::new("/dev/null"))
                .collect();
            if others.is_empty() {
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "descriptors still open: {others:?}"
            );
            std::thread::sleep(POLL);
        }

        kill(holder, Signal::SIGKILL).unwrap();
        let started = Instant::now();
        loop {
            let status = waitpid(holder, Some(WaitPidFlag::WNOHANG));
            if matches!(status, Ok(s) if s != WaitStatus::StillAlive) {
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "the holder outlived its SIGKILL: {status:?}"
            );
            std::thread::sleep(POLL);
        }
    }
}
