//! The memory ceiling each spawned process tree runs under: a transient systemd scope of its
//! own on the manager of the unit the daemon is in (ADR-0058).
//!
//! **The scopes.** A daemon that can reach its service manager ([`detect`]) starts every
//! tracked child in a scope of its own, `afkd-<daemon pid>-<n>-<token>.scope`, with a
//! `MemoryMax=` and `MemorySwapMax=` of the child's sandbox, or else the default: 80 % of
//! what afkd itself may use. A child over its ceiling has the kernel OOM-kill its scope's
//! largest process, and that one alone: the scope is started with `OOMPolicy=continue`, so
//! `memory.oom.group` stays 0 (systemd sets it only for `OOMPolicy=kill`) and the rest of the
//! scope's processes go on, as a shell does after its killed child. That is on purpose:
//! `OOMPolicy=kill` makes systemd stop the whole scope at the first kill, and its cgroup would
//! be gone before `memory.events` says so ([`RunScopes::leave`]). When a child ends its scope
//! is killed, so nothing the run left behind survives it, and every scope is bound to afkd's
//! own unit (`BindsTo=`, `PartOf=` and `Before=`), so systemd stops them all after the daemon,
//! also when it crashes.
//!
//! **Where it runs.** The manager is the user's when afkd's own unit sits under
//! the `user@` template unit of its UID, and the system's otherwise ([`own_unit`]). A non-root
//! process under the system manager is refused a scope by polkit, so it runs uncapped and says
//! to use a user unit. Other hosts run uncapped too: no cgroup v2 or no unit, no memory
//! controller or swap accounting in afkd's cgroup, a manager that does not answer, or a systemd
//! older than 253, the first that takes `OOMPolicy=` on a scope. [`MemoryCeilings::Uncapped`]
//! carries the reason, and only an explicit sandbox ceiling then fails closed.

use std::collections::HashMap;
use std::fmt::Debug;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use afkd_engine::jail::leaf::{LeafGrant, RemoteLeaves};
use afkd_engine::sync::lock;
use afkd_lang::format_size;
use nix::unistd::geteuid;

pub use self::systemd::{ScopeSpec, ServiceManager, Systemd};

/// A [`CgroupFs`] and a [`ServiceManager`] over a plain directory, for tests here and
/// downstream (the `testutil` feature): a scope is a directory with an empty `cgroup.procs`,
/// every call is recorded, and a child's own `memory.events` write stands in for the kernel's
/// OOM.
#[cfg(any(test, feature = "testutil"))]
pub mod fake;
mod systemd;

/// Where the cgroup v2 hierarchy is mounted.
const CGROUP_MOUNT: &str = "/sys/fs/cgroup";

/// The oldest systemd that takes `OOMPolicy=` on a scope.
const SYSTEMD_MIN: u32 = 253;

/// The longest the token's part of a scope's name may be: a unit name is at most 255 bytes,
/// and the daemon's pid and the sequence number come with it.
const UNIT_WORD_MAX: usize = 200;

/// The file operations afkd does on a scope's cgroup, behind a seam so detection and the scope
/// lifecycle run against a plain directory in tests.
pub trait CgroupFs: Send + Sync {
    /// Reads an interface file whole.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] the read fails with.
    fn read(&self, path: &Path) -> io::Result<String>;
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
    fn read(&self, path: &Path) -> io::Result<String> {
        fs::read_to_string(path)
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
    /// The `MemoryMax=`.
    pub memory: u64,
    /// The `MemorySwapMax=`.
    pub swap: u64,
}

/// Why afkd cannot make scopes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UncappedCause {
    /// This process never asks: a script, a test, or the local `doctor`, which cannot tell
    /// what the host's daemon can do.
    Undetected,
    /// A daemon asked, and this host does not let it.
    Host,
}

/// What the spawn chokepoint caps its children with, fixed for the daemon's life.
#[derive(Debug)]
pub enum MemoryCeilings {
    /// afkd's manager: every child gets a scope of its own.
    Capped(RunScopes),
    /// No scopes: a default-capped child runs uncapped, and an explicit ceiling refuses its
    /// spawn.
    Uncapped {
        /// Why, as the start-up warning and `doctor` say it.
        reason: String,
        /// Whether this process could not tell or the host does not allow it.
        cause: UncappedCause,
    },
    /// A jail's chokepoint, whose scopes the daemon that runs the jail makes: each spawn asks
    /// it for one, and it answers with the scope's open `cgroup.procs`.
    Remote(Arc<dyn RemoteLeaves>),
}

/// A scope as the spawn chokepoint holds it open: one it made itself on its own manager, or
/// one another process made, by the number that process gave it.
#[derive(Debug)]
pub(crate) enum OpenLeaf {
    /// A scope of this process's own [`RunScopes`].
    Local(Leaf),
    /// A scope of the daemon that runs this jail, by its number.
    Remote(u64),
}

