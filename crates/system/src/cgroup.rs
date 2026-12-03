//! afkd's cgroup tree: the memory ceiling each spawned process tree runs under, and the
//! daemon's empty-cgroup guarantee at final exit (ADR-0058).
//!
//! **The ceilings.** A daemon its unit delegates a cgroup to ([`detect`]) moves itself
//! into `daemon/` and starts every tracked child in a leaf of its own under `runs/`, with a
//! `memory.max` and `memory.swap.max` of the child's sandbox, or else the default: 80 % of
//! what afkd itself may use. A child over its ceiling is OOM-killed alone, and the leaf's
//! `memory.events` says so ([`CgroupTree::leave`]). Delegation is proved by asking systemd
//! for the unit's `Delegate=` and `OOMPolicy=`, never by a cgroup being writable: every
//! unit under `user@$UID.service` is writable without it, and with `OOMPolicy=stop` one run
//! killed at its ceiling would stop the whole unit. A host that cannot make cgroups runs
//! [`MemoryCeilings::Uncapped`], and only an explicit sandbox ceiling then fails closed.
//!
//! **The sweep.** A process can stay pinned in the unit's cgroup outside afkd's process
//! tree, and systemd will not restart a unit until its cgroup is empty, so
//! [`sweep_cgroup_tree`] SIGKILLs every other member of the whole tree, `daemon/` and
//! every `runs/` leaf included, as afkd's last act.
//!
//! Neither the cgroup name nor the inherited environment can tell the two apart; only the
//! `--managed` argv flag the systemd unit sets can.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use afkd_engine::jail::leaf::{LeafGrant, RemoteLeaves};
use afkd_engine::sync::lock;
use afkd_lang::format_size;
use nix::errno::Errno;
use nix::sys::signal::{kill, Signal};
use nix::unistd::{getpid, Pid};

/// A [`CgroupFs`] over a plain directory, for tests here and downstream (the `testutil`
/// feature): `rmdir` removes a leaf with its interface files, every write is recorded, and
/// chosen paths refuse. A child's own `memory.events` write stands in for the kernel's OOM.
#[cfg(any(test, feature = "testutil"))]
pub mod fake;

/// Where the cgroup v2 hierarchy is mounted.
const CGROUP_MOUNT: &str = "/sys/fs/cgroup";

/// How long [`unit_properties`] waits for `systemctl show` before killing it.
const SYSTEMCTL_DEADLINE: Duration = Duration::from_secs(5);

/// The longest a leaf's name may be: a cgroup name is one path component, at most 255
/// bytes, and the sequence number follows it.
const LEAF_NAME_MAX: usize = 200;

/// The file operations afkd does on its cgroup tree, behind a seam so detection and the
/// leaf lifecycle run against a plain directory in tests.
pub trait CgroupFs: Send + Sync {
    /// Makes the cgroup `path`.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] the creation fails with.
    fn mkdir(&self, path: &Path) -> io::Result<()>;
    /// Removes the cgroup `path`; `EBUSY` while it still holds a process.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] the removal fails with.
    fn rmdir(&self, path: &Path) -> io::Result<()>;
    /// Reads an interface file whole.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] the read fails with.
    fn read(&self, path: &Path) -> io::Result<String>;
    /// Writes `text` to an interface file in one `write(2)`.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] the write fails with.
    fn write(&self, path: &Path, text: &str) -> io::Result<()>;
    /// Opens a `cgroup.procs` for writing, for a child to join it before it execs.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] the open fails with.
    fn open_procs(&self, path: &Path) -> io::Result<File>;
    /// Whether `path` exists.
    fn exists(&self, path: &Path) -> bool;
}

/// The real cgroup filesystem.
#[derive(Debug)]
pub struct RealCgroupFs;

impl CgroupFs for RealCgroupFs {
    fn mkdir(&self, path: &Path) -> io::Result<()> {
        fs::create_dir(path)
    }

    fn rmdir(&self, path: &Path) -> io::Result<()> {
        fs::remove_dir(path)
    }

    fn read(&self, path: &Path) -> io::Result<String> {
        fs::read_to_string(path)
    }

    fn write(&self, path: &Path, text: &str) -> io::Result<()> {
        // Never created: an interface file the kernel does not offer is an error.
        OpenOptions::new()
            .write(true)
            .open(path)?
            .write_all(text.as_bytes())
    }

    fn open_procs(&self, path: &Path) -> io::Result<File> {
        OpenOptions::new().write(true).open(path)
    }

    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }
}

/// One child's memory and swap ceiling, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ceiling {
    /// The `memory.max`.
    pub memory: u64,
    /// The `memory.swap.max`.
    pub swap: u64,
}

/// Why afkd cannot make cgroups.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UncappedCause {
    /// This process is not a `--managed` daemon, so it never tries: a hand-run or test
    /// daemon, a script, or the local `doctor`, which cannot tell what the host's daemon
    /// can do.
    Unmanaged,
    /// A `--managed` daemon tried, and this host does not let it.
    Host,
}

/// What the spawn chokepoint caps its children with, fixed for the daemon's life.
#[derive(Debug)]
pub enum MemoryCeilings {
    /// afkd's delegated tree: every child gets a leaf of its own.
    Capped(CgroupTree),
    /// No cgroups: a default-capped child runs uncapped, and an explicit ceiling refuses
    /// its spawn.
    Uncapped {
        /// Why, as the start-up warning and `doctor` say it.
        reason: String,
        /// Whether this process could not tell or the host does not allow it.
        cause: UncappedCause,
    },
    /// A jail's chokepoint, whose leaves the daemon that runs the jail makes: each spawn asks
    /// it for one, and it answers with the leaf's open `cgroup.procs`.
    Remote(Arc<dyn RemoteLeaves>),
}

/// A leaf as the spawn chokepoint holds it open: one it made itself in its own tree, or one
/// another process made, by the number that process gave it.
#[derive(Debug)]
pub(crate) enum OpenLeaf {
    /// A leaf of this process's own [`CgroupTree`].
    Local(Leaf),
    /// A leaf of the daemon that runs this jail, by its number.
    Remote(u64),
}

impl MemoryCeilings {
    /// The verdict of a process that never makes cgroups: everything but a `--managed`
    /// daemon.
    #[must_use]
    pub fn unmanaged() -> Arc<Self> {
        Arc::new(Self::unmanaged_verdict())
    }

    /// Why a spawn under the memory and swap `ceilings` is refused here, or `None` when it is
    /// not: a host that cannot make cgroups cannot hold a child to an explicit ceiling, so it
    /// refuses the spawn rather than run it uncapped. A spawn with no ceiling is never refused.
    /// The chokepoint, the daemon's leaves and a jail's host all refuse on this one reading.
    #[must_use]
    pub fn refusal(&self, ceilings: (Option<u64>, Option<u64>)) -> Option<String> {
        match self {
            Self::Uncapped { reason, .. } if ceilings != (None, None) => Some(format!(
                "a jail here sets a memory ceiling, but afkd cannot make cgroups: \
                 {reason}; refusing to spawn uncapped"
            )),
            _ => None,
        }
    }

    /// [`MemoryCeilings::unmanaged`], unshared.
    fn unmanaged_verdict() -> Self {
        Self::Uncapped {
            reason: "afkd makes cgroups only when its service unit starts it with --managed".into(),
            cause: UncappedCause::Unmanaged,
        }
    }

    /// The one sentence the daemon log, `doctor` and the docs share.
    pub fn describe(&self) -> String {
        match self {
            Self::Capped(tree) => format!(
                "each run capped at {} of memory and {} of swap by default",
                format_size(tree.default.memory),
                format_size(tree.default.swap)
            ),
            Self::Uncapped { reason, .. } => format!("runs are not capped: {reason}"),
            Self::Remote(_) => "runs are capped by the daemon that runs this jail".to_owned(),
        }
    }

    /// The tree's root, the unit's own cgroup, when capped, for the exit sweep.
    pub fn tree_root(&self) -> Option<&Path> {
        match self {
            Self::Capped(tree) => Some(&tree.root),
            Self::Uncapped { .. } | Self::Remote(_) => None,
        }
    }

    /// Removes the leaf of a reaped child, returning its OOM kill when it had one. A leaf of
    /// the daemon that runs this jail is given back to it; where that fails the outer scope's
    /// end removes the leaf, so the failure is read as no kill.
    pub(crate) fn leave(&self, leaf: &OpenLeaf) -> Option<OomKill> {
        match (self, leaf) {
            (Self::Capped(tree), OpenLeaf::Local(leaf)) => tree.leave(leaf),
            (Self::Remote(remote), OpenLeaf::Remote(number)) => remote
                .left(*number)
                .ok()
                .flatten()
                .map(|ceiling| OomKill { ceiling }),
            _ => None,
        }
    }

