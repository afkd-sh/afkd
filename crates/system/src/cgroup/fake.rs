use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;

use super::{lock, Ceiling, CgroupFs, RunScopes, ScopeSpec, ServiceManager};

/// What a test reads back from, and steers, a [`FakeManager`].
#[derive(Debug, Default, Clone)]
pub struct Steer {
    /// Every scope started, in order, as the manager was asked for it.
    pub started: Arc<Mutex<Vec<ScopeSpec>>>,
    /// The name of every scope ended, in order.
    pub ended: Arc<Mutex<Vec<String>>>,
    /// The name of every scope released, in order.
    pub released: Arc<Mutex<Vec<String>>>,
    /// Whether the manager refuses to start a scope.
    pub refuse_start: Arc<AtomicBool>,
}

impl Steer {
    /// Every scope started so far.
    #[must_use]
    pub fn started(&self) -> Vec<ScopeSpec> {
        lock(&self.started).clone()
    }

    /// The name of every scope ended so far.
    #[must_use]
    pub fn ended(&self) -> Vec<String> {
        lock(&self.ended).clone()
    }

    /// The name of every scope released so far.
    #[must_use]
    pub fn released(&self) -> Vec<String> {
        lock(&self.released).clone()
    }
}

/// The fake filesystem: plain files under a directory, where a child's own `memory.events`
/// write stands in for the kernel's OOM.
#[derive(Debug)]
pub struct TempCgroupFs;

impl CgroupFs for TempCgroupFs {
    fn read(&self, path: &Path) -> io::Result<String> {
        fs::read_to_string(path)
    }

    fn open_procs(&self, path: &Path) -> io::Result<File> {
        OpenOptions::new().append(true).open(path)
    }

    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }
}

/// A [`ServiceManager`] that makes a scope as the directory `<dir>/<name>/` holding an empty
/// `cgroup.procs`, and records every call in its [`Steer`].
#[derive(Debug)]
pub struct FakeManager {
    /// Where the scopes' directories go.
    dir: PathBuf,
    /// What the test reads back and steers.
    steer: Steer,
    /// What the manager answers to its version: a number, or why it does not.
    version: Result<u32, String>,
}

impl FakeManager {
    /// A manager that makes its scopes under `dir` and answers systemd 255.
    #[must_use]
    pub fn new(dir: &Path, steer: &Steer) -> Self {
        Self {
            dir: dir.to_path_buf(),
            steer: steer.clone(),
            version: Ok(255),
        }
    }

    /// The same manager answering `version` instead.
    #[must_use]
    pub fn answering(mut self, version: Result<u32, String>) -> Self {
        self.version = version;
        self
    }
}

impl ServiceManager for FakeManager {
    fn version(&self) -> io::Result<u32> {
        self.version.clone().map_err(io::Error::other)
    }

    fn start_scope(&self, spec: &ScopeSpec) -> io::Result<PathBuf> {
        if self.steer.refuse_start.load(Ordering::Relaxed) {
            return Err(io::Error::other("the manager refused the scope"));
        }
        let dir = self.dir.join(&spec.name);
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("cgroup.procs"), "")?;
        lock(&self.steer.started).push(spec.clone());
        Ok(dir)
    }

    /// Ends the scope as systemd would: its processes are killed and its directory goes. The
    /// processes are those its `cgroup.procs` lists by pid, standing in for the kernel's
    /// record; the `0` a child writes to join names none.
    fn end_scope(&self, name: &str) -> io::Result<()> {
        lock(&self.steer.ended).push(name.to_owned());
        let dir = self.dir.join(name);
        let listed = fs::read_to_string(dir.join("cgroup.procs")).unwrap_or_default();
        for pid in listed.lines().filter_map(|line| line.parse::<i32>().ok()) {
            // Never 0 or below, which would signal a whole group, nor init.
            if pid > 1 {
                let _ = kill(Pid::from_raw(pid), Signal::SIGKILL);
            }
        }
        fs::remove_dir_all(dir)
    }

    fn release(&self, name: &str) {
        lock(&self.steer.released).push(name.to_owned());
    }
}

/// Run scopes of the daemon `afkd.service`, pid `4100`, whose default ceiling is `default`,
/// made by a [`FakeManager`] as directories under `dir`: the scopes, that directory and the
/// steer.
///
/// # Errors
///
/// Returns the [`io::Error`] of a directory that cannot be made.
pub fn capped(dir: &Path, default: Ceiling) -> io::Result<(RunScopes, PathBuf, Steer)> {
    fs::create_dir_all(dir)?;
    let steer = Steer::default();
    let scopes = RunScopes {
        unit: "afkd.service".to_owned(),
        id: 4100,
        default,
        fs: Box::new(TempCgroupFs),
        manager: Box::new(FakeManager::new(dir, &steer)),
        next: AtomicU64::new(1),
    };
    Ok((scopes, dir.to_path_buf(), steer))
}