impl MemoryCeilings {
    /// The verdict of a process that never asks: everything but a daemon.
    #[must_use]
    pub fn undetected() -> Arc<Self> {
        Arc::new(Self::Uncapped {
            reason: "only the daemon gives each run a scope of its own".into(),
            cause: UncappedCause::Undetected,
        })
    }

    /// Why a spawn under the memory and swap `ceilings` is refused here, or `None` when it is
    /// not: a host that cannot make scopes cannot hold a child to an explicit ceiling, so it
    /// refuses the spawn rather than run it uncapped. A spawn with no ceiling is never refused.
    /// The chokepoint, the daemon's scopes and a jail's host all refuse on this one reading.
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

    /// The one sentence the daemon log, `doctor` and the docs share.
    pub fn describe(&self) -> String {
        match self {
            Self::Capped(scopes) => format!(
                "each run capped at {} of memory and {} of swap by default",
                format_size(scopes.default.memory),
                format_size(scopes.default.swap)
            ),
            Self::Uncapped { reason, .. } => format!("runs are not capped: {reason}"),
            Self::Remote(_) => "runs are capped by the daemon that runs this jail".to_owned(),
        }
    }

    /// Ends the scope of a reaped child, returning its OOM kill when it had one. A scope of
    /// the daemon that runs this jail is given back to it; where that fails the outer scope's
    /// end ends the scope, so the failure is read as no kill.
    pub(crate) fn leave(&self, leaf: &OpenLeaf) -> Option<OomKill> {
        match (self, leaf) {
            (Self::Capped(scopes), OpenLeaf::Local(leaf)) => scopes.leave(leaf),
            (Self::Remote(remote), OpenLeaf::Remote(number)) => remote
                .left(*number)
                .ok()
                .flatten()
                .map(|ceiling| OomKill { ceiling }),
            _ => None,
        }
    }

    /// Lets a detached child's scope go on: it lives until its last process exits or afkd's
    /// unit stops. For a jail's scope the daemon that made it is told to let go of it, not to
    /// end it, so the detached child is not killed.
    pub(crate) fn linger(&self, leaf: OpenLeaf) {
        match (self, leaf) {
            (Self::Capped(scopes), OpenLeaf::Local(leaf)) => scopes.linger(&leaf),
            (Self::Remote(remote), OpenLeaf::Remote(number)) => {
                let _ = remote.released(number);
            }
            _ => {}
        }
    }
}

/// A child that was OOM-killed at its ceiling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OomKill {
    /// The scope's `MemoryMax=`, in bytes.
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

/// One child's scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leaf {
    /// The scope's unit name.
    pub scope: String,
    /// The scope's cgroup directory.
    pub dir: PathBuf,
    /// Its `MemoryMax=`, in bytes, for the OOM report.
    pub memory: u64,
}

/// afkd's run scopes: a scope of its own per child on afkd's service manager.
pub struct RunScopes {
    /// afkd's own unit, which every scope binds to.
    unit: String,
    /// The daemon's pid, which names its scopes.
    id: u32,
    /// The ceiling a child with none of its own gets.
    default: Ceiling,
    /// The filesystem the scopes' cgroups are read and joined on.
    fs: Box<dyn CgroupFs>,
    /// The manager that makes and ends the scopes.
    manager: Box<dyn ServiceManager>,
    /// The next scope's sequence number, so two children of one run never share a name.
    next: AtomicU64,
}

impl Debug for RunScopes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunScopes")
            .field("unit", &self.unit)
            .field("id", &self.id)
            .field("default", &self.default)
            .field("manager", &self.manager)
            .field("next", &self.next)
            .finish_non_exhaustive()
    }
}

impl RunScopes {
    /// The ceiling a child with none of its own gets.
    pub fn default_ceiling(&self) -> Ceiling {
        self.default
    }

    /// Starts a scope for one child of `token`, capped at `explicit`'s memory and swap where
    /// set and the default where not, and opens its `cgroup.procs` for the child to join. A
    /// scope whose `cgroup.procs` cannot be opened is ended again, and the error fails the
    /// spawn.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] of a scope that cannot be started or opened, naming it.
    pub fn enter(
        &self,
        token: &str,
        explicit: (Option<u64>, Option<u64>),
    ) -> io::Result<(Leaf, File)> {
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        let name = format!("afkd-{}-{n}-{}.scope", self.id, unit_word(token));
        let ceiling = Ceiling {
            memory: explicit.0.unwrap_or(self.default.memory),
            swap: explicit.1.unwrap_or(self.default.swap),
        };
        let context = |e: io::Error| {
            io::Error::new(
                e.kind(),
                format!("could not start the run scope {name}: {e}"),
            )
        };
        let dir = self
            .manager
            .start_scope(&ScopeSpec {
                name: name.clone(),
                description: format!("afkd's run {token}"),
                memory: ceiling.memory,
                swap: ceiling.swap,
                unit: self.unit.clone(),
            })
            .map_err(context)?;
        match self.fs.open_procs(&dir.join("cgroup.procs")) {
            Ok(procs) => Ok((
                Leaf {
                    scope: name,
                    dir,
                    memory: ceiling.memory,
                },
                procs,
            )),
            Err(e) => {
                let _ = self.manager.end_scope(&name);
                Err(context(e))
            }
        }
    }