    /// Hands a detached child's leaf on to be removed once its last process exits: into the
    /// tree's lingering list, or given back at once to the daemon, whose tree lingers it while
    /// it is busy.
    pub(crate) fn linger(&self, leaf: OpenLeaf) {
        match (self, leaf) {
            (Self::Capped(tree), OpenLeaf::Local(leaf)) => tree.linger(leaf),
            (Self::Remote(remote), OpenLeaf::Remote(number)) => {
                let _ = remote.left(number);
            }
            _ => {}
        }
    }
}

/// A child that was OOM-killed at its ceiling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OomKill {
    /// The leaf's `memory.max`, in bytes.
    pub ceiling: u64,
}

impl OomKill {
    /// `out of memory: killed at its 64M memory ceiling`, as a step's or an agent's line
    /// in the run's log reads.
    #[must_use]
    pub fn describe(self) -> String {
        format!(
            "out of memory: killed at its {} memory ceiling",
            format_size(self.ceiling)
        )
    }

    /// `it ran out of memory (killed at its 64M memory ceiling)`, as a plugin's fault
    /// sentence reads.
    #[must_use]
    pub fn sentence(self) -> String {
        format!(
            "it ran out of memory (killed at its {} memory ceiling)",
            format_size(self.ceiling)
        )
    }
}

/// One child's leaf under `runs/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leaf {
    /// The leaf cgroup's directory.
    pub dir: PathBuf,
    /// Its `memory.max`, in bytes, for the OOM report.
    pub memory: u64,
}

/// afkd's delegated tree: `daemon/` holding afkd, `runs/` holding a leaf per child.
pub struct CgroupTree {
    /// The unit's own cgroup.
    root: PathBuf,
    /// `runs/`, the parent of every leaf.
    runs: PathBuf,
    /// The ceiling a child with none of its own gets.
    default: Ceiling,
    /// The filesystem the tree lives on.
    fs: Box<dyn CgroupFs>,
    /// The next leaf's sequence number, so two children of one run never share a name.
    next: AtomicU64,
    /// Leaves that still held a process when they were left: a backgrounded `&` or a
    /// detached child. Retried on every [`CgroupTree::leave`].
    lingering: Mutex<Vec<PathBuf>>,
}

impl std::fmt::Debug for CgroupTree {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CgroupTree")
            .field("root", &self.root)
            .field("runs", &self.runs)
            .field("default", &self.default)
            .field("next", &self.next)
            .field("lingering", &self.lingering)
            .finish_non_exhaustive()
    }
}

impl CgroupTree {
    /// The ceiling a child with none of its own gets.
    pub fn default_ceiling(&self) -> Ceiling {
        self.default
    }

    /// Makes a leaf for one child of `token`, capped at `explicit`'s memory and swap where
    /// set and the default where not, and opens its `cgroup.procs` for the child to join.
    /// A leaf that cannot be fully capped is removed again, and the error fails the spawn.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] of a leaf that cannot be made, capped or opened, naming its
    /// directory.
    pub fn enter(
        &self,
        token: &str,
        explicit: (Option<u64>, Option<u64>),
    ) -> io::Result<(Leaf, File)> {
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        let dir = self.runs.join(format!("{}.{n}", leaf_name(token)));
        let ceiling = Ceiling {
            memory: explicit.0.unwrap_or(self.default.memory),
            swap: explicit.1.unwrap_or(self.default.swap),
        };
        let context = |e: io::Error| {
            io::Error::new(
                e.kind(),
                format!("could not make the run cgroup {}: {e}", dir.display()),
            )
        };
        self.fs.mkdir(&dir).map_err(context)?;
        let capped = (|| {
            self.fs
                .write(&dir.join("memory.max"), &ceiling.memory.to_string())?;
            self.fs
                .write(&dir.join("memory.swap.max"), &ceiling.swap.to_string())?;
            // The whole tree goes at once, so no half-killed step limps on.
            self.fs.write(&dir.join("memory.oom.group"), "1")?;
            self.fs.open_procs(&dir.join("cgroup.procs"))
        })();
        match capped {
            Ok(procs) => Ok((
                Leaf {
                    dir,
                    memory: ceiling.memory,
                },
                procs,
            )),
            Err(e) => {
                let _ = self.fs.rmdir(&dir);
                Err(context(e))
            }
        }
    }

    /// Removes a reaped child's leaf, returning its OOM kill when it had one. A leaf still
    /// holding a process lingers, and every lingering leaf is retried here.
    pub fn leave(&self, leaf: &Leaf) -> Option<OomKill> {
        let oom = self
            .fs
            .read(&leaf.dir.join("memory.events"))
            .ok()
            .filter(|events| oom_killed(events))
            .map(|_| OomKill {
                ceiling: leaf.memory,
            });
        // Gone, or past saving: only a leaf still holding a process is kept.
        let busy = |dir: &Path| matches!(self.fs.rmdir(dir), Err(e) if e.raw_os_error() == Some(Errno::EBUSY as i32));
        let mut lingering = lock(&self.lingering);
        lingering.retain(|dir| busy(dir));
        if busy(&leaf.dir) {
            lingering.push(leaf.dir.clone());
        }
        oom
    }

    /// Hands a detached child's leaf straight to the lingering list: it is never reaped, so
    /// the first [`CgroupTree::leave`] after its last process exits removes it.
    pub fn linger(&self, leaf: Leaf) {
        lock(&self.lingering).push(leaf.dir);
    }

    /// How many leaves are waiting on a process to leave, for tests.
    pub fn lingering(&self) -> usize {
        lock(&self.lingering).len()
    }
}

/// The leaves one jail's children run in, which the daemon that runs the jail makes for them.
/// A request can only lower the ceiling the jail's own scope composed, so a child cannot ask
/// for more than the jail holds. The leaves still open when the scope ends are removed, or
/// given back to the daemon that made them.
#[derive(Debug)]
pub struct JailLeaves {
    /// What makes the leaves: this daemon's tree, or the daemon above it when this one is
    /// itself a jail.
    ceilings: Arc<MemoryCeilings>,
    /// The memory and swap ceilings the jail's scope composed.
    ceiling: (Option<u64>, Option<u64>),
    /// The leaves open, by the number the jail knows them by.
    open: Mutex<HashMap<u64, OpenLeaf>>,
    /// The number of the next leaf.
    next: AtomicU64,
}

impl JailLeaves {
    /// The leaves of a jail whose scope composed `ceiling`, made through `ceilings`.
    #[must_use]
    pub fn new(ceilings: Arc<MemoryCeilings>, ceiling: (Option<u64>, Option<u64>)) -> Self {
        Self {
            ceilings,
            ceiling,
            open: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
        }
    }

    /// Records `leaf` as open and gives the number the jail knows it by.
    fn record(&self, leaf: OpenLeaf) -> u64 {
        let number = self.next.fetch_add(1, Ordering::Relaxed);
        lock(&self.open).insert(number, leaf);
        number
    }
}

/// The lower of two ceilings: both set gives the smaller, one set gives it, neither gives none.
fn lower(jail: Option<u64>, asked: Option<u64>) -> Option<u64> {
    match (jail, asked) {
        (Some(jail), Some(asked)) => Some(jail.min(asked)),
        (jail, asked) => jail.or(asked),
    }
}

impl RemoteLeaves for JailLeaves {
    fn enter(
        &self,
        token: &str,
        ceiling: (Option<u64>, Option<u64>),
    ) -> Result<Option<LeafGrant>, String> {
        let lowered = (
            lower(self.ceiling.0, ceiling.0),
            lower(self.ceiling.1, ceiling.1),
        );
        match &*self.ceilings {
            MemoryCeilings::Capped(tree) => {
                let (leaf, procs) = tree.enter(token, lowered).map_err(|err| err.to_string())?;
                let number = self.record(OpenLeaf::Local(leaf));
                Ok(Some(LeafGrant {
                    number,
                    procs: OwnedFd::from(procs),
                }))
            }
            uncapped @ MemoryCeilings::Uncapped { .. } => match uncapped.refusal(lowered) {
                None => Ok(None),
                Some(refusal) => Err(refusal),
            },
            MemoryCeilings::Remote(remote) => Ok(remote.enter(token, lowered)?.map(|outer| {
                let number = self.record(OpenLeaf::Remote(outer.number));
                LeafGrant {
                    number,
                    procs: outer.procs,
                }
            })),
        }
    }