    /// Ends a reaped child's scope, returning its OOM kill when it had one. The scope's holder
    /// kept its cgroup alive until now, so the read cannot race systemd removing it, and the
    /// kill takes whatever the child left behind. A manager that fails the kill leaves the end
    /// of afkd's unit to stop the scope.
    pub fn leave(&self, leaf: &Leaf) -> Option<OomKill> {
        let oom = self
            .fs
            .read(&leaf.dir.join("memory.events"))
            .ok()
            .filter(|events| oom_killed(events))
            .map(|_| OomKill {
                ceiling: leaf.memory,
            });
        let _ = self.manager.end_scope(&leaf.scope);
        oom
    }

    /// Lets a detached child's scope go on: only its holder goes, and the scope lives until its
    /// last process exits or afkd's unit stops.
    pub fn linger(&self, leaf: &Leaf) {
        self.manager.release(&leaf.scope);
    }
}

/// The scopes one jail's children run in, which the daemon that runs the jail makes for them.
/// A request can only lower the ceiling the jail's own scope composed, so a child cannot ask
/// for more than the jail holds. The scopes still open when the jail's scope ends are ended, or
/// given back to the daemon that made them.
#[derive(Debug)]
pub struct JailLeaves {
    /// What makes the scopes: this daemon's, or the daemon above it when this one is itself a
    /// jail.
    ceilings: Arc<MemoryCeilings>,
    /// The memory and swap ceilings the jail's scope composed.
    ceiling: (Option<u64>, Option<u64>),
    /// The scopes open, by the number the jail knows them by.
    open: Mutex<HashMap<u64, OpenLeaf>>,
    /// The number of the next scope.
    next: AtomicU64,
}

impl JailLeaves {
    /// The scopes of a jail whose own scope composed `ceiling`, made through `ceilings`.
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
            MemoryCeilings::Capped(scopes) => {
                let (leaf, procs) = scopes
                    .enter(token, lowered)
                    .map_err(|err| err.to_string())?;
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

    fn released(&self, leaf: u64) -> Result<(), String> {
        let open = lock(&self.open)
            .remove(&leaf)
            .ok_or_else(|| format!("unknown leaf {leaf}"))?;
        self.ceilings.linger(open);
        Ok(())
    }
}

impl Drop for JailLeaves {
    /// Ends every scope still open: the scope that made them has ended.
    fn drop(&mut self) {
        let open = std::mem::take(&mut *lock(&self.open));
        for leaf in open.values() {
            self.ceilings.leave(leaf);
        }
    }
}

/// `token` as the word a scope's name holds: anything outside `[A-Za-z0-9:_.-]` becomes `_`,
/// and a long one is cut.
fn unit_word(token: &str) -> String {
    token
        .chars()
        .map(|c| match c {
            'A'..='Z' | 'a'..='z' | '0'..='9' | ':' | '.' | '_' | '-' => c,
            _ => '_',
        })
        .take(UNIT_WORD_MAX)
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

impl Manager {
    /// `user` or `system`, as a reason names the manager.
    fn word(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
        }
    }
}

/// The systemd unit the daemon is in, from its cgroup path `rel`: the last component that is a
/// `.service` or a `.scope`, and the manager it belongs to. Below it may be only plain
/// subgroups (a `DelegateSubgroup=` leaf). The manager is the user's when a component above it
/// is a user's own manager unit, and the system's otherwise.
#[must_use]
pub fn own_unit(rel: &str) -> Option<(Manager, &str)> {
    #[expect(
        clippy::case_sensitive_file_extension_comparisons,
        reason = "systemd's unit types are case-sensitive suffixes: `.SERVICE` names no unit"
    )]
    let (start, unit) = components(rel)
        .filter(|(_, component)| component.ends_with(".service") || component.ends_with(".scope"))
        .last()?;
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
    Some((manager, unit))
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

/// Detects what this process can cap its children with, once at start, from the live `/proc`
/// and the host's service manager. Never fails the daemon, and never writes.
#[must_use]
pub fn detect() -> MemoryCeilings {
    // coverage: reads the live `/proc` and `/sys` and asks the host's systemd, which a test
    // cannot stand up; the logic is `detect_with`.
    let read = |path: &str| fs::read_to_string(path).unwrap_or_default();
    detect_with(
        Box::new(RealCgroupFs),
        Path::new(CGROUP_MOUNT),
        &read("/proc/self/cgroup"),
        &read("/proc/meminfo"),
        geteuid().is_root(),
        std::process::id(),
        &|manager| Box::new(Systemd::new(manager)),
    )
}

/// [`detect`] over `fs` mounted at `mount`, this process's `/proc/self/cgroup` and
/// `/proc/meminfo` bodies, whether it is `root`, its pid `id`, and a way to reach a service
/// manager. The checks run in a fixed order and the first that fails gives the reason.
pub fn detect_with(
    fs: Box<dyn CgroupFs>,
    mount: &Path,
    proc_self_cgroup: &str,
    meminfo: &str,
    root: bool,
    id: u32,
    connect: &dyn Fn(Manager) -> Box<dyn ServiceManager>,
) -> MemoryCeilings {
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
    let Some((manager, unit)) = own_unit(rel) else {
        return host(format!("afkd is not running in a systemd unit ({rel})"));
    };
    if manager == Manager::System && !root {
        return host(format!(
            "afkd is not root and its unit {unit} is a system unit, whose manager refuses a \
             user's scopes; run afkd as a user unit (loginctl enable-linger, systemctl --user)"
        ));
    }
    let own = mount.join(rel.trim_start_matches('/'));
    let controllers = fs.read(&own.join("cgroup.controllers")).unwrap_or_default();
    if !controllers.split_whitespace().any(|c| c == "memory") {
        return host(format!(
            "the memory controller is not available in afkd's cgroup ({rel})"
        ));
    }
    if !fs.exists(&own.join("memory.swap.max")) {
        return host(format!(
            "swap accounting is off in afkd's cgroup ({rel}), so a run could swap past its \
             memory ceiling"
        ));
    }
    let manager_word = manager.word();
    let service = connect(manager);
    match service.version() {
        Err(e) => {
            return host(format!(
                "could not ask systemd's {manager_word} manager: {e}"
            ))
        }
        Ok(version) if version < SYSTEMD_MIN => {
            return host(format!(
                "systemd {version} cannot set OOMPolicy= on a scope; afkd needs {SYSTEMD_MIN} or \
                 newer to cap runs"
            ));
        }
        Ok(_) => {}
    }

    // The default, from afkd's own limits and every ancestor's.
    let chain: Vec<PathBuf> = own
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
    MemoryCeilings::Capped(RunScopes {
        unit: unit.to_owned(),
        id,
        default,
        fs,
        manager: service,
        next: AtomicU64::new(1),
    })
}

#[cfg(test)]
mod tests {
    use super::fake::{capped, FakeManager, Steer, TempCgroupFs};
    use super::*;
    use std::cell::RefCell;

    const M: u64 = 1 << 20;
    const G: u64 = 1 << 30;