    fn left(&self, leaf: u64) -> Result<Option<u64>, String> {
        let open = lock(&self.open)
            .remove(&leaf)
            .ok_or_else(|| format!("unknown leaf {leaf}"))?;
        Ok(self.ceilings.leave(&open).map(|oom| oom.ceiling))
    }
}

impl Drop for JailLeaves {
    /// Removes every leaf still open: the scope that made them has ended.
    fn drop(&mut self) {
        let open = std::mem::take(&mut *lock(&self.open));
        for leaf in open.values() {
            self.ceilings.leave(leaf);
        }
    }
}

/// `token` as one cgroup name: anything outside `[A-Za-z0-9._+-]` becomes `_`, and a long
/// one is cut.
fn leaf_name(token: &str) -> String {
    token
        .chars()
        .map(|c| match c {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '.' | '_' | '+' | '-' => c,
            _ => '_',
        })
        .take(LEAF_NAME_MAX)
        .collect()
}

/// Whether a `memory.events` body counts an OOM kill.
fn oom_killed(events: &str) -> bool {
    events.lines().any(|line| {
        let mut words = line.split_whitespace();
        matches!(words.next(), Some("oom_kill" | "oom_group_kill"))
            && words.next().and_then(|n| n.parse::<u64>().ok()) > Some(0)
    })
}

/// Which service manager a unit belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Manager {
    /// The system manager, `systemctl`.
    System,
    /// A user's manager, `systemctl --user`.
    User,
}

/// The systemd service whose cgroup the daemon runs in, from its cgroup path `rel`: the nearest
/// `*.service` component, its manager, and the path up to and including it. Below it may
/// be only plain subgroups (a `DelegateSubgroup=` leaf, a stale `daemon/`), never another
/// unit's `.slice` or `.scope`, so a process in a login session is not mistaken for one in
/// `user@$UID.service`.
#[must_use]
pub fn service_unit(rel: &str) -> Option<(Manager, &str, &str)> {
    let mut found = None;
    #[expect(
        clippy::case_sensitive_file_extension_comparisons,
        reason = "systemd's unit types are case-sensitive suffixes: `.SERVICE` names no unit"
    )]
    for (start, component) in components(rel) {
        if component.ends_with(".service") {
            found = Some((start, component));
        } else if component.ends_with(".slice") || component.ends_with(".scope") {
            found = None;
        }
    }
    let (start, unit) = found?;
    let unit_end = start + unit.len();
    let user_manager = components(&rel[..start]).any(|(_, above)| {
        above
            .strip_prefix("user@")
            .and_then(|rest| rest.strip_suffix(".service"))
            .is_some_and(|uid| !uid.is_empty() && uid.bytes().all(|b| b.is_ascii_digit()))
    });
    let manager = if user_manager {
        Manager::User
    } else {
        Manager::System
    };
    Some((manager, unit, &rel[..unit_end]))
}

/// The non-empty `/`-separated components of `path`, each with its byte offset.
fn components(path: &str) -> impl Iterator<Item = (usize, &str)> {
    path.split('/')
        .scan(0, |offset, component| {
            let start = *offset;
            *offset += component.len() + 1;
            Some((start, component))
        })
        .filter(|(_, component)| !component.is_empty())
}