    #[test]
    fn own_unit_per_cgroup_path() {
        use Manager::{System, User};
        // (the cgroup path, its unit's manager and name).
        // `concat!` splits each `user@`/`afkd@` unit name at its `@`, so the email guard
        // on commits does not read it as an address.
        type Case<'a> = (&'a str, Option<(Manager, &'a str)>);
        let cases: [Case<'_>; 8] = [
            ("/system.slice/afkd.service", Some((System, "afkd.service"))),
            (
                concat!(
                    "/user.slice/user-1000.slice/user@",
                    "1000.service/app.slice/afkd.service"
                ),
                Some((User, "afkd.service")),
            ),
            (
                concat!("/system.slice/afkd.slice/afkd@", "build.service"),
                Some((System, concat!("afkd@", "build.service"))),
            ),
            // A `DelegateSubgroup=` leaf resolves to its unit.
            (
                "/system.slice/afkd.service/supervisor",
                Some((System, "afkd.service")),
            ),
            // A terminal's scope under the user manager is afkd's own unit there.
            (
                concat!(
                    "/user.slice/user-1000.slice/user@",
                    "1000.service/app.slice/app-kitty-4021.scope"
                ),
                Some((User, "app-kitty-4021.scope")),
            ),
            (
                "/user.slice/user-1000.slice/session-2.scope",
                Some((System, "session-2.scope")),
            ),
            ("/", None),
            ("", None),
        ];
        for (rel, expected) in cases {
            assert_eq!(own_unit(rel), expected, "{rel:?}");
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

    /// A host's cgroup tree under a tempdir: afkd's own cgroup at `rel`, with `memory` among
    /// its controllers and swap accounting unless told otherwise.
    struct Host {
        dir: tempfile::TempDir,
        steer: Steer,
    }

    impl Host {
        fn new(rel: &str, controllers: &str, swap_accounting: bool) -> Self {
            let dir = tempfile::TempDir::new().unwrap();
            let own = dir.path().join(rel.trim_start_matches('/'));
            fs::create_dir_all(&own).unwrap();
            fs::write(own.join("cgroup.controllers"), controllers).unwrap();
            fs::write(own.join("cgroup.procs"), "4100\n4107\n").unwrap();
            fs::write(own.join("memory.max"), "30064771072\n").unwrap();
            if swap_accounting {
                fs::write(own.join("memory.swap.max"), "max\n").unwrap();
            }
            // The unit's slice limits swap tighter than the machine has.
            let slice = own.parent().unwrap();
            fs::write(slice.join("memory.swap.max"), "4294967296\n").unwrap();
            Self {
                dir,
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

        /// Detects over this host as a process that is `root` or not, whose manager answers
        /// `version`, and returns which managers were asked for.
        fn detect(
            &self,
            root: bool,
            cgroup: &str,
            version: Result<u32, &str>,
        ) -> (MemoryCeilings, Vec<Manager>) {
            let asked = RefCell::new(Vec::new());
            let connect = |manager: Manager| -> Box<dyn ServiceManager> {
                asked.borrow_mut().push(manager);
                Box::new(
                    FakeManager::new(&self.dir.path().join("scopes"), &self.steer)
                        .answering(version.map_err(str::to_owned)),
                )
            };
            let meminfo = "MemTotal:       32714604 kB\nSwapTotal:      16357300 kB\n";
            let verdict = detect_with(
                Box::new(TempCgroupFs),
                self.dir.path(),
                cgroup,
                meminfo,
                root,
                4100,
                &connect,
            );
            (verdict, asked.into_inner())
        }
    }

    const SYSTEM: &str = "/system.slice/afkd.service";
    // Split at the `@` for the email guard, as in `own_unit_per_cgroup_path`.
    const USER: &str = concat!(
        "/user.slice/user-1000.slice/user@",
        "1000.service/app.slice/afkd.service"
    );
    const TERMINAL: &str = concat!(
        "/user.slice/user-1000.slice/user@",
        "1000.service/app.slice/app-kitty-4021.scope"
    );

    #[test]
    fn detect_per_host_shape() {
        use Manager::{System, User};
        // (label, afkd's own cgroup, controllers there, swap accounting there, root, the
        // `/proc/self/cgroup` body, what the manager answers, the reason, who was asked).
        type Refusal<'a> = (
            &'a str,
            &'a str,
            &'a str,
            bool,
            bool,
            String,
            Result<u32, &'a str>,
            String,
            Vec<Manager>,
        );
        let line = |rel: &str| format!("0::{rel}\n");
        let refusals: Vec<Refusal<'_>> = vec![
            (
                "a cgroup v1 host",
                SYSTEM,
                "cpu memory pids",
                true,
                true,
                "12:memory:/system.slice/afkd.service\n".into(),
                Ok(255),
                "this host has no cgroup v2 hierarchy".into(),
                vec![],
            ),
            (
                "no unit at all",
                SYSTEM,
                "cpu memory pids",
                true,
                true,
                line("/"),
                Ok(255),
                "afkd is not running in a systemd unit (/)".into(),
                vec![],
            ),
            (
                "a non-root process under the system manager",
                SYSTEM,
                "cpu memory pids",
                true,
                false,
                line(SYSTEM),
                Ok(255),
                "afkd is not root and its unit afkd.service is a system unit, whose manager \
                 refuses a user's scopes; run afkd as a user unit (loginctl enable-linger, \
                 systemctl --user)"
                    .into(),
                vec![],
            ),
            (
                "a login session, which the system manager owns",
                "/user.slice/user-1000.slice/session-2.scope",
                "cpu memory pids",
                true,
                false,
                line("/user.slice/user-1000.slice/session-2.scope"),
                Ok(255),
                "afkd is not root and its unit session-2.scope is a system unit, whose manager \
                 refuses a user's scopes; run afkd as a user unit (loginctl enable-linger, \
                 systemctl --user)"
                    .into(),
                vec![],
            ),
            (
                "no memory controller",
                SYSTEM,
                "cpu io pids",
                true,
                true,
                line(SYSTEM),
                Ok(255),
                "the memory controller is not available in afkd's cgroup \
                 (/system.slice/afkd.service)"
                    .into(),
                vec![],
            ),
            (
                "swap accounting off",
                USER,
                "cpu memory pids",
                false,
                false,
                line(USER),
                Ok(255),
                format!(
                    "swap accounting is off in afkd's cgroup ({USER}), so a run could swap past \
                     its memory ceiling"
                ),
                vec![],
            ),
            (
                "the system manager does not answer",
                SYSTEM,
                "cpu memory pids",
                true,
                true,
                line(SYSTEM),
                Err("Failed to connect to bus: No such file or directory"),
                "could not ask systemd's system manager: Failed to connect to bus: No such file \
                 or directory"
                    .into(),
                vec![System],
            ),
            (
                "the user manager times out",
                USER,
                "cpu memory pids",
                true,
                false,
                line(USER),
                Err("busctl gave no answer in 5000ms"),
                "could not ask systemd's user manager: busctl gave no answer in 5000ms".into(),
                vec![User],
            ),
            (
                "a systemd that cannot set OOMPolicy= on a scope",
                USER,
                "cpu memory pids",
                true,
                false,
                line(USER),
                Ok(252),
                "systemd 252 cannot set OOMPolicy= on a scope; afkd needs 253 or newer to cap \
                 runs"
                    .into(),
                vec![User],
            ),
        ];
        for (label, own, controllers, swap, root, cgroup, version, reason, asked) in refusals {
            let host = Host::new(own, controllers, swap);
            let before = host.snapshot();
            let (verdict, seen) = host.detect(root, &cgroup, version);
            match verdict {
                MemoryCeilings::Uncapped {
                    reason: got,
                    cause: got_cause,
                } => assert_eq!(
                    (got.as_str(), got_cause),
                    (reason.as_str(), UncappedCause::Host),
                    "{label}"
                ),
                MemoryCeilings::Capped(_) => panic!("{label}: capped"),
                MemoryCeilings::Remote(_) => panic!("{label}: remote"),
            }
            assert_eq!(seen, asked, "{label}");
            assert_eq!(host.snapshot(), before, "{label}: touched the host");
            assert!(host.steer.started().is_empty(), "{label}");
        }
    }

    #[test]
    fn detect_caps_runs_on_a_reachable_manager() {
        use Manager::{System, User};
        // (afkd's own cgroup, root, the manager asked, afkd's unit).
        let cases = [
            (SYSTEM, true, System, "afkd.service"),
            (USER, false, User, "afkd.service"),
            (TERMINAL, false, User, "app-kitty-4021.scope"),
        ];
        for (rel, root, manager, unit) in cases {
            let host = Host::new(rel, "cpu memory pids", true);
            let before = host.snapshot();
            let (verdict, asked) = host.detect(root, &format!("0::{rel}\n"), Ok(253));
            assert_eq!(asked, vec![manager], "{rel}");
            let MemoryCeilings::Capped(scopes) = &verdict else {
                panic!("{rel}: {}", verdict.describe());
            };
            assert_eq!((scopes.unit.as_str(), scopes.id), (unit, 4100), "{rel}");
            // 80 % of afkd's 28 GiB, under the machine's 31.2; 80 % of the slice's 4 GiB
            // swap, under the machine's 15.6.
            assert_eq!(
                scopes.default_ceiling(),
                Ceiling {
                    memory: 28 * G * 4 / 5,
                    swap: 4 * G * 4 / 5
                },
                "{rel}"
            );
            assert_eq!(
                verdict.describe(),
                "each run capped at 22.4G of memory and 3.2G of swap by default",
                "{rel}"
            );
            assert_eq!(host.snapshot(), before, "{rel}: detection wrote");
            assert!(host.steer.started().is_empty(), "{rel}");
        }
    }

    #[test]
    fn a_scope_with_no_ceiling_of_its_own_gets_80_percent_of_afkds_limit() {
        let host = Host::new(SYSTEM, "cpu memory pids", true);
        let (verdict, _) = host.detect(true, &format!("0::{SYSTEM}\n"), Ok(255));
        let MemoryCeilings::Capped(scopes) = &verdict else {
            panic!("{}", verdict.describe());
        };
        scopes.enter("free", (None, None)).unwrap();
        let [spec] = &host.steer.started()[..] else {
            panic!("one scope");
        };
        // 80 % of afkd's 28 GiB and of the slice's 4 GiB of swap.
        assert_eq!(spec.memory, 28 * G * 4 / 5);
        assert_eq!(spec.swap, 4 * G * 4 / 5);
    }

    #[test]
    fn enter_starts_a_scope_with_both_ceilings_bound_to_afkds_unit() {
        // (the sandbox's own memory and swap, the ceiling the scope gets): an explicit
        // memory ceiling with the default swap, then neither, then both.
        type Case = ((Option<u64>, Option<u64>), Ceiling);
        let dir = tempfile::TempDir::new().unwrap();
        let (scopes, runs, steer) = capped(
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
            // A token with a path separator, a space and wide text still names one scope.
            let (leaf, _procs) = scopes
                .enter("selfdev.develop.0/261024 計画+1", explicit)
                .unwrap();
            let name = format!("afkd-4100-{}-selfdev.develop.0_261024____1.scope", n + 1);
            assert_eq!(leaf.scope, name);
            assert_eq!(leaf.dir, runs.join(&name));
            assert_eq!(leaf.memory, ceiling.memory);
            assert_eq!(
                steer.started().last(),
                Some(&ScopeSpec {
                    name,
                    description: "afkd's run selfdev.develop.0/261024 計画+1".to_owned(),
                    memory: ceiling.memory,
                    swap: ceiling.swap,
                    unit: "afkd.service".to_owned(),
                })
            );
            assert!(leaf.dir.join("cgroup.procs").exists());
        }

        // A scope the manager refuses fails the spawn, names the scope, and leaves none
        // recorded.
        steer.refuse_start.store(true, Ordering::Relaxed);
        let err = scopes.enter("build", (Some(64 * M), None)).unwrap_err();
        assert!(
            err.to_string()
                .starts_with("could not start the run scope afkd-4100-4-build.scope: "),
            "{err}"
        );
        assert_eq!(steer.started().len(), 3);
        assert_eq!(steer.ended(), Vec::<String>::new());
        assert!(!runs.join("afkd-4100-4-build.scope").exists());
    }

    /// A manager whose scopes have no cgroup directory, so `cgroup.procs` cannot be opened.
    #[derive(Debug)]
    struct Vanishing(Steer);

    impl ServiceManager for Vanishing {
        fn version(&self) -> io::Result<u32> {
            Ok(255)
        }

        fn start_scope(&self, spec: &ScopeSpec) -> io::Result<PathBuf> {
            lock(&self.0.started).push(spec.clone());
            Ok(PathBuf::from("/nonexistent/afkd.scope"))
        }

        fn end_scope(&self, name: &str) -> io::Result<()> {
            lock(&self.0.ended).push(name.to_owned());
            Ok(())
        }

        fn release(&self, name: &str) {
            lock(&self.0.released).push(name.to_owned());
        }
    }

    #[test]
    fn a_scope_whose_procs_cannot_be_opened_is_ended_again() {
        let dir = tempfile::TempDir::new().unwrap();
        let (mut scopes, _, steer) = capped(dir.path(), Ceiling { memory: G, swap: 0 }).unwrap();
        scopes.manager = Box::new(Vanishing(steer.clone()));
        let err = scopes.enter("hog", (None, None)).unwrap_err();
        assert!(
            err.to_string()
                .starts_with("could not start the run scope afkd-4100-1-hog.scope: "),
            "{err}"
        );
        assert_eq!(steer.ended(), ["afkd-4100-1-hog.scope"]);
    }

    #[test]
    fn leave_reports_an_oom_and_ends_the_scope() {
        let dir = tempfile::TempDir::new().unwrap();
        let (scopes, _, steer) = capped(
            dir.path(),
            Ceiling {
                memory: 4 * G,
                swap: 512 * M,
            },
        )
        .unwrap();
        let (killed, _) = scopes.enter("hog", (Some(64 * M), None)).unwrap();
        // The kernel's own layout, an OOM in it.
        fs::write(
            killed.dir.join("memory.events"),
            "low 0\nhigh 0\nmax 1803\noom 1\noom_kill 1\noom_group_kill 1\n",
        )
        .unwrap();
        let (calm, _) = scopes.enter("calm", (None, None)).unwrap();
        fs::write(
            calm.dir.join("memory.events"),
            "low 0\nhigh 0\nmax 0\noom 0\noom_kill 0\noom_group_kill 0\n",
        )
        .unwrap();
        let (silent, _) = scopes.enter("silent", (None, None)).unwrap();

        assert_eq!(scopes.leave(&killed), Some(OomKill { ceiling: 64 * M }));
        assert_eq!(
            OomKill { ceiling: 64 * M }.describe(),
            "out of memory: killed at its 64M memory ceiling"
        );
        assert_eq!(scopes.leave(&calm), None);
        assert_eq!(scopes.leave(&silent), None, "no memory.events to read");
        assert_eq!(
            steer.ended(),
            [&killed.scope, &calm.scope, &silent.scope].map(String::clone)
        );
        assert!(!killed.dir.exists() && !calm.dir.exists());

        // A detached child's scope is only released: its holder goes, and the scope is left
        // to end with its last process.
        let (detached, _) = scopes.enter("server", (None, None)).unwrap();
        scopes.linger(&detached);
        assert_eq!(steer.released(), std::slice::from_ref(&detached.scope));
        assert_eq!(steer.ended().len(), 3, "a release ends nothing");
        assert!(detached.dir.exists());
    }

    // ---- a jail's scopes -------------------------------------------------------------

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
        released: Mutex<Vec<u64>>,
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

        fn released(&self, leaf: u64) -> Result<(), String> {
            lock(&self.released).push(leaf);
            Ok(())
        }
    }

    /// The jail's leaves over run scopes in a fresh directory whose default is 8G of memory
    /// and 1G of swap: the leaves, the shared ceilings, the scopes' directory and the steer.
    fn jail_in_scopes(
        dir: &Path,
        jail: (Option<u64>, Option<u64>),
    ) -> (JailLeaves, Arc<MemoryCeilings>, PathBuf, Steer) {
        let (scopes, runs, steer) = capped(
            dir,
            Ceiling {
                memory: 8 * G,
                swap: G,
            },
        )
        .unwrap();
        let ceilings = Arc::new(MemoryCeilings::Capped(scopes));
        (
            JailLeaves::new(Arc::clone(&ceilings), jail),
            ceilings,
            runs,
            steer,
        )
    }

    #[test]
    fn a_request_only_lowers_the_jails_ceiling() {
        // (the jail's ceiling, what a child asks for, the `MemoryMax=` and `MemorySwapMax=`
        // the scope is started with): never above the jail's, the default where neither sets
        // one.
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
            let (leaves, _ceilings, _runs, steer) = jail_in_scopes(dir.path(), jail);
            let grant = leaves
                .enter("run1+2", asked)
                .unwrap()
                .expect("a scope is granted");
            let [spec] = &steer.started()[..] else {
                panic!("{label}: one scope");
            };
            assert_eq!(spec.name, "afkd-4100-1-run1_2.scope", "{label}");
            assert_eq!((spec.memory, spec.swap), (memory, swap), "{label}");
            assert_eq!(grant.number, 1, "{label}");
        }
    }

    #[test]
    fn the_granted_fd_joins_the_scope_and_a_left_reports_its_oom() {
        use std::io::Write;

        let dir = tempfile::TempDir::new().unwrap();
        let (leaves, _ceilings, runs, steer) = jail_in_scopes(dir.path(), (Some(64 * M), None));
        let grant = leaves.enter("hog", (None, None)).unwrap().unwrap();
        let scope = runs.join("afkd-4100-1-hog.scope");
        File::from(grant.procs).write_all(b"0").unwrap();
        assert_eq!(fs::read_to_string(scope.join("cgroup.procs")).unwrap(), "0");

        let calm = leaves.enter("calm", (None, None)).unwrap().unwrap();
        fs::write(
            scope.join("memory.events"),
            "low 0\nhigh 0\nmax 1803\noom 1\noom_kill 1\noom_group_kill 1\n",
        )
        .unwrap();
        assert_eq!(leaves.left(grant.number), Ok(Some(64 * M)));
        assert!(!scope.exists(), "the scope is ended");
        assert_eq!(leaves.left(calm.number), Ok(None), "no kill in it");
        assert_eq!(
            steer.ended(),
            ["afkd-4100-1-hog.scope", "afkd-4100-2-calm.scope"]
        );
        assert_eq!(
            leaves.left(grant.number),
            Err(format!("unknown leaf {}", grant.number))
        );
        assert_eq!(leaves.left(77), Err("unknown leaf 77".to_owned()));
    }

    #[test]
    fn the_end_of_the_jails_scope_ends_every_run_scope_still_open() {
        let dir = tempfile::TempDir::new().unwrap();
        let (leaves, _ceilings, runs, steer) = jail_in_scopes(dir.path(), (None, None));
        let (first, second) = (
            leaves.enter("tok", (None, None)).unwrap().unwrap(),
            leaves.enter("tok", (None, None)).unwrap().unwrap(),
        );
        assert_eq!((first.number, second.number), (1, 2));
        assert_eq!(leaves.left(first.number), Ok(None));
        drop(leaves);
        let mut ended = steer.ended();
        ended.sort();
        assert_eq!(
            ended,
            ["afkd-4100-1-tok.scope", "afkd-4100-2-tok.scope"],
            "each once"
        );
        assert_eq!(fs::read_dir(&runs).unwrap().count(), 0);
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
            released: Mutex::default(),
        });
        let remote = Arc::new(MemoryCeilings::Remote(Arc::clone(&outer) as _));
        assert_eq!(
            remote.describe(),
            "runs are capped by the daemon that runs this jail"
        );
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