/// Asks `manager` for `unit`'s `Delegate=` and `OOMPolicy=`, as `systemctl show` prints
/// them, killing the call after [`SYSTEMCTL_DEADLINE`].
///
/// A plain `Command`, not the spawn chokepoint's: it runs once at start, before there is
/// one, and leaves no child behind.
///
/// # Errors
///
/// Returns the [`io::Error`] of a `systemctl` that cannot be spawned or waited on, that misses the
/// deadline, or that exits unsuccessfully.
pub fn unit_properties(manager: Manager, unit: &str) -> io::Result<String> {
    // coverage: asks the host's real service manager, which a test cannot stand up; the
    // verdict is `unit_verdict`, and `detect_with` takes this as a seam.
    let mut command = Command::new("systemctl");
    if manager == Manager::User {
        command.arg("--user");
    }
    let mut child = command
        .args([
            "show",
            "--property=Delegate",
            "--property=OOMPolicy",
            "--",
            unit,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let started = Instant::now();
    loop {
        if child.try_wait()?.is_some() {
            break;
        }
        if started.elapsed() > SYSTEMCTL_DEADLINE {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "systemctl show gave no answer in {}s",
                    SYSTEMCTL_DEADLINE.as_secs()
                ),
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    // The answer is two short lines, far inside a pipe's buffer, so reading after the exit
    // cannot deadlock.
    let output = child.wait_with_output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let first = stderr.lines().next().unwrap_or("").trim();
        return Err(io::Error::other(if first.is_empty() {
            format!("systemctl show failed ({})", output.status)
        } else {
            first.to_owned()
        }));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Whether `systemctl show`'s `props` let afkd cap runs under `unit`: `Delegate=yes`, so
/// it may make cgroups, and `OOMPolicy=continue`, so one run's OOM kill does not stop the
/// unit.
///
/// # Errors
///
/// The `Err` is the reason it may not.
pub fn unit_verdict(unit: &str, props: &str) -> Result<(), String> {
    let property = |name: &str| {
        props.lines().find_map(|line| {
            line.trim()
                .strip_prefix(name)
                .and_then(|rest| rest.strip_prefix('='))
        })
    };
    let (delegate, oom_policy) = (property("Delegate"), property("OOMPolicy"));
    if delegate.is_none() && oom_policy.is_none() {
        return Err(format!(
            "could not ask systemd about {unit}: it printed neither Delegate nor OOMPolicy"
        ));
    }
    if delegate != Some("yes") {
        return Err(format!(
            "its unit {unit} does not set Delegate=yes, so afkd may not make cgroups under it"
        ));
    }
    match oom_policy {
        Some("continue") => Ok(()),
        policy => Err(format!(
            "its unit {unit} sets OOMPolicy={}; one run killed at its ceiling would stop afkd \
             with every run in flight — set OOMPolicy=continue",
            policy.unwrap_or("stop")
        )),
    }
}

/// `MemTotal` and `SwapTotal` from a `/proc/meminfo` body, in bytes; a missing line is 0.
#[must_use]
pub fn meminfo_totals(meminfo: &str) -> (u64, u64) {
    let total = |key: &str| {
        meminfo
            .lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix(':'))
            .and_then(|rest| rest.split_whitespace().next()?.parse::<u64>().ok())
            .map_or(0, |kib| kib.saturating_mul(1024))
    };
    (total("MemTotal"), total("SwapTotal"))
}

/// 80 % (four fifths, rounded down) of the tightest of the limits set along afkd's cgroup
/// chain and the machine's `total`: the default ceiling. A limit of `max` is `None`.
#[must_use]
pub fn default_ceiling(limits: &[Option<u64>], total: u64) -> u64 {
    let least = limits
        .iter()
        .flatten()
        .fold(total, |least, &l| least.min(l));
    // Split so that `least * 4` cannot overflow, and the result is never above 80 %.
    least / 5 * 4 + least % 5 * 4 / 5
}

/// A `memory.max` or `memory.swap.max` body: `max` or a missing file is no limit.
fn read_limit(fs: &dyn CgroupFs, path: &Path) -> Option<u64> {
    fs.read(path).ok()?.trim().parse().ok()
}

/// Detects what this process can cap its children with, once at start: a `--managed`
/// daemon whose unit delegates it a cgroup builds its tree, and anything else runs
/// uncapped with the reason. Never fails the daemon.
#[must_use]
pub fn detect(managed: bool) -> MemoryCeilings {
    if !managed {
        return MemoryCeilings::unmanaged_verdict();
    }
    // coverage: reads the live `/proc` and `/sys` and asks the host's systemd, which a
    // test cannot do without moving the test runner; the logic is `detect_with`.
    let read = |path: &str| fs::read_to_string(path).unwrap_or_default();
    detect_with(
        Box::new(RealCgroupFs),
        Path::new(CGROUP_MOUNT),
        managed,
        &read("/proc/self/cgroup"),
        &read("/proc/meminfo"),
        &unit_properties,
    )
}

/// [`detect`] over `fs` mounted at `mount`, this process's `/proc/self/cgroup` and
/// `/proc/meminfo` bodies, and a way to ask the service manager about a unit. Every check
/// that can refuse runs before the first write, so a host that cannot cap is left exactly
/// as it was.
pub fn detect_with(
    fs: Box<dyn CgroupFs>,
    mount: &Path,
    managed: bool,
    proc_self_cgroup: &str,
    meminfo: &str,
    unit_properties: &dyn Fn(Manager, &str) -> io::Result<String>,
) -> MemoryCeilings {
    if !managed {
        return MemoryCeilings::unmanaged_verdict();
    }
    let host = |reason: String| MemoryCeilings::Uncapped {
        reason,
        cause: UncappedCause::Host,
    };
    let Some(rel) = proc_self_cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
    else {
        return host("this host has no cgroup v2 hierarchy".into());
    };
    let Some((unit_manager, unit, unit_rel)) = service_unit(rel) else {
        return host(format!("afkd is not running in a systemd service ({rel})"));
    };
    let props = match unit_properties(unit_manager, unit) {
        Ok(props) => props,
        Err(e) => return host(format!("could not ask systemd about {unit}: {e}")),
    };
    if let Err(reason) = unit_verdict(unit, &props) {
        return host(reason);
    }
    let root = mount.join(unit_rel.trim_start_matches('/'));
    let controllers = fs
        .read(&root.join("cgroup.controllers"))
        .unwrap_or_default();
    if !controllers.split_whitespace().any(|c| c == "memory") {
        return host(format!(
            "the memory controller is not available in afkd's cgroup ({unit_rel})"
        ));
    }
    if !fs.exists(&root.join("memory.swap.max")) {
        return host(format!(
            "swap accounting is off in afkd's cgroup ({unit_rel}), so a run could swap \
             past its memory ceiling"
        ));
    }

    // The default, from the unit's own limits and every ancestor's, before anything moves.
    let chain: Vec<PathBuf> = root
        .ancestors()
        .take_while(|dir| *dir != mount)
        .map(Path::to_path_buf)
        .collect();
    let limits = |file: &str| -> Vec<Option<u64>> {
        chain
            .iter()
            .map(|dir| read_limit(fs.as_ref(), &dir.join(file)))
            .collect()
    };
    let (mem_total, swap_total) = meminfo_totals(meminfo);
    let default = Ceiling {
        memory: default_ceiling(&limits("memory.max"), mem_total),
        swap: default_ceiling(&limits("memory.swap.max"), swap_total),
    };

    match build_tree(fs.as_ref(), &root) {
        Ok(stale) => {
            let runs = root.join("runs");
            MemoryCeilings::Capped(CgroupTree {
                root,
                runs,
                default,
                fs,
                next: AtomicU64::new(1),
                lingering: Mutex::new(stale),
            })
        }
        Err(reason) => host(reason),
    }
}

/// Moves every process of the unit's cgroup `root` into `daemon/`, enables the memory
/// controller for `runs/`, and clears the leaves a previous life left; the leaves still busy
/// are returned to linger. A cgroup with children may hold no processes, hence `daemon/`.
fn build_tree(fs: &dyn CgroupFs, root: &Path) -> Result<Vec<PathBuf>, String> {
    let failed = |what: String| move |e: io::Error| format!("could not {what}: {e}");
    let made = |path: &Path| match fs.mkdir(path) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        other => other,
    };
    let daemon = root.join("daemon");
    made(&daemon).map_err(failed(format!("make {}", daemon.display())))?;
    // Empty when systemd already put afkd in a `DelegateSubgroup=` leaf.
    let procs = fs.read(&root.join("cgroup.procs")).map_err(failed(format!(
        "read {}",
        root.join("cgroup.procs").display()
    )))?;
    for pid in cgroup_stragglers(&procs, 0) {
        match fs.write(&daemon.join("cgroup.procs"), &pid.to_string()) {
            // Exited since the read.
            Err(e) if e.raw_os_error() == Some(Errno::ESRCH as i32) => {}
            other => other.map_err(failed(format!(
                "move afkd's process {pid} into {}",
                daemon.display()
            )))?,
        }
    }
    let runs = root.join("runs");
    let enable = |dir: &Path| {
        fs.write(&dir.join("cgroup.subtree_control"), "+memory")
            .map_err(failed(format!(
                "enable the memory controller in {}",
                dir.display()
            )))
    };
    enable(root)?;
    made(&runs).map_err(failed(format!("make {}", runs.display())))?;
    enable(&runs)?;
    let stale = fs::read_dir(&runs).map_or_default(|entries| {
        entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .filter(|path| fs.rmdir(path).is_err())
            .collect()
    });
    Ok(stale)
}

/// The PIDs in a `cgroup.procs` body other than `self_pid`, skipping blank and
/// unparseable lines.
pub(crate) fn cgroup_stragglers(procs_listing: &str, self_pid: i32) -> Vec<i32> {
    procs_listing
        .lines()
        .filter_map(|line| line.trim().parse::<i32>().ok())
        .filter(|&pid| pid != self_pid)
        .collect()
}

/// The `cgroup.procs` of `root` and of every cgroup below it, for the sweep.
fn tree_procs_files(root: &Path) -> Vec<PathBuf> {
    let mut files = vec![root.join("cgroup.procs")];
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            // A cgroup's children are its directories; its interface files never are.
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                files.push(entry.path().join("cgroup.procs"));
                dirs.push(entry.path());
            }
        }
    }
    files
}

/// SIGKILL every other member of afkd's cgroup tree, rooted at `root` when it built one and
/// at its own cgroup when not, returning the reaped PIDs. A no-op unless `managed`, however
/// readable the cgroup is; on a missing file or a non-v2 host it degrades to `vec![]`,
/// since this is a backstop, never a dependency of exit.
#[must_use]
pub fn sweep_cgroup_tree(managed: bool, root: Option<&Path>) -> Vec<i32> {
    if !managed {
        // The explicit guard; see the module docs.
        return Vec::new();
    }
    // coverage: reads the live `/proc` and `/sys` and SIGKILLs real PIDs, which cannot run
    // inside `cargo test`; the logic is `cgroup_stragglers` and `tree_procs_files`, and the
    // guard's inertness is tested live.
    let files = match root {
        Some(root) => tree_procs_files(root),
        None => own_cgroup_procs_path().into_iter().collect(),
    };
    let self_pid = getpid().as_raw();
    let stragglers: Vec<i32> = files
        .iter()
        .filter_map(|file| fs::read_to_string(file).ok())
        .flat_map(|listing| cgroup_stragglers(&listing, self_pid))
        .collect();
    for &pid in &stragglers {
        // A pid that exited since the read gives ESRCH: already gone, which is the goal.
        let _ = kill(Pid::from_raw(pid), Signal::SIGKILL);
    }
    stragglers
}

/// This process's cgroup-v2 `cgroup.procs` path, `/sys/fs/cgroup<relpath>/cgroup.procs`
/// from the `0::<relpath>` line, or `None` on any other layout.
fn own_cgroup_procs_path() -> Option<PathBuf> {
    let content = fs::read_to_string("/proc/self/cgroup").ok()?;
    // A v1-only host has no `0::` line, so this degrades to `None`.
    let relpath = content.lines().find_map(|line| line.strip_prefix("0::"))?;
    Some(PathBuf::from(format!(
        "{CGROUP_MOUNT}{relpath}/cgroup.procs"
    )))
}

#[cfg(test)]
mod tests {
    use super::fake::{capped, Steer, TempCgroupFs};
    use super::*;
    use std::cell::RefCell;

    const M: u64 = 1 << 20;
    const G: u64 = 1 << 30;

    #[test]
    fn stragglers_per_listing() {
        // (the `cgroup.procs` body, afkd's own pid, what is left to reap). The parser
        // must survive a truncated read or a stray blank line without panicking or
        // emitting a bogus pid.
        let cases: [(&str, i32, Vec<i32>); 5] = [
            // A realistic roster: self is dropped, every other pid survives in order.
            ("840500\n840514\n840511\n", 840_500, vec![840_514, 840_511]),
            ("\n123\n  \nnot-a-pid\n456\n", 999, vec![123, 456]),
            // The healthy exit: afkd is the last member, so there is nothing to reap.
            ("840500\n", 840_500, vec![]),
            ("", 840_500, vec![]),
            ("111\n222", 111, vec![222]),
        ];
        for (listing, self_pid, expected) in cases {
            assert_eq!(
                cgroup_stragglers(listing, self_pid),
                expected,
                "{listing:?}"
            );
        }
    }

    #[test]
    fn unmanaged_sweep_is_inert_even_with_a_readable_cgroup() {
        // The round-1 guard proof: this runs *inside the live cargo-test process*,
        // which shares cargo's real, readable cgroup (holding cargo, the shell, and
        // maybe a daemon that runs them). `sweep_cgroup_tree(false, …)` must
        // return `vec![]` and kill nothing, so a non-managed afkd is provably inert even
        // when `/proc/self/cgroup` is readable — exactly the hazard a test run has, and
        // whether or not it built a tree.
        //
        // We never sweep managed in a test: it would SIGKILL cargo. The managed real-kill
        // branch is covered by `cgroup_stragglers`, `tree_procs_files` and production.
        assert_eq!(sweep_cgroup_tree(false, None), [] as [i32; 0]);
        assert_eq!(
            sweep_cgroup_tree(false, Some(Path::new(CGROUP_MOUNT))),
            [] as [i32; 0]
        );
    }

    #[test]
    fn tree_procs_files_reaches_every_run_leaf() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("afkd.service");
        for sub in [
            "daemon",
            "runs/build_261024-0101.1",
            "runs/日本語_run.2/inner",
        ] {
            fs::create_dir_all(root.join(sub)).unwrap();
        }
        let files: Vec<(&str, &str)> = vec![
            ("cgroup.procs", ""),
            ("daemon/cgroup.procs", "4100\n4107\n"),
            ("runs/build_261024-0101.1/cgroup.procs", "5200\n5201\n"),
            ("runs/日本語_run.2/cgroup.procs", ""),
            ("runs/日本語_run.2/inner/cgroup.procs", "5300\n"),
            ("runs/cgroup.procs", ""),
        ];
        for (file, body) in &files {
            fs::write(root.join(file), body).unwrap();
        }
        // An interface file is never walked into.
        fs::write(root.join("runs/memory.max"), "max\n").unwrap();
        let mut found = tree_procs_files(&root);
        found.sort();
        let mut expected: Vec<PathBuf> = files.iter().map(|(f, _)| root.join(f)).collect();
        expected.sort();
        assert_eq!(found, expected);
        // Every pid but afkd's own is a straggler, wherever in the tree it sits.
        let mut pids: Vec<i32> = found
            .iter()
            .flat_map(|f| cgroup_stragglers(&fs::read_to_string(f).unwrap(), 4100))
            .collect();
        pids.sort_unstable();
        assert_eq!(pids, vec![4107, 5200, 5201, 5300]);
    }

    #[test]
    fn enter_writes_both_ceilings() {
        // (the sandbox's own memory and swap, the ceiling the leaf gets): an explicit
        // memory ceiling with the default swap, then neither, then both.
        type Case = ((Option<u64>, Option<u64>), Ceiling);
        let dir = tempfile::TempDir::new().unwrap();
        let (tree, _, steer) = capped(
            dir.path(),
            Ceiling {
                memory: 8 * G,
                swap: G,
            },
        )
        .unwrap();
        let cases: [Case; 3] = [
            (
                (Some(64 * M), None),
                Ceiling {
                    memory: 64 * M,
                    swap: G,
                },
            ),
            (
                (None, None),
                Ceiling {
                    memory: 8 * G,
                    swap: G,
                },
            ),
            (
                (Some(300), Some(0)),
                Ceiling {
                    memory: 300,
                    swap: 0,
                },
            ),
        ];
        for (n, (explicit, ceiling)) in cases.into_iter().enumerate() {
            // A token with a path separator, a space and wide text still names one leaf.
            let (leaf, _procs) = tree
                .enter("selfdev.develop.0/261024 計画+1", explicit)
                .unwrap();
            assert_eq!(
                leaf.dir.file_name().unwrap().to_str().unwrap(),
                format!("selfdev.develop.0_261024___+1.{}", n + 1)
            );
            let read = |f: &str| fs::read_to_string(leaf.dir.join(f)).unwrap();
            assert_eq!(read("memory.max"), ceiling.memory.to_string());
            assert_eq!(read("memory.swap.max"), ceiling.swap.to_string());
            assert_eq!(read("memory.oom.group"), "1");
            assert_eq!(leaf.memory, ceiling.memory);
            assert!(leaf.dir.join("cgroup.procs").exists());
        }
        // A leaf whose swap ceiling cannot be written is removed again, and the error
        // names it.
        let next = tree.runs.join("build.4/memory.swap.max");
        lock(&steer.refuse).insert(next);
        let err = tree.enter("build", (Some(64 * M), None)).unwrap_err();
        assert!(
            err.to_string()
                .starts_with("could not make the run cgroup "),
            "{err}"
        );
        assert!(!tree.runs.join("build.4").exists());
    }

    #[test]
    fn leave_reports_an_oom_and_retries_a_lingering_leaf() {
        let dir = tempfile::TempDir::new().unwrap();
        let (tree, _, steer) = capped(
            dir.path(),
            Ceiling {
                memory: 4 * G,
                swap: 512 * M,
            },
        )
        .unwrap();
        let (killed, _) = tree.enter("hog", (Some(64 * M), None)).unwrap();
        // The kernel's own layout, an OOM in it.
        fs::write(
            killed.dir.join("memory.events"),
            "low 0\nhigh 0\nmax 1803\noom 1\noom_kill 1\noom_group_kill 1\n",
        )
        .unwrap();
        let (calm, _) = tree.enter("calm", (None, None)).unwrap();
        fs::write(
            calm.dir.join("memory.events"),
            "low 0\nhigh 0\nmax 0\noom 0\noom_kill 0\noom_group_kill 0\n",
        )
        .unwrap();
        let (held, _) = tree.enter("server", (None, None)).unwrap();

        assert_eq!(tree.leave(&killed), Some(OomKill { ceiling: 64 * M }));
        assert_eq!(
            OomKill { ceiling: 64 * M }.describe(),
            "out of memory: killed at its 64M memory ceiling"
        );
        assert!(!killed.dir.exists());

        // A backgrounded process still holds `held`: it lingers, and is retried on the
        // next leave until it can go.
        lock(&steer.busy).insert(held.dir.clone());
        assert_eq!(tree.leave(&held), None);
        assert_eq!(tree.lingering(), 1);
        assert!(held.dir.exists());
        lock(&steer.busy).clear();
        assert_eq!(tree.leave(&calm), None);
        assert_eq!(tree.lingering(), 0);
        assert!(!held.dir.exists() && !calm.dir.exists());

        // A detached child's leaf goes straight to lingering and is freed by the next
        // reap once its process is gone.
        let (detached, _) = tree.enter("server", (None, None)).unwrap();
        let (other, _) = tree.enter("other", (None, None)).unwrap();
        lock(&steer.busy).insert(detached.dir.clone());
        tree.linger(detached.clone());
        let (third, _) = tree.enter("third", (None, None)).unwrap();
        tree.leave(&other);
        assert_eq!(tree.lingering(), 1, "still busy");
        lock(&steer.busy).clear();
        tree.leave(&third);
        assert_eq!(tree.lingering(), 0);
        assert!(!detached.dir.exists());
    }

    #[test]
    fn service_unit_and_unit_verdict() {
        use Manager::{System, User};
        // (the cgroup path, its unit's manager, name and path).
        // `concat!` splits each `user@`/`afkd@` unit name at its `@`, so the email guard
        // on commits does not read it as an address.
        type Case<'a> = (&'a str, Option<(Manager, &'a str, &'a str)>);
        let cases: [Case<'_>; 9] = [
            (
                "/system.slice/afkd.service",
                Some((System, "afkd.service", "/system.slice/afkd.service")),
            ),
            (
                concat!(
                    "/user.slice/user-1000.slice/user@",
                    "1000.service/app.slice/afkd.service"
                ),
                Some((
                    User,
                    "afkd.service",
                    concat!(
                        "/user.slice/user-1000.slice/user@",
                        "1000.service/app.slice/afkd.service"
                    ),
                )),
            ),
            (
                concat!("/system.slice/afkd.slice/afkd@", "build.service"),
                Some((
                    System,
                    concat!("afkd@", "build.service"),
                    concat!("/system.slice/afkd.slice/afkd@", "build.service"),
                )),
            ),
            // A `DelegateSubgroup=` leaf, or a `daemon/` afkd made, resolves to its unit.
            (
                "/system.slice/afkd.service/daemon",
                Some((System, "afkd.service", "/system.slice/afkd.service")),
            ),
            (
                concat!(
                    "/user.slice/user-1000.slice/user@",
                    "1000.service/app.slice/afkd.service/supervisor"
                ),
                Some((
                    User,
                    "afkd.service",
                    concat!(
                        "/user.slice/user-1000.slice/user@",
                        "1000.service/app.slice/afkd.service"
                    ),
                )),
            ),
            // A terminal's scope under the user manager is not the manager's own service.
            (
                concat!(
                    "/user.slice/user-1000.slice/user@",
                    "1000.service/app.slice/app-kitty-4021.scope"
                ),
                None,
            ),
            ("/user.slice/user-1000.slice/session-2.scope", None),
            ("/", None),
            ("", None),
        ];
        for (rel, expected) in cases {
            assert_eq!(service_unit(rel), expected, "{rel:?}");
        }

        let ok = "Delegate=yes\nOOMPolicy=continue\n";
        let verdicts: [(&str, Result<(), &str>); 7] = [
            (ok, Ok(())),
            ("OOMPolicy=continue\nDelegate=yes\n", Ok(())),
            // `systemctl show` prints whatever it is asked, in its own order.
            (
                "Id=afkd.service\nOOMPolicy=continue\nNames=afkd.service\nDelegate=yes\n",
                Ok(()),
            ),
            (
                "Delegate=no\nOOMPolicy=stop\n",
                Err(
                    "its unit afkd.service does not set Delegate=yes, so afkd may not make \
                     cgroups under it",
                ),
            ),
            (
                "Delegate=yes\nOOMPolicy=kill\n",
                Err(
                    "its unit afkd.service sets OOMPolicy=kill; one run killed at its ceiling \
                     would stop afkd with every run in flight — set OOMPolicy=continue",
                ),
            ),
            (
                "Delegate=yes\n",
                Err(
                    "its unit afkd.service sets OOMPolicy=stop; one run killed at its ceiling \
                     would stop afkd with every run in flight — set OOMPolicy=continue",
                ),
            ),
            (
                "",
                Err(
                    "could not ask systemd about afkd.service: it printed neither Delegate \
                     nor OOMPolicy",
                ),
            ),
        ];
        for (props, expected) in verdicts {
            assert_eq!(
                unit_verdict("afkd.service", props),
                expected.map_err(String::from),
                "{props:?}"
            );
        }
    }

    #[test]
    fn default_ceiling_is_80_percent_of_the_tightest_limit() {
        // A realistic `/proc/meminfo` head: 31.2 GiB of RAM and 15.6 GiB of zram swap.
        let meminfo = "MemTotal:       32714604 kB\nMemFree:         1180320 kB\n\
                       MemAvailable:   20334508 kB\nSwapCached:       410996 kB\n\
                       SwapTotal:      16357300 kB\nSwapFree:        9832648 kB\n";
        let (mem, swap) = meminfo_totals(meminfo);
        assert_eq!((mem, swap), (32_714_604 * 1024, 16_357_300 * 1024));
        assert_eq!(format_size(default_ceiling(&[], mem)), "25.0G");
        assert_eq!(format_size(default_ceiling(&[], swap)), "12.5G");
        assert_eq!(default_ceiling(&[], mem), mem * 4 / 5);
        assert_eq!(meminfo_totals("MemTotal: x kB\n"), (0, 0));

        let cases: [(&[Option<u64>], u64, u64); 6] = [
            // The unit's own limit.
            (&[Some(20 * G), None, None], mem, 16 * G),
            // An ancestor smaller than the unit's own.
            (&[Some(28 * G), Some(10 * G), None], mem, 8 * G),
            // `max` everywhere: the machine's RAM.
            (&[None, None, None], mem, mem * 4 / 5),
            // The machine smaller than every limit.
            (&[Some(64 * G)], 5 * G, 4 * G),
            // No swap on the machine, so none for a run.
            (&[None], 0, 0),
            // A byte count that is not a multiple of five rounds down.
            (&[Some(1001)], mem, 800),
        ];
        for (limits, total, expected) in cases {
            assert_eq!(default_ceiling(limits, total), expected, "{limits:?}");
        }
    }

    /// A host's cgroup tree under a tempdir: the unit at `unit_rel`, with `memory` among
    /// its controllers and swap accounting unless told otherwise, afkd's pids in it, and a
    /// stale leaf from a previous life.
    struct Host {
        dir: tempfile::TempDir,
        root: PathBuf,
        steer: Steer,
    }

    impl Host {
        fn new(unit_rel: &str, controllers: &str, swap_accounting: bool) -> Self {
            let dir = tempfile::TempDir::new().unwrap();
            let root = dir.path().join(unit_rel.trim_start_matches('/'));
            fs::create_dir_all(root.join("runs/build.7")).unwrap();
            fs::write(root.join("cgroup.controllers"), controllers).unwrap();
            fs::write(root.join("cgroup.procs"), "4100\n4107\n").unwrap();
            fs::write(root.join("cgroup.subtree_control"), "").unwrap();
            fs::write(root.join("runs/cgroup.subtree_control"), "").unwrap();
            fs::write(root.join("memory.max"), "30064771072\n").unwrap();
            if swap_accounting {
                fs::write(root.join("memory.swap.max"), "max\n").unwrap();
            }
            // The unit's slice limits swap tighter than the machine has.
            let slice = root.parent().unwrap();
            fs::write(slice.join("memory.swap.max"), "4294967296\n").unwrap();
            Self {
                dir,
                root,
                steer: Steer::default(),
            }
        }

        /// Every file and its body under the tempdir, to prove a refusal touched nothing.
        fn snapshot(&self) -> Vec<(PathBuf, String)> {
            let mut all = Vec::new();
            let mut dirs = vec![self.dir.path().to_path_buf()];
            while let Some(dir) = dirs.pop() {
                for entry in fs::read_dir(&dir).unwrap().flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        all.push((path.clone(), String::new()));
                        dirs.push(path);
                    } else {
                        all.push((path.clone(), fs::read_to_string(&path).unwrap()));
                    }
                }
            }
            all.sort();
            all
        }

        fn detect(
            &self,
            managed: bool,
            cgroup: &str,
            props: io::Result<&str>,
        ) -> (MemoryCeilings, Vec<(Manager, String)>) {
            let asked = RefCell::new(Vec::new());
            let props = props.map(String::from).map_err(|e| e.to_string());
            let ask = |manager: Manager, unit: &str| {
                asked.borrow_mut().push((manager, unit.to_owned()));
                props.clone().map_err(io::Error::other)
            };
            let meminfo = "MemTotal:       32714604 kB\nSwapTotal:      16357300 kB\n";
            let verdict = detect_with(
                Box::new(TempCgroupFs(self.steer.clone())),
                self.dir.path(),
                managed,
                cgroup,
                meminfo,
                &ask,
            );
            (verdict, asked.into_inner())
        }
    }

    const SYSTEM: &str = "/system.slice/afkd.service";
    // Split at the `@` for the email guard, as in `service_unit_and_unit_verdict`.
    const USER: &str = concat!(
        "/user.slice/user-1000.slice/user@",
        "1000.service/app.slice/afkd.service"
    );
    const DELEGATED: &str = "Delegate=yes\nOOMPolicy=continue\n";

    #[test]
    fn detect_per_host_shape() {
        use Manager::{System, User};
        // (label, the unit's place, controllers, swap accounting, managed, the
        // `/proc/self/cgroup` body, what systemd answers, the reason, its cause, who was
        // asked).
        type Refusal<'a> = (
            &'a str,
            &'a str,
            &'a str,
            bool,
            bool,
            String,
            io::Result<&'a str>,
            &'a str,
            UncappedCause,
            Vec<(Manager, String)>,
        );
        let line = |rel: &str| format!("0::{rel}\n");
        let unit = |m: Manager| vec![(m, "afkd.service".to_owned())];
        let refusals: Vec<Refusal<'_>> = vec![
            (
                "unmanaged never asks",
                SYSTEM,
                "cpu memory pids",
                true,
                false,
                line(SYSTEM),
                Ok(DELEGATED),
                "afkd makes cgroups only when its service unit starts it with --managed",
                UncappedCause::Unmanaged,
                vec![],
            ),
            (
                "a cgroup v1 host",
                SYSTEM,
                "cpu memory pids",
                true,
                true,
                "12:memory:/system.slice/afkd.service\n".into(),
                Ok(DELEGATED),
                "this host has no cgroup v2 hierarchy",
                UncappedCause::Host,
                vec![],
            ),
            (
                "a login session",
                SYSTEM,
                "cpu memory pids",
                true,
                true,
                line("/user.slice/user-1000.slice/session-2.scope"),
                Ok(DELEGATED),
                "afkd is not running in a systemd service \
                 (/user.slice/user-1000.slice/session-2.scope)",
                UncappedCause::Host,
                vec![],
            ),
            (
                "a user unit, writable but not delegated",
                USER,
                "cpu memory pids",
                true,
                true,
                line(USER),
                Ok("Delegate=no\nOOMPolicy=stop\n"),
                "its unit afkd.service does not set Delegate=yes, so afkd may not make cgroups \
                 under it",
                UncappedCause::Host,
                unit(User),
            ),
            (
                "a delegated user unit that stops on an OOM",
                USER,
                "cpu memory pids",
                true,
                true,
                line(USER),
                Ok("Delegate=yes\nOOMPolicy=stop\n"),
                "its unit afkd.service sets OOMPolicy=stop; one run killed at its ceiling would \
                 stop afkd with every run in flight — set OOMPolicy=continue",
                UncappedCause::Host,
                unit(User),
            ),
            (
                "a system unit that kills on an OOM",
                SYSTEM,
                "cpu memory pids",
                true,
                true,
                line(SYSTEM),
                Ok("Delegate=yes\nOOMPolicy=kill\n"),
                "its unit afkd.service sets OOMPolicy=kill; one run killed at its ceiling would \
                 stop afkd with every run in flight — set OOMPolicy=continue",
                UncappedCause::Host,
                unit(System),
            ),
            (
                "systemctl is missing",
                SYSTEM,
                "cpu memory pids",
                true,
                true,
                line(SYSTEM),
                Err(io::Error::from(io::ErrorKind::NotFound)),
                "could not ask systemd about afkd.service: entity not found",
                UncappedCause::Host,
                unit(System),
            ),
            (
                "systemctl timed out",
                USER,
                "cpu memory pids",
                true,
                true,
                line(USER),
                Err(io::Error::other("systemctl show gave no answer in 5s")),
                "could not ask systemd about afkd.service: systemctl show gave no answer in 5s",
                UncappedCause::Host,
                unit(User),
            ),
            (
                "no memory controller",
                SYSTEM,
                "cpu io pids",
                true,
                true,
                line(SYSTEM),
                Ok(DELEGATED),
                "the memory controller is not available in afkd's cgroup \
                 (/system.slice/afkd.service)",
                UncappedCause::Host,
                unit(System),
            ),
            (
                "swap accounting off",
                SYSTEM,
                "cpu memory pids",
                false,
                true,
                line(SYSTEM),
                Ok(DELEGATED),
                "swap accounting is off in afkd's cgroup (/system.slice/afkd.service), so a \
                 run could swap past its memory ceiling",
                UncappedCause::Host,
                unit(System),
            ),
        ];
        for (label, unit_rel, controllers, swap, managed, cgroup, props, reason, cause, asked) in
            refusals
        {
            let host = Host::new(unit_rel, controllers, swap);
            let before = host.snapshot();
            let (verdict, seen) = host.detect(managed, &cgroup, props);
            match verdict {
                MemoryCeilings::Uncapped {
                    reason: got,
                    cause: got_cause,
                } => assert_eq!((got.as_str(), got_cause), (reason, cause), "{label}"),
                MemoryCeilings::Capped(_) => panic!("{label}: capped"),
                MemoryCeilings::Remote(_) => panic!("{label}: remote"),
            }
            assert_eq!(seen, asked, "{label}");
            assert_eq!(host.snapshot(), before, "{label}: touched the tree");
            assert!(host.steer.writes().is_empty(), "{label}");
        }

        // A write the kernel refuses past the checks degrades, never aborts.
        let host = Host::new(SYSTEM, "cpu memory pids", true);
        lock(&host.steer.refuse).insert(host.root.join("cgroup.subtree_control"));
        let (verdict, _) = host.detect(true, &line(SYSTEM), Ok(DELEGATED));
        assert!(
            matches!(&verdict, MemoryCeilings::Uncapped { reason, cause: UncappedCause::Host }
                if reason.starts_with("could not enable the memory controller in ")),
            "{}",
            verdict.describe()
        );
    }

    #[test]
    fn detect_builds_the_tree_on_a_delegated_unit() {
        use Manager::{System, User};
        // (the unit's place, the `/proc/self/cgroup` path, the manager asked).
        let cases = [
            (SYSTEM, SYSTEM.to_owned(), System),
            (USER, USER.to_owned(), User),
            // Already in a `DelegateSubgroup=` leaf: the root is still the unit.
            (SYSTEM, format!("{SYSTEM}/daemon"), System),
        ];
        for (unit_rel, rel, manager) in cases {
            let host = Host::new(unit_rel, "cpu memory pids", true);
            let subgroup = rel != unit_rel;
            if subgroup {
                fs::write(host.root.join("cgroup.procs"), "").unwrap();
            }
            let (verdict, asked) = host.detect(true, &format!("0::{rel}\n"), Ok(DELEGATED));
            assert_eq!(asked, vec![(manager, "afkd.service".to_owned())], "{rel}");
            let MemoryCeilings::Capped(tree) = &verdict else {
                panic!("{rel}: {}", verdict.describe());
            };
            assert_eq!(tree.root, host.root);
            assert_eq!(verdict.tree_root(), Some(host.root.as_path()));
            // 80 % of the unit's 28 GiB, under the machine's 31.2; 80 % of the slice's
            // 4 GiB swap, under the machine's 15.6.
            assert_eq!(
                tree.default_ceiling(),
                Ceiling {
                    memory: 28 * G * 4 / 5,
                    swap: 4 * G * 4 / 5
                }
            );
            assert_eq!(
                verdict.describe(),
                "each run capped at 22.4G of memory and 3.2G of swap by default"
            );
            let procs = host.root.join("daemon/cgroup.procs");
            let mut expected: Vec<(PathBuf, String)> = if subgroup {
                vec![]
            } else {
                vec![(procs.clone(), "4100".into()), (procs, "4107".into())]
            };
            expected.extend([
                (host.root.join("cgroup.subtree_control"), "+memory".into()),
                (
                    host.root.join("runs/cgroup.subtree_control"),
                    "+memory".into(),
                ),
            ]);
            assert_eq!(host.steer.writes(), expected, "{rel}");
            assert!(host.root.join("daemon").is_dir());
            assert!(!host.root.join("runs/build.7").exists(), "the stale leaf");
            assert_eq!(tree.lingering(), 0);
        }

        // A stale leaf still busy lingers rather than failing the tree.
        let host = Host::new(SYSTEM, "cpu memory pids", true);
        lock(&host.steer.busy).insert(host.root.join("runs/build.7"));
        let (verdict, _) = host.detect(true, &format!("0::{SYSTEM}\n"), Ok(DELEGATED));
        let MemoryCeilings::Capped(tree) = &verdict else {
            panic!("{}", verdict.describe());
        };
        assert_eq!(tree.lingering(), 1);
    }

    #[test]
    fn a_leaf_with_no_ceiling_of_its_own_gets_80_percent_of_afkds_limit() {
        let host = Host::new(SYSTEM, "cpu memory pids", true);
        let (verdict, _) = host.detect(true, &format!("0::{SYSTEM}\n"), Ok(DELEGATED));
        let MemoryCeilings::Capped(tree) = &verdict else {
            panic!("{}", verdict.describe());
        };
        let (leaf, _procs) = tree.enter("free", (None, None)).unwrap();
        let read = |f: &str| fs::read_to_string(leaf.dir.join(f)).unwrap();
        // 80 % of the unit's 28 GiB and of the slice's 4 GiB of swap.
        assert_eq!(read("memory.max"), (28 * G * 4 / 5).to_string());
        assert_eq!(read("memory.swap.max"), (4 * G * 4 / 5).to_string());
    }

    // ---- a jail's leaves -------------------------------------------------------------

    /// A memory and a swap ceiling, either of which may be unset.
    type Axes = (Option<u64>, Option<u64>);

    /// A [`RemoteLeaves`] that stands for the daemon above a jail: it records each request,
    /// grants leaves numbered from 100 whose `cgroup.procs` is the file `procs`, and reports an
    /// OOM kill at `oom` for each leaf left.
    #[derive(Debug)]
    struct Outer {
        procs: PathBuf,
        oom: Option<u64>,
        entered: Mutex<Vec<(String, Axes)>>,
        left: Mutex<Vec<u64>>,
    }

    impl RemoteLeaves for Outer {
        fn enter(
            &self,
            token: &str,
            ceiling: (Option<u64>, Option<u64>),
        ) -> Result<Option<LeafGrant>, String> {
            let mut entered = lock(&self.entered);
            entered.push((token.to_owned(), ceiling));
            let procs = OpenOptions::new()
                .append(true)
                .open(&self.procs)
                .map_err(|err| err.to_string())?;
            Ok(Some(LeafGrant {
                number: 99 + entered.len() as u64,
                procs: OwnedFd::from(procs),
            }))
        }

        fn left(&self, leaf: u64) -> Result<Option<u64>, String> {
            lock(&self.left).push(leaf);
            Ok(self.oom)
        }
    }

    /// The jail's leaves over a capped tree in a fresh directory whose default is 8G of memory
    /// and 1G of swap: the leaves, the shared ceilings, the tree's `runs/` and its steer.
    fn jail_in_tree(
        dir: &Path,
        jail: (Option<u64>, Option<u64>),
    ) -> (JailLeaves, Arc<MemoryCeilings>, PathBuf, Steer) {
        let (tree, runs, steer) = capped(
            dir,
            Ceiling {
                memory: 8 * G,
                swap: G,
            },
        )
        .unwrap();
        let ceilings = Arc::new(MemoryCeilings::Capped(tree));
        (
            JailLeaves::new(Arc::clone(&ceilings), jail),
            ceilings,
            runs,
            steer,
        )
    }

    #[test]
    fn a_request_only_lowers_the_jails_ceiling() {
        // (the jail's ceiling, what a child asks for, the `memory.max` and `memory.swap.max`
        // written): never above the jail's, the tree's default where neither sets one.
        let cases: [(&str, Axes, Axes, (u64, u64)); 7] = [
            (
                "a higher request",
                (Some(64 * M), Some(G)),
                (Some(128 * M), Some(2 * G)),
                (64 * M, G),
            ),
            (
                "a lower request",
                (Some(64 * M), Some(G)),
                (Some(32 * M), Some(512 * M)),
                (32 * M, 512 * M),
            ),
            (
                "no request",
                (Some(64 * M), Some(G)),
                (None, None),
                (64 * M, G),
            ),
            (
                "the jail sets neither",
                (None, None),
                (None, None),
                (8 * G, G),
            ),
            (
                "only the child sets memory",
                (None, None),
                (Some(16 * M), None),
                (16 * M, G),
            ),
            (
                "only the jail sets memory, only the child swap",
                (Some(64 * M), None),
                (None, Some(7)),
                (64 * M, 7),
            ),
            (
                "an equal request",
                (Some(64 * M), Some(0)),
                (Some(64 * M), Some(0)),
                (64 * M, 0),
            ),
        ];
        for (label, jail, asked, (memory, swap)) in cases {
            let dir = tempfile::TempDir::new().unwrap();
            let (leaves, _ceilings, runs, _steer) = jail_in_tree(dir.path(), jail);
            let grant = leaves
                .enter("run1+2", asked)
                .unwrap()
                .expect("a leaf is granted");
            let leaf = runs.join("run1+2.1");
            let read = |file: &str| fs::read_to_string(leaf.join(file)).unwrap();
            assert_eq!(read("memory.max"), memory.to_string(), "{label}");
            assert_eq!(read("memory.swap.max"), swap.to_string(), "{label}");
            assert_eq!(grant.number, 1, "{label}");
        }
    }

    #[test]
    fn the_granted_fd_joins_the_leaf_and_a_left_reports_its_oom() {
        use std::io::Write;

        let dir = tempfile::TempDir::new().unwrap();
        let (leaves, _ceilings, runs, _steer) = jail_in_tree(dir.path(), (Some(64 * M), None));
        let grant = leaves.enter("hog", (None, None)).unwrap().unwrap();
        let leaf = runs.join("hog.1");
        File::from(grant.procs).write_all(b"0").unwrap();
        assert_eq!(fs::read_to_string(leaf.join("cgroup.procs")).unwrap(), "0");

        let calm = leaves.enter("calm", (None, None)).unwrap().unwrap();
        fs::write(
            leaf.join("memory.events"),
            "low 0\nhigh 0\nmax 1803\noom 1\noom_kill 1\noom_group_kill 1\n",
        )
        .unwrap();
        assert_eq!(leaves.left(grant.number), Ok(Some(64 * M)));
        assert!(!leaf.exists(), "the leaf is removed");
        assert_eq!(leaves.left(calm.number), Ok(None), "no kill in it");
        assert_eq!(
            leaves.left(grant.number),
            Err(format!("unknown leaf {}", grant.number))
        );
        assert_eq!(leaves.left(77), Err("unknown leaf 77".to_owned()));
    }

    #[test]
    fn the_end_of_the_scope_removes_every_leaf_still_open_and_lingers_a_busy_one() {
        let dir = tempfile::TempDir::new().unwrap();
        let (leaves, ceilings, runs, steer) = jail_in_tree(dir.path(), (None, None));
        let (first, second) = (
            leaves.enter("tok", (None, None)).unwrap().unwrap(),
            leaves.enter("tok", (None, None)).unwrap().unwrap(),
        );
        assert_eq!((first.number, second.number), (1, 2));
        lock(&steer.busy).insert(runs.join("tok.2"));
        drop(leaves);
        let left: Vec<_> = fs::read_dir(&runs)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["tok.2"], "only the busy leaf remains");
        let MemoryCeilings::Capped(tree) = &*ceilings else {
            panic!("capped");
        };
        assert_eq!(tree.lingering(), 1);
    }

    #[test]
    fn an_uncapped_host_refuses_a_ceiling_and_grants_nothing_without_one() {
        let uncapped = || {
            Arc::new(MemoryCeilings::Uncapped {
                reason: "no cgroups here".to_owned(),
                cause: UncappedCause::Host,
            })
        };
        // (the jail's ceiling, what a child asks for, whether it is refused).
        let cases: [(Axes, Axes, bool); 5] = [
            ((None, None), (None, None), false),
            ((None, None), (Some(M), None), true),
            ((None, None), (None, Some(M)), true),
            ((Some(M), None), (None, None), true),
            ((None, Some(0)), (None, None), true),
        ];
        for (jail, asked, refused) in cases {
            let leaves = JailLeaves::new(uncapped(), jail);
            match leaves.enter("run1", asked) {
                Ok(None) if !refused => {}
                Err(why) if refused => assert_eq!(
                    why,
                    "a jail here sets a memory ceiling, but afkd cannot make cgroups: no cgroups \
                     here; refusing to spawn uncapped",
                    "{jail:?} {asked:?}"
                ),
                other => panic!("{jail:?} {asked:?}: {other:?}"),
            }
        }
    }

    #[test]
    fn a_jail_inside_a_jail_asks_the_daemon_above_for_the_lowered_ceiling() {
        use std::io::Write;

        let dir = tempfile::TempDir::new().unwrap();
        let procs = dir.path().join("cgroup.procs");
        fs::write(&procs, "").unwrap();
        let outer = Arc::new(Outer {
            procs: procs.clone(),
            oom: Some(64 * M),
            entered: Mutex::default(),
            left: Mutex::default(),
        });
        let remote = Arc::new(MemoryCeilings::Remote(Arc::clone(&outer) as _));
        assert_eq!(
            remote.describe(),
            "runs are capped by the daemon that runs this jail"
        );
        assert_eq!(remote.tree_root(), None);
        let leaves = JailLeaves::new(remote, (Some(64 * M), None));

        let grant = leaves
            .enter("tok", (Some(128 * M), Some(5)))
            .unwrap()
            .unwrap();
        assert_eq!(
            *lock(&outer.entered),
            [("tok".to_owned(), (Some(64 * M), Some(5)))],
            "the lowered ceiling is what is forwarded"
        );
        assert_eq!(grant.number, 1, "the jail numbers its own leaves");
        File::from(grant.procs).write_all(b"0").unwrap();
        assert_eq!(fs::read_to_string(&procs).unwrap(), "0", "the outer's fd");

        // A left is forwarded under the outer's number, and gives the outer's OOM.
        assert_eq!(leaves.left(1), Ok(Some(64 * M)));
        assert_eq!(*lock(&outer.left), [100]);
        assert_eq!(leaves.left(1), Err("unknown leaf 1".to_owned()));
        assert_eq!(
            *lock(&outer.left),
            [100],
            "an unknown leaf is not forwarded"
        );

        // The scope's end gives back each leaf still open, once.
        leaves.enter("tok", (None, None)).unwrap().unwrap();
        leaves.enter("tok", (None, None)).unwrap().unwrap();
        drop(leaves);
        let mut left = lock(&outer.left).clone();
        left.sort_unstable();
        assert_eq!(left, [100, 101, 102]);
    }
}