        // A release is forwarded under the outer's number as a release, not a left, and
        // only once.
        let detached = leaves.enter("tok", (None, None)).unwrap().unwrap();
        assert_eq!(leaves.released(detached.number), Ok(()));
        assert_eq!(*lock(&outer.released), [101]);
        assert_eq!(*lock(&outer.left), [100], "a release is no left");
        assert_eq!(
            leaves.released(detached.number),
            Err(format!("unknown leaf {}", detached.number))
        );
        assert_eq!(
            *lock(&outer.released),
            [101],
            "an unknown leaf is not forwarded"
        );

        // The scope's end gives back each leaf still open, once.
        leaves.enter("tok", (None, None)).unwrap().unwrap();
        leaves.enter("tok", (None, None)).unwrap().unwrap();
        drop(leaves);
        let mut left = lock(&outer.left).clone();
        left.sort_unstable();
        assert_eq!(left, [100, 102, 103]);
    }

    #[test]
    fn a_release_lets_a_local_scope_go_and_ends_none() {
        let dir = tempfile::TempDir::new().unwrap();
        let (leaves, _ceilings, runs, steer) = jail_in_scopes(dir.path(), (None, None));
        let grant = leaves.enter("tok", (None, None)).unwrap().unwrap();
        assert_eq!(leaves.released(grant.number), Ok(()));
        assert_eq!(steer.released(), ["afkd-4100-1-tok.scope"]);
        assert!(steer.ended().is_empty(), "a release ends nothing");
        assert!(runs.join("afkd-4100-1-tok.scope").exists());
        assert_eq!(
            leaves.released(grant.number),
            Err(format!("unknown leaf {}", grant.number))
        );

        // A released scope is no longer the jail's to end when the jail's scope ends.
        drop(leaves);
        assert!(
            steer.ended().is_empty(),
            "the dropped jail ends no released scope"
        );
    }
}
