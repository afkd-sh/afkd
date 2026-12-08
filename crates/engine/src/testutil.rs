//! Deterministic test doubles for the concept seams, shared by the module tests
//! **and — behind the `testutil` feature — by every crate downstream of a seam
//! defined here**.
//!
//! None of these touch the real world: the filesystem is an in-memory map, the
//! command runner replays scripted statuses, the clock returns scripted
//! outcomes (or blocks on a stop token), and the signal source replays a fixed
//! number of interrupts. This is what lets the interpreter, triggers, and
//! supervisor be tested with zero processes, files, or sleeps.
//!
//! ## Reaching these from another crate
//!
//! `engine::testutil` compiles under `cfg(test)` (for the engine's own tests) *or*
//! under `feature = "testutil"`. A downstream crate opts in from its dev-dependencies:
//!
//! ```toml
//! [dev-dependencies]
//! afkd-engine = { workspace = true, features = ["testutil"] }
//! ```
//!
//! The feature is never a default, so no release artifact compiles this module.
//!
//! ## Override only what you exercise
//!
//! Each of the four seam doubles — [`ScriptRunner`] ([`StepsRunner`]),
//! [`RecordingSink`] ([`LogSink`]), [`FakeClock`] ([`Clock`]) and
//! [`RecordingReporter`] ([`Reporter`]) — implements the **whole** trait once, so a
//! test that cares about a single event reads it back through an accessor
//! ([`RecordingReporter::saw`], [`RecordingSink::texts`], [`ScriptRunner::seen`]…)
//! rather than restating twenty empty method bodies. Anything a double records but a
//! test does not read is inert; anything that would *perturb* an exact-match vector
//! is off by default and opted into by name (see [`RecordingReporter`]).
//!
//! A double that would have to grow a special case to fit one call site stays local
//! to that site instead, with a comment naming what is special about it.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::clock::{Clock, WaitOutcome};
use crate::command::{CommandOutcome, CommandRunner, CommandStatus, ShellOutcome, ShellRequest};
use crate::context::RunContext;
use crate::daemoncall::{DaemonReply, DaemonRequest, DaemonTarget};
use crate::filesystem::{DirEntry, EntryKind, FileLock, FileStat, FileSystem, TransferError};
use crate::fswatch::{FsWatch, PathEvent, WatchOutcome};
use crate::host::Host;
use crate::http::{HttpClient, HttpError, HttpRequest, HttpResponse};
use crate::interrupt::{Interrupt, SignalSource};
use crate::log::{LogSink, LogStream};
use crate::payload::Item;
use crate::process::ProcessGroups;
use crate::random::Random;
use crate::report::{ReportHandle, Reporter};
use crate::sandbox::SandboxStack;
use crate::signal::Signal;
use crate::step::{Body, RunFacts, StepsRunner};
use crate::sync::{lock, StopToken};
use crate::tools::{ToolConnection, ToolHost, ToolListener, ToolMount};
use crate::wallclock::{CivilMinute, CivilTime, UnixClock, UnixTime, WallClock, Weekday};
use crate::webhooksource::{DeliveryOutcome, WebhookRequest, WebhookSource};
use crate::worker::{RunOutcome, Worker, WorkerError, WorkerTask};
use crate::worktree::{Worktree, WorktreeError, Worktrees};
use afkd_lang::ast::DefKind;
use afkd_lang::ir;
use afkd_lang::{Agent, SettingsTree, Value};
use std::time::Duration as Dur;

/// The backstop every barrier below blocks under. It is **not** a timing assumption:
/// a passing run never reaches it, because the condvar returns the instant the other
/// thread arrives. It exists so a regression that removes the arrival fails loudly
/// instead of wedging the suite — the same role [`wait_for`]'s deadline plays in the
/// supervisor tests.
///
/// [`wait_for`]: crate::supervisor
const BARRIER_DEADLINE: Duration = Duration::from_secs(5);

/// Blocks on `woken` until `arrived` reports true, panicking with `what` if the
/// [`BARRIER_DEADLINE`] passes first. Shared by both barrier primitives.
fn block_until<T>(
    guard: MutexGuard<'_, T>,
    woken: &Condvar,
    arrived: impl Fn(&T) -> bool,
    what: impl Fn(&T) -> String,
) {
    let expiry = Instant::now() + BARRIER_DEADLINE;
    let mut guard = guard;
    while !arrived(&guard) {
        let left = expiry.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "barrier timed out: {}", what(&guard));
        guard = woken
            .wait_timeout(guard, left)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
}

/// A one-way latch a double flips as it enters a blocking arm, so the owning test
/// can **block until** the other thread has provably got there — the positive
/// handshake that replaces "sleep a bit and hope".
///
/// Cloning shares the latch, so a double keeps one half and hands the test the other.
#[derive(Debug, Clone, Default)]
pub struct Handshake(Arc<(Mutex<bool>, Condvar)>);

impl Handshake {
    /// An un-flipped latch.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Flips the latch and wakes every waiter — called by the double on the way in.
    fn signal(&self) {
        let (flag, woken) = &*self.0;
        *lock(flag) = true;
        woken.notify_all();
    }

    /// Blocks until the latch is flipped (returning at once if it already is).
    pub fn wait(&self) {
        let (flag, woken) = &*self.0;
        block_until(
            lock(flag),
            woken,
            |set| *set,
            |_| "the double never entered its blocking arm".to_owned(),
        );
    }
}

/// An in-memory [`FileSystem`]: existence, contents, and recorded mutations.
///
/// Interior mutability is behind a `Mutex` (not a `RefCell`) so the mock is
/// `Sync` — an `in_parallel` branch borrows the interpreter's seams across scoped
/// threads (ADR-0009 §4), so every seam (real or fake) must be `Sync`.
#[derive(Debug, Default)]
pub struct MockFs {
    present: Mutex<HashSet<PathBuf>>,
    /// The subset of `present` paths that are directories (ADR-0033 §6): tracked
    /// so `is_dir`, strict `create_dir`/`remove_dir`, and `remove_dir_all` model
    /// `std::fs` semantics in-memory.
    dirs: Mutex<HashSet<PathBuf>>,
    contents: Mutex<HashMap<PathBuf, String>>,
    deleted: Mutex<Vec<PathBuf>>,
    /// The `(src, dst)` pairs passed to [`FileSystem::link_skill`], in order — so a
    /// skill-prep test can assert what was linked where (ADR-0017 §6).
    linked: Mutex<Vec<(PathBuf, PathBuf)>>,
    /// When set, every [`FileSystem::link_skill`] records the attempt but returns an
    /// error — to drive the non-fatal link-failure path (ADR-0017 §6).
    fail_links: bool,
    /// The subset of `present` paths that are symbolic links, each to its target as written.
    links: Mutex<BTreeMap<PathBuf, PathBuf>>,
    /// Each path's modified time in Unix seconds, `0` for one not set.
    modified: Mutex<HashMap<PathBuf, i64>>,
    /// Each path's changed (ctime) time in Unix seconds, `0` for one not set.
    changed: Mutex<HashMap<PathBuf, i64>>,
    /// The directories [`FileSystem::read_dir`] is refused on.
    forbidden: Mutex<HashSet<PathBuf>>,
    /// The paths a [`FileLock`] holds now, shared with each lock so it gives its path back
    /// when it drops.
    held: Arc<Mutex<HashSet<PathBuf>>>,
    /// The paths [`FileSystem::try_lock`] was asked for, in order.
    lock_calls: Mutex<Vec<PathBuf>>,
    /// The paths someone else holds the lock on for the next tries, each with how many.
    contended: Mutex<HashMap<PathBuf, usize>>,
}

impl MockFs {
    /// An empty filesystem.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A filesystem whose [`FileSystem::link_skill`] always fails (records the
    /// attempt, returns an error) — for the non-fatal link-failure path.
    #[must_use]
    pub fn failing_links(mut self) -> Self {
        self.fail_links = true;
        self
    }

    /// Makes `path` exist with `contents` (readable and present).
    pub fn put(&self, path: impl Into<PathBuf>, contents: impl Into<String>) {
        let path = path.into();
        lock(&self.present).insert(path.clone());
        lock(&self.contents).insert(path, contents.into());
    }

    /// Makes `path` exist with no readable contents.
    pub fn touch(&self, path: impl Into<PathBuf>) {
        lock(&self.present).insert(path.into());
    }

    /// Makes `path` exist as a directory (ADR-0033 §6) — the dir-seeding companion
    /// to [`Self::touch`].
    pub fn mkdir(&self, path: impl Into<PathBuf>) {
        let path = path.into();
        lock(&self.present).insert(path.clone());
        lock(&self.dirs).insert(path);
    }

    /// Paths passed to [`FileSystem::delete`], in order.
    pub fn deleted(&self) -> Vec<PathBuf> {
        lock(&self.deleted).clone()
    }

    /// The `(src, dst)` link-skill calls, in order (ADR-0017 §6).
    pub fn linked(&self) -> Vec<(PathBuf, PathBuf)> {
        lock(&self.linked).clone()
    }

    /// Makes `path` a symbolic link to `target`, as written.
    pub fn link(&self, path: impl Into<PathBuf>, target: impl Into<PathBuf>) {
        let path = path.into();
        lock(&self.present).insert(path.clone());
        lock(&self.links).insert(path, target.into());
    }

    /// The target of the link at `path`, `None` when it is no link.
    pub fn link_target(&self, path: &Path) -> Option<PathBuf> {
        lock(&self.links).get(path).cloned()
    }

    /// Sets `path`'s modified time to `secs` since the Unix epoch.
    pub fn set_modified(&self, path: impl Into<PathBuf>, secs: i64) {
        lock(&self.modified).insert(path.into(), secs);
    }

    /// Sets `path`'s changed (ctime) time to `secs` since the Unix epoch.
    pub fn set_changed(&self, path: impl Into<PathBuf>, secs: i64) {
        lock(&self.changed).insert(path.into(), secs);
    }

    /// Makes [`FileSystem::read_dir`] on the directory `path` fail as permission denied.
    pub fn forbid(&self, path: impl Into<PathBuf>) {
        lock(&self.forbidden).insert(path.into());
    }

    /// Takes the lock on `path` as another process would, held until the lock drops.
    pub fn hold_lock(&self, path: impl Into<PathBuf>) -> FileLock {
        let path = path.into();
        lock(&self.held).insert(path.clone());
        FileLock::new(MockLockGuard {
            held: Arc::clone(&self.held),
            path,
        })
    }

    /// Makes the next `tries` [`FileSystem::try_lock`] calls on `path` find it held, as
    /// another process's lock released after them would.
    pub fn contend(&self, path: impl Into<PathBuf>, tries: usize) {
        lock(&self.contended).insert(path.into(), tries);
    }

    /// The paths [`FileSystem::try_lock`] was asked for, in order.
    pub fn lock_calls(&self) -> Vec<PathBuf> {
        lock(&self.lock_calls).clone()
    }

    /// The error of a missing parent, when `path` has a parent that is not a known directory.
    fn parent_missing(&self, path: &Path) -> Option<io::Error> {
        let parent = path.parent()?;
        (!parent.as_os_str().is_empty() && !lock(&self.dirs).contains(parent))
            .then(|| io::Error::new(io::ErrorKind::NotFound, "no such directory"))
    }

    /// The present paths at or under `root`, each beside its place relative to `root`.
    fn tree(&self, root: &Path) -> Vec<(PathBuf, PathBuf)> {
        lock(&self.present)
            .iter()
            .filter_map(|p| Some((p.clone(), p.strip_prefix(root).ok()?.to_path_buf())))
            .collect()
    }

    /// Copies every present path at or under `from` to the same place under `to`.
    fn copy_tree(&self, from: &Path, to: &Path) {
        for (path, rel) in self.tree(from) {
            let dest = if rel.as_os_str().is_empty() {
                to.to_path_buf()
            } else {
                to.join(rel)
            };
            lock(&self.present).insert(dest.clone());
            if lock(&self.dirs).contains(&path) {
                lock(&self.dirs).insert(dest.clone());
            }
            // Each read is let go before the write, as one mutex cannot be locked twice.
            let target = lock(&self.links).get(&path).cloned();
            if let Some(target) = target {
                lock(&self.links).insert(dest.clone(), target);
            }
            let text = lock(&self.contents).get(&path).cloned();
            if let Some(text) = text {
                lock(&self.contents).insert(dest.clone(), text);
            }
            let secs = lock(&self.modified).get(&path).copied();
            if let Some(secs) = secs {
                lock(&self.modified).insert(dest, secs);
            }
        }
    }

    /// Removes every present path at or under `root`.
    fn remove_tree(&self, root: &Path) {
        for (path, _) in self.tree(root) {
            lock(&self.present).remove(&path);
            lock(&self.dirs).remove(&path);
            lock(&self.links).remove(&path);
            lock(&self.contents).remove(&path);
            lock(&self.modified).remove(&path);
            lock(&self.changed).remove(&path);
        }
    }

    /// Why `from` cannot go to `to` before anything is written, shared by copy and move: a
    /// missing source, a directory onto anything or into itself, a file onto a directory or
    /// onto itself, or a missing parent.
    fn transfer_refusal(&self, from: &Path, to: &Path, moving: bool) -> Option<TransferError> {
        if !lock(&self.present).contains(from) {
            let missing = io::Error::new(io::ErrorKind::NotFound, "no such file");
            return Some(TransferError::From(missing));
        }
        let from_dir = lock(&self.dirs).contains(from);
        let to_dir = lock(&self.dirs).contains(to);
        if from_dir && to.starts_with(from) {
            return Some(TransferError::IntoItself);
        }
        if from_dir && (lock(&self.present).contains(to)) {
            let exists = io::Error::new(io::ErrorKind::AlreadyExists, "already exists");
            return Some(TransferError::To(exists));
        }
        if to_dir {
            let dir = io::Error::new(io::ErrorKind::IsADirectory, "is a directory");
            return Some(TransferError::To(dir));
        }
        if from == to && !moving {
            return Some(TransferError::SameFile);
        }
        self.parent_missing(to).map(TransferError::To)
    }
}

/// A [`MockFs`] lock's guard, which gives its path back when it drops.
#[derive(Debug)]
struct MockLockGuard {
    held: Arc<Mutex<HashSet<PathBuf>>>,
    path: PathBuf,
}

impl Drop for MockLockGuard {
    fn drop(&mut self) {
        lock(&self.held).remove(&self.path);
    }
}

impl FileSystem for MockFs {
    fn exists(&self, path: &Path) -> bool {
        lock(&self.present).contains(path)
    }

    fn is_dir(&self, path: &Path) -> bool {
        lock(&self.dirs).contains(path)
    }

    fn is_file(&self, path: &Path) -> bool {
        // A regular file is a present path that is not a directory (`touch`/`put`
        // model files; `mkdir` models dirs).
        lock(&self.present).contains(path) && !lock(&self.dirs).contains(path)
    }

    fn delete(&self, path: &Path) -> io::Result<()> {
        lock(&self.deleted).push(path.to_path_buf());
        let was_present = lock(&self.present).remove(path);
        lock(&self.contents).remove(path);
        if was_present {
            Ok(())
        } else {
            Err(io::Error::new(io::ErrorKind::NotFound, "no such file"))
        }
    }

    fn remove_dir(&self, path: &Path) -> io::Result<()> {
        // Strict `rmdir`: absent ⇒ NotFound, a non-dir ⇒ error, a non-empty dir
        // (some present path is a strict descendant) ⇒ error, else remove.
        if !lock(&self.present).contains(path) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "no such directory"));
        }
        if !lock(&self.dirs).contains(path) {
            return Err(io::Error::other("not a directory"));
        }
        let non_empty = lock(&self.present)
            .iter()
            .any(|p| p != path && p.starts_with(path));
        if non_empty {
            return Err(io::Error::other("directory not empty"));
        }
        lock(&self.present).remove(path);
        lock(&self.dirs).remove(path);
        Ok(())
    }

    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        if !lock(&self.present).contains(path) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "no such directory"));
        }
        // Remove `path` and every present descendant of it.
        let doomed: Vec<PathBuf> = lock(&self.present)
            .iter()
            .filter(|p| p.starts_with(path))
            .cloned()
            .collect();
        for p in &doomed {
            lock(&self.present).remove(p);
            lock(&self.dirs).remove(p);
            lock(&self.contents).remove(p);
        }
        Ok(())
    }

    fn read(&self, path: &Path) -> io::Result<String> {
        lock(&self.contents)
            .get(path)
            .cloned()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such file"))
    }

    /// A [`Self::mkdir`]ed path is a directory, a [`Self::put`] one reads its contents, and a
    /// [`Self::touch`]ed one, present with no readable contents, is the mock's unreadable
    /// file: permission denied. An absent path is not found.
    fn open(&self, path: &Path) -> io::Result<Box<dyn io::Read>> {
        if lock(&self.dirs).contains(path) {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                "is a directory",
            ));
        }
        if let Some(text) = lock(&self.contents).get(path) {
            return Ok(Box::new(io::Cursor::new(text.clone().into_bytes())));
        }
        if lock(&self.present).contains(path) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "permission denied",
            ));
        }
        Err(io::Error::new(io::ErrorKind::NotFound, "no such file"))
    }

    fn write(&self, path: &Path, text: &str) -> io::Result<()> {
        // A directory is not replaced, and a parent that is not a known directory is
        // missing (as in `create_dir`), else the file holds `text`.
        if lock(&self.dirs).contains(path) {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                "is a directory",
            ));
        }
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() && !lock(&self.dirs).contains(parent) {
                return Err(io::Error::new(io::ErrorKind::NotFound, "no such directory"));
            }
        }
        self.put(path, text);
        Ok(())
    }

    fn create_dir(&self, path: &Path) -> io::Result<()> {
        // Strict `mkdir`: an existing path ⇒ AlreadyExists, a parent that is not a
        // known directory ⇒ NotFound, else create.
        if lock(&self.present).contains(path) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "already exists",
            ));
        }
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() && !lock(&self.dirs).contains(parent) {
                return Err(io::Error::new(io::ErrorKind::NotFound, "parent missing"));
            }
        }
        lock(&self.present).insert(path.to_path_buf());
        lock(&self.dirs).insert(path.to_path_buf());
        Ok(())
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        // `mkdir -p`: an existing **file** at the path is an error; an existing
        // directory is idempotent success. Records the path and all ancestors as
        // present directories.
        if lock(&self.present).contains(path) && !lock(&self.dirs).contains(path) {
            return Err(io::Error::other("not a directory"));
        }
        for ancestor in path.ancestors() {
            if ancestor.as_os_str().is_empty() {
                continue;
            }
            lock(&self.present).insert(ancestor.to_path_buf());
            lock(&self.dirs).insert(ancestor.to_path_buf());
        }
        Ok(())
    }

    fn link_skill(&self, src: &Path, dst: &Path) -> io::Result<()> {
        // Record every attempt (so a test can assert src→dst), then mirror the real
        // adapter's contract: never overwrite an existing leaf, and surface an error
        // when this mock is set to fail links.
        lock(&self.linked).push((src.to_path_buf(), dst.to_path_buf()));
        if self.fail_links {
            return Err(io::Error::other("mock link failure"));
        }
        // Never overwrite a leaf the project already placed (ADR-0017 §6): leave a
        // present dest untouched, exactly as the real copy adapter does.
        if !lock(&self.present).contains(dst) {
            lock(&self.present).insert(dst.to_path_buf());
        }
        Ok(())
    }

    /// The direct children of a [`Self::mkdir`]ed path, a link to one followed; a
    /// [`Self::forbid`]den one is permission denied.
    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        if let Some(target) = self.link_target(path) {
            let parent = path.parent().unwrap_or(Path::new(""));
            return self.read_dir(&parent.join(target));
        }
        if !lock(&self.present).contains(path) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "no such directory"));
        }
        if !lock(&self.dirs).contains(path) {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                "not a directory",
            ));
        }
        if lock(&self.forbidden).contains(path) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "permission denied",
            ));
        }
        let children: Vec<PathBuf> = lock(&self.present)
            .iter()
            .filter(|p| p.parent() == Some(path))
            .cloned()
            .collect();
        Ok(children
            .into_iter()
            .filter_map(|child| {
                let name = child.file_name()?.to_os_string();
                let kind = self.stat(&child).ok()?.kind;
                Some(DirEntry { name, kind })
            })
            .collect())
    }

    /// A link's size is its target's length, a file's its contents', a directory's 0.
    fn stat(&self, path: &Path) -> io::Result<FileStat> {
        if !lock(&self.present).contains(path) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "no such file"));
        }
        let modified = lock(&self.modified).get(path).copied().unwrap_or(0);
        let changed = lock(&self.changed).get(path).copied().unwrap_or(0);
        let (size, kind) = if let Some(target) = self.link_target(path) {
            (target.as_os_str().len(), EntryKind::Link)
        } else if lock(&self.dirs).contains(path) {
            (0, EntryKind::Dir)
        } else {
            let size = lock(&self.contents).get(path).map_or(0, String::len);
            (size, EntryKind::File)
        };
        Ok(FileStat {
            size: size as u64,
            modified,
            changed,
            kind,
        })
    }

    fn copy_path(&self, from: &Path, to: &Path) -> Result<(), TransferError> {
        if let Some(refusal) = self.transfer_refusal(from, to, false) {
            return Err(refusal);
        }
        self.copy_tree(from, to);
        Ok(())
    }

    fn move_path(&self, from: &Path, to: &Path) -> Result<(), TransferError> {
        if let Some(refusal) = self.transfer_refusal(from, to, true) {
            return Err(refusal);
        }
        if from != to {
            self.remove_tree(to);
            self.copy_tree(from, to);
            self.remove_tree(from);
        }
        Ok(())
    }

    fn append(&self, path: &Path, text: &str) -> io::Result<()> {
        if lock(&self.dirs).contains(path) {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                "is a directory",
            ));
        }
        if let Some(missing) = self.parent_missing(path) {
            return Err(missing);
        }
        let mut contents = lock(&self.contents);
        contents
            .entry(path.to_path_buf())
            .or_default()
            .push_str(text);
        lock(&self.present).insert(path.to_path_buf());
        Ok(())
    }

    fn symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        let is_link = lock(&self.links).contains_key(link);
        if !is_link && lock(&self.present).contains(link) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "already exists",
            ));
        }
        if let Some(missing) = self.parent_missing(link) {
            return Err(missing);
        }
        self.link(link, target);
        Ok(())
    }

    /// Records the call; a path a lock holds is `None`, and a free one is held by the lock
    /// returned, created as an empty file when missing.
    fn try_lock(&self, path: &Path) -> io::Result<Option<FileLock>> {
        lock(&self.lock_calls).push(path.to_path_buf());
        if lock(&self.dirs).contains(path) {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                "is a directory",
            ));
        }
        if let Some(missing) = self.parent_missing(path) {
            return Err(missing);
        }
        if lock(&self.held).contains(path) {
            return Ok(None);
        }
        if let Some(tries) = lock(&self.contended)
            .get_mut(path)
            .filter(|tries| **tries > 0)
        {
            *tries -= 1;
            return Ok(None);
        }
        if !lock(&self.present).contains(path) {
            self.put(path, "");
        }
        Ok(Some(self.hold_lock(path)))
    }
}

/// A [`Worker`] that replays scripted outcomes in order — an exhausted one yields
/// [`WorkerError::MockExhausted`] — and records every task it was handed, so a test can
/// read back the prompt, working dir and run facts a send built.
/// `Mutex`-backed so it is `Sync`, as every seam must be. Each run can be made to take
/// real time ([`Self::set_dwell`]), so a test can see how many overlap
/// ([`Self::peak_in_flight`]) and act while one is running ([`Self::wait_for_runs`]).
#[derive(Debug, Default)]
pub struct RecordingWorker {
    scripted: Mutex<VecDeque<Result<RunOutcome, WorkerError>>>,
    tasks: Mutex<Vec<WorkerTask>>,
    /// Notified as each task is recorded.
    recorded: Condvar,
    /// How long each run sleeps after it records its task.
    dwell: Mutex<Duration>,
    /// The runs under way now, and the most there ever were at once.
    in_flight: AtomicUsize,
    peak: AtomicUsize,
    /// What [`Worker::blank_reply_fields`] answers, by worker kind; a kind absent here
    /// has none, as every compiled-in kind has none.
    blank_fields: Mutex<BTreeMap<String, BTreeMap<String, Value>>>,
}

impl RecordingWorker {
    /// A worker with no scripted outcomes (every `run` is
    /// [`WorkerError::MockExhausted`]).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Queues an outcome for a later [`Worker::run`].
    pub fn push(&self, outcome: RunOutcome) {
        lock(&self.scripted).push_back(Ok(outcome));
    }

    /// Queues an error for a later [`Worker::run`].
    pub fn push_error(&self, error: WorkerError) {
        lock(&self.scripted).push_back(Err(error));
    }

    /// Every task handed to [`Worker::run`], in order.
    pub fn tasks(&self) -> Vec<WorkerTask> {
        lock(&self.tasks).clone()
    }

    /// Makes each later [`Worker::run`] sleep `dwell` in real time once it has recorded
    /// its task, as a real agent takes time.
    pub fn set_dwell(&self, dwell: Duration) {
        *lock(&self.dwell) = dwell;
    }

    /// The most [`Worker::run`]s that were ever under way at once.
    pub fn peak_in_flight(&self) -> usize {
        self.peak.load(Ordering::SeqCst)
    }

    /// Blocks until `n` tasks are recorded, or `timeout` passes: whether they were.
    pub fn wait_for_runs(&self, n: usize, timeout: Duration) -> bool {
        let tasks = lock(&self.tasks);
        let (tasks, _) = self
            .recorded
            .wait_timeout_while(tasks, timeout, |tasks| tasks.len() < n)
            .unwrap_or_else(PoisonError::into_inner);
        tasks.len() >= n
    }

    /// Gives `worker_kind` the declared reply fields `fields`, each at its zero, which a
    /// finished send's reply starts from — what a plugin kind's worker declares from its
    /// manifest.
    pub fn set_blank_reply_fields(&self, worker_kind: &str, fields: BTreeMap<String, Value>) {
        lock(&self.blank_fields).insert(worker_kind.to_owned(), fields);
    }
}

impl Worker for RecordingWorker {
    fn run(&self, task: &WorkerTask) -> Result<RunOutcome, WorkerError> {
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(now, Ordering::SeqCst);
        lock(&self.tasks).push(task.clone());
        self.recorded.notify_all();
        let dwell = *lock(&self.dwell);
        if !dwell.is_zero() {
            std::thread::sleep(dwell);
        }
        let outcome = lock(&self.scripted)
            .pop_front()
            .unwrap_or(Err(WorkerError::MockExhausted));
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        outcome
    }

    fn blank_reply_fields(&self, worker_kind: &str) -> BTreeMap<String, Value> {
        lock(&self.blank_fields)
            .get(worker_kind)
            .cloned()
            .unwrap_or_default()
    }
}

/// A [`CommandRunner`] that replays scripted statuses and records the (verbatim)
/// command lines it was asked to run. `Mutex`-backed so the mock
/// is `Sync` for the `in_parallel` scoped-thread fan-out (ADR-0009 §4).
#[derive(Debug, Default)]
pub struct MockCommands {
    scripted: Mutex<VecDeque<CommandOutcome>>,
    seen: Mutex<Vec<String>>,
    /// The confinement stack (`ctx.sandbox`) each `run` call carried, in order.
    /// Records the **opaque attachment list** so a test can prove a sandbox scope
    /// pushed its policy onto the spawn a `$` line made (ADR-0015 §2).
    sandbox_stacks: Mutex<Vec<Vec<crate::sandbox::SandboxPolicy>>>,
    /// The backing store (`ctx.backing_store`) each `run` call carried, in order —
    /// so a test can prove a worktree scope stamped the copy's store onto the body's
    /// context (ADR-0015 §5/§6) and dropped it after.
    backing_stores: Mutex<Vec<crate::worktree::BackingStore>>,
    /// Scripted outcomes a later `run_shell` returns; a clean silent exit once
    /// exhausted.
    shell_scripted: Mutex<VecDeque<ShellOutcome>>,
    /// Every `run_shell` call, in order, with the context it carried.
    shells: Mutex<Vec<ShellCall>>,
    /// The timeout each `run` call was given, in order.
    run_timeouts: Mutex<Vec<Option<Duration>>>,
    /// Every `print` call's stream and text, in order.
    printed: Mutex<Vec<(LogStream, String)>>,
    /// Whether every `print` fails as a closed stream would, set by
    /// [`Self::failing_prints`].
    fail_prints: bool,
}

/// One [`CommandRunner::run_shell`] call a [`MockCommands`] saw: the request, and the
/// working dir and environment its context carried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellCall {
    /// What was asked.
    pub req: ShellRequest,
    /// The context's working dir.
    pub working_dir: PathBuf,
    /// The context's environment additions.
    pub extra_env: BTreeMap<String, String>,
}

impl MockCommands {
    /// A runner with no scripted statuses (defaults to success).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Queues the status a later [`CommandRunner::run`] call returns, wrapped in a
    /// neutral [`CommandOutcome`] (zero duration, no output) — so the ~80 existing
    /// `push(CommandStatus::…)` call sites are unchanged after the seam widening.
    pub fn push(&self, status: CommandStatus) {
        lock(&self.scripted).push_back(CommandOutcome {
            status,
            ..CommandOutcome::ok()
        });
    }

    /// Queues a full [`CommandOutcome`] a later [`CommandRunner::run`] call returns —
    /// for the tests that script a specific measured duration or output line count.
    pub fn push_outcome(&self, outcome: CommandOutcome) {
        lock(&self.scripted).push_back(outcome);
    }

    /// The command lines run, in order (verbatim).
    pub fn seen(&self) -> Vec<String> {
        lock(&self.seen).clone()
    }

    /// The timeout each `run` call was given, in order.
    pub fn run_timeouts(&self) -> Vec<Option<Duration>> {
        lock(&self.run_timeouts).clone()
    }

    /// The confinement attachment lists each `run` call carried on its context,
    /// in call order (ADR-0015 §2) — used to assert an `in_sandbox` scope pushed
    /// its policy for the body's dynamic extent and popped it after.
    pub fn sandbox_stacks(&self) -> Vec<Vec<crate::sandbox::SandboxPolicy>> {
        lock(&self.sandbox_stacks).clone()
    }

    /// The backing stores each `run` call carried on its context, in call order
    /// (ADR-0015 §5/§6) — used to assert `in_worktree` stamped the copy's store
    /// onto the body's spawns and left the surrounding context's store empty.
    pub fn backing_stores(&self) -> Vec<crate::worktree::BackingStore> {
        lock(&self.backing_stores).clone()
    }

    /// Queues the outcome a later [`CommandRunner::run_shell`] call returns.
    pub fn push_shell(&self, outcome: ShellOutcome) {
        lock(&self.shell_scripted).push_back(outcome);
    }

    /// The `run_shell` calls made, in order.
    pub fn shells(&self) -> Vec<ShellCall> {
        lock(&self.shells).clone()
    }

    /// This runner with every `print` failing as a closed stream would; the call is
    /// still recorded.
    #[must_use]
    pub fn failing_prints(self) -> Self {
        Self {
            fail_prints: true,
            ..self
        }
    }

    /// The `print` calls made, in order: each one's stream and text.
    pub fn printed(&self) -> Vec<(LogStream, String)> {
        lock(&self.printed).clone()
    }
}

impl CommandRunner for MockCommands {
    fn run(&self, cmd: &str, timeout: Option<Duration>, ctx: &RunContext) -> CommandOutcome {
        lock(&self.seen).push(cmd.to_owned());
        lock(&self.run_timeouts).push(timeout);
        lock(&self.sandbox_stacks).push(ctx.sandbox.0.clone());
        lock(&self.backing_stores).push(ctx.backing_store.clone());
        lock(&self.scripted)
            .pop_front()
            .unwrap_or_else(CommandOutcome::ok)
    }

    fn run_shell(&self, req: &ShellRequest, ctx: &RunContext) -> ShellOutcome {
        lock(&self.shells).push(ShellCall {
            req: req.clone(),
            working_dir: ctx.working_dir.clone(),
            extra_env: ctx.extra_env.clone(),
        });
        lock(&self.shell_scripted)
            .pop_front()
            .unwrap_or_else(ShellOutcome::ok)
    }

    fn print(&self, stream: LogStream, text: &str, _ctx: &RunContext) -> io::Result<()> {
        lock(&self.printed).push((stream, text.to_owned()));
        if self.fail_prints {
            Err(io::ErrorKind::BrokenPipe.into())
        } else {
            Ok(())
        }
    }
}

/// A [`Worktrees`] double: succeeds (or fails) creation and records lifecycle.
/// `Mutex`-backed so the mock is `Sync` for the `in_parallel` fan-out.
#[derive(Debug, Default)]
pub struct MockWorktrees {
    fail: bool,
    /// The reason `teardown` returns, when it refuses.
    teardown_refused: Option<String>,
    /// The backing store the created copy carries (ADR-0015 §5/§6) — empty by
    /// default (the pre-Slice-2 shape); set via [`MockWorktrees::with_backing_store`]
    /// to prove the store reaches a worktree body's spawns.
    backing_store: crate::worktree::BackingStore,
    created: Mutex<Vec<String>>,
    created_in: Mutex<Vec<Option<PathBuf>>>,
    enclosing: Mutex<Vec<Vec<Worktree>>>,
    torn_down: Mutex<Vec<Worktree>>,
}

impl MockWorktrees {
    /// A double whose `create` always succeeds.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A double whose `create` always fails.
    #[must_use]
    pub fn failing() -> Self {
        Self {
            fail: true,
            ..Self::default()
        }
    }

    /// A double whose `create` succeeds and whose `teardown` records the copy and returns
    /// `reason`.
    #[must_use]
    pub fn refusing_teardown(reason: impl Into<String>) -> Self {
        Self {
            teardown_refused: Some(reason.into()),
            ..Self::default()
        }
    }

    /// A double whose created copies carry `backing_store` (ADR-0015 §5/§6), so a
    /// test can prove `in_worktree` stamps it onto the body's context.
    #[must_use]
    pub fn with_backing_store(backing_store: crate::worktree::BackingStore) -> Self {
        Self {
            backing_store,
            ..Self::default()
        }
    }

    /// The base revisions `create` was asked for, in order.
    pub fn created(&self) -> Vec<String> {
        lock(&self.created).clone()
    }

    /// The repository each `create` was asked to cut in, in order; `None` for the adapter's
    /// own.
    pub fn created_in(&self) -> Vec<Option<PathBuf>> {
        lock(&self.created_in).clone()
    }

    /// The copies each `create` was told enclose it, in order.
    pub fn enclosing(&self) -> Vec<Vec<Worktree>> {
        lock(&self.enclosing).clone()
    }

    /// How many worktrees were torn down.
    pub fn teardown_count(&self) -> usize {
        lock(&self.torn_down).len()
    }
}

impl Worktrees for MockWorktrees {
    fn create(
        &self,
        from: &str,
        repo: Option<&Path>,
        token: &crate::context::RunToken,
        enclosing: &[Worktree],
    ) -> Result<Worktree, WorktreeError> {
        if self.fail {
            return Err(WorktreeError::new(from, "mock failure"));
        }
        lock(&self.created).push(from.to_owned());
        lock(&self.created_in).push(repo.map(Path::to_path_buf));
        lock(&self.enclosing).push(enclosing.to_vec());
        Ok(Worktree::new(
            repo.unwrap_or(Path::new("/work")),
            format!("/wt/{}", token.as_str()),
            format!("run/{}", token.as_str()),
        )
        .with_backing_store(self.backing_store.clone()))
    }

    fn teardown(&self, worktree: Worktree) -> Result<(), String> {
        lock(&self.torn_down).push(worktree);
        self.teardown_refused.clone().map_or(Ok(()), Err)
    }
}

/// One scripted reply from [`FakeClock::wait`].
#[derive(Debug, Clone, Copy)]
pub enum Tick {
    /// Returns [`WaitOutcome::Elapsed`].
    Elapsed,
    /// Returns [`WaitOutcome::Interrupted`].
    Interrupted,
    /// Blocks until the stop token is flipped, then returns
    /// [`WaitOutcome::Interrupted`] (a "running until graceful stop" service).
    UntilStop,
    /// Blocks ignoring the stop token (a service that never drains, to force the
    /// second-interrupt path). It parks on the clock's [`ParkSwitch`] — **not**
    /// `thread::park()` forever — so the owning test releases it at teardown; a
    /// [`ParkSwitch::cancel`] then returns [`WaitOutcome::Interrupted`] and the
    /// worker (and its detached drain-joiner) unwinds, leaving no blocked thread.
    Park,
}

/// A cancel latch shared between a test and its [`FakeClock`](s). A [`Tick::Park`]
/// worker blocks here instead of `thread::park()`ing forever, so the owning test
/// can release every parked worker at teardown — no permanently-blocked thread
/// survives the test.
///
/// A worker parked with a bare `thread::park()` could never terminate (and, on drain,
/// would leave a detached joiner blocked on its `handle.join()`), so each `Tick::Park`
/// test would leave permanently-blocked OS threads behind, accumulating across the
/// one-process test binary. A `ParkSwitch` makes
/// each such worker *releasable* while keeping it "never drains under the graceful
/// stop" (it still ignores the service stop token).
#[derive(Debug)]
pub struct ParkSwitch {
    cancelled: Mutex<bool>,
    woken: Condvar,
}

impl ParkSwitch {
    /// A fresh, un-cancelled switch.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            cancelled: Mutex::new(false),
            woken: Condvar::new(),
        })
    }

    /// Releases every worker parked on this switch: sets the flag and wakes all waiters.
    pub fn cancel(&self) {
        let mut cancelled = lock(&self.cancelled);
        *cancelled = true;
        self.woken.notify_all();
    }

    /// Blocks until [`Self::cancel`] is called (returning at once if already
    /// cancelled) — where a [`Tick::Park`] worker waits instead of parking forever.
    fn wait_until_cancelled(&self) {
        let mut cancelled = lock(&self.cancelled);
        while !*cancelled {
            cancelled = self
                .woken
                .wait(cancelled)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// A [`Clock`] that returns scripted [`Tick`]s. Exhausted scripts behave like
/// [`Tick::UntilStop`] so a loop never busy-spins past its script — or, for a drive
/// loop that exits on an interrupt rather than on the stop token, like
/// [`Tick::Interrupted`] (see [`FakeClock::interrupting`]).
#[derive(Debug)]
pub struct FakeClock {
    start: Instant,
    script: Mutex<VecDeque<Tick>>,
    /// What [`Clock::wait`] replies once the script runs dry. `UntilStop` (the
    /// supervisor's shape: a service keeps running until it is asked to drain);
    /// `Interrupted` for the vendor drive loops, whose exit condition *is* an
    /// interrupted wait — see [`FakeClock::interrupting`].
    exhausted: Tick,
    /// Every duration handed to [`Clock::wait`], in call order — the seam a
    /// re-sampling test reads back to check a jittered interval varies. Since
    /// [`Self::now`] is constant, the gap `IntervalTrigger` hands `wait` equals the
    /// sampled `every`, so this *is* the sequence of sampled intervals.
    waits: Mutex<Vec<Duration>>,
    /// The switch a [`Tick::Park`] worker blocks on instead of parking forever, so
    /// the owning test can release it at teardown. Only ever touched in the
    /// [`Tick::Park`] arm, which the many non-`Park` tests never reach — for them
    /// [`FakeClock::new`] mints a private, never-cancelled switch that is inert.
    park: Arc<ParkSwitch>,
}

impl FakeClock {
    /// A clock driven by `ticks`, returned one per [`Clock::wait`] call. Any
    /// [`Tick::Park`] parks on a private switch — harmless for the non-`Park` tests,
    /// which never reach that arm. Use [`FakeClock::parkable`] when a test needs to
    /// release its parked workers.
    pub fn new(ticks: impl IntoIterator<Item = Tick>) -> Self {
        Self {
            start: Instant::now(),
            script: Mutex::new(ticks.into_iter().collect()),
            exhausted: Tick::UntilStop,
            waits: Mutex::new(Vec::new()),
            park: ParkSwitch::new(),
        }
    }

    /// A clock driven by `ticks` that replies [`Tick::Interrupted`] **forever** once
    /// the script runs dry, instead of blocking on the stop token.
    ///
    /// This is the shape a vendor drive loop needs: it leaves the loop when a wait
    /// comes back interrupted, and it is never handed a flipped stop token, so a
    /// [`FakeClock::new`] under the same script would **hang** rather than fail.
    /// Reach for this one whenever the test drives `Trigger::drive` directly.
    pub fn interrupting(ticks: impl IntoIterator<Item = Tick>) -> Self {
        Self {
            exhausted: Tick::Interrupted,
            ..Self::new(ticks)
        }
    }

    /// A clock whose [`Tick::Park`] workers block on `switch`, so the test that
    /// armed them can release every one at teardown (no leaked threads). All of a
    /// test's parked workers can share one switch.
    pub fn parkable(ticks: impl IntoIterator<Item = Tick>, switch: Arc<ParkSwitch>) -> Self {
        Self {
            park: switch,
            ..Self::new(ticks)
        }
    }

    /// The durations handed to [`Clock::wait`] so far, in call order (see the
    /// `waits` field).
    pub fn waits(&self) -> Vec<Duration> {
        self.waits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Instant {
        self.start
    }

    fn wait(&self, dur: Duration, stop: &StopToken) -> WaitOutcome {
        self.waits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(dur);
        let tick = {
            let mut script = self.script.lock().unwrap_or_else(PoisonError::into_inner);
            script.pop_front().unwrap_or(self.exhausted)
        };
        match tick {
            Tick::Elapsed => WaitOutcome::Elapsed,
            Tick::Interrupted => WaitOutcome::Interrupted,
            Tick::UntilStop => {
                while !stop.is_stopped() {
                    stop.wait_timeout(Dur::from_millis(50));
                }
                WaitOutcome::Interrupted
            }
            // Never drains under the graceful stop (ignores `stop`), but is
            // releasable: block on the test-owned switch rather than
            // `thread::park()`ing forever, so `park.cancel()` at teardown returns
            // `Interrupted` and the worker (and its detached joiner) unwinds.
            Tick::Park => {
                self.park.wait_until_cancelled();
                WaitOutcome::Interrupted
            }
        }
    }
}

/// A [`WallClock`] returning scripted [`CivilTime`]s, one per [`civil_now`] call.
///
/// Deterministic, like [`FakeClock`] for the monotonic side: the wall-clock
/// triggers read civil time through this to compute their next-run gap with zero
/// real time or zone files. Each `civil_now` pops the next scripted time; once the
/// script is exhausted it repeats the last value (so a `drive` loop that re-reads
/// the clock after its scripted ticks does not panic). The `tz` argument is recorded
/// so a test can prove the schedule's zone was threaded through.
///
/// Its zone is UTC, or one [`ZoneShift`] given by [`Self::with_shift`], whatever `tz` names;
/// the readings a test scripts must carry the offsets that zone implies.
///
/// [`civil_now`]: WallClock::civil_now
#[derive(Debug)]
pub struct FakeWallClock {
    times: Mutex<VecDeque<CivilTime>>,
    last: Mutex<CivilTime>,
    seen_tz: Mutex<Vec<String>>,
    shift: Option<ZoneShift>,
}

/// One change of a [`FakeWallClock`]'s zone offset: a fall-back when `after` is below
/// `before`, a spring-forward when it is above.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZoneShift {
    /// The instant of the change, in whole seconds since the epoch.
    pub at: i64,
    /// The offset from UTC before the change, in seconds east.
    pub before: i32,
    /// The offset from UTC from the change on, in seconds east.
    pub after: i32,
}

impl FakeWallClock {
    /// A wall clock driven by `times`, returned one per `civil_now` call (the last
    /// repeating once the script is exhausted). `times` must be non-empty.
    pub fn new(times: impl IntoIterator<Item = CivilTime>) -> Self {
        let queue: VecDeque<CivilTime> = times.into_iter().collect();
        let last = *queue.back().unwrap_or(&CivilTime {
            year: 2026,
            month: 1,
            day: 1,
            hour: 0,
            minute: 0,
            second: 0,
            weekday: Weekday::Mon,
            utc_offset: 0,
        });
        Self {
            times: Mutex::new(queue),
            last: Mutex::new(last),
            seen_tz: Mutex::new(Vec::new()),
            shift: None,
        }
    }

    /// This clock with its zone's offset changing once, at `shift`.
    #[must_use]
    pub fn with_shift(mut self, shift: ZoneShift) -> Self {
        self.shift = Some(shift);
        self
    }

    /// The zone names `civil_now` was asked for, in order — proof the schedule's
    /// `tz` was threaded through.
    pub fn seen_zones(&self) -> Vec<String> {
        lock(&self.seen_tz).clone()
    }
}

impl WallClock for FakeWallClock {
    fn civil_now(&self, tz: &str) -> CivilTime {
        lock(&self.seen_tz).push(tz.to_owned());
        let mut times = lock(&self.times);
        match times.pop_front() {
            Some(t) => {
                *lock(&self.last) = t;
                t
            }
            None => *lock(&self.last),
        }
    }

    fn first_instant(&self, _tz: &str, at: CivilMinute) -> i64 {
        let local = crate::schedule::utc_seconds(at);
        let Some(shift) = self.shift else {
            return local;
        };
        // The minute read under the offset before the change, and under the one after it.
        let early = Some(local - i64::from(shift.before)).filter(|&t| t < shift.at);
        let late = Some(local - i64::from(shift.after)).filter(|&t| t >= shift.at);
        match (early, late) {
            // A fall-back reads the minute twice: the first is the earlier.
            (Some(early), Some(late)) => early.min(late),
            (Some(t), None) | (None, Some(t)) => t,
            // A spring-forward skips the minute: the clock first reads past it at the change.
            (None, None) => shift.at,
        }
    }
}

/// A scripted [`UnixClock`]: one [`UnixTime`] per `unix_now` call, the last repeating
/// once the script runs dry. An empty script answers `2026-10-09T15:16:00+02:00`.
///
/// Its calendar knows no zone and is spelled so a test can see what reached it: second `s`
/// reads as `@s`, `format` writes `<layout>@s`, `parse` reads the text as the seconds
/// themselves, a day starts at a multiple of 86 400 and 1970-01-01 is a Thursday.
#[derive(Debug)]
pub struct FakeUnixClock {
    times: Mutex<VecDeque<UnixTime>>,
    last: Mutex<UnixTime>,
}

impl FakeUnixClock {
    /// A clock that answers `times`, one per `unix_now` call.
    pub fn new(times: impl IntoIterator<Item = UnixTime>) -> Self {
        let queue: VecDeque<UnixTime> = times.into_iter().collect();
        let last = queue.back().cloned().unwrap_or_else(|| UnixTime {
            seconds: 1_791_551_760,
            rfc3339: "2026-10-09T15:16:00+02:00".into(),
        });
        Self {
            times: Mutex::new(queue),
            last: Mutex::new(last),
        }
    }
}

impl Default for FakeUnixClock {
    fn default() -> Self {
        Self::new([])
    }
}

impl UnixClock for FakeUnixClock {
    fn unix_now(&self) -> UnixTime {
        match lock(&self.times).pop_front() {
            Some(t) => {
                lock(&self.last).clone_from(&t);
                t
            }
            None => lock(&self.last).clone(),
        }
    }

    fn at(&self, seconds: i64) -> UnixTime {
        UnixTime {
            seconds,
            rfc3339: format!("@{seconds}"),
        }
    }

    fn format(&self, seconds: i64, layout: &str) -> String {
        format!("{layout}@{seconds}")
    }

    fn parse(&self, text: &str, _layout: &str) -> Result<i64, String> {
        text.parse().map_err(|_| format!("no digits in {text}"))
    }

    fn start_of_day(&self, seconds: i64) -> i64 {
        seconds - seconds.rem_euclid(86_400)
    }

    fn weekday(&self, seconds: i64) -> Weekday {
        // 1970-01-01 is a Thursday, Monday-first index 3.
        let days = seconds.div_euclid(86_400) + 3;
        Weekday::ALL[days.rem_euclid(7) as usize]
    }
}

/// A fixed [`Host`]: its `hostname`, the programs `which` finds, each at its path, whatever
/// `PATH` it is asked over, and its `home`. Records every `which` call as (program, `PATH`).
#[derive(Debug)]
pub struct FakeHost {
    hostname: String,
    programs: BTreeMap<String, String>,
    home: Option<String>,
    seen: Mutex<Vec<(String, Option<String>)>>,
}

impl FakeHost {
    /// A host named `hostname` on which `which` finds each of `programs` (program, path), and
    /// which has no home directory.
    pub fn new<'p>(hostname: &str, programs: impl IntoIterator<Item = (&'p str, &'p str)>) -> Self {
        Self {
            hostname: hostname.to_owned(),
            programs: programs
                .into_iter()
                .map(|(program, path)| (program.to_owned(), path.to_owned()))
                .collect(),
            home: None,
            seen: Mutex::new(Vec::new()),
        }
    }

    /// The same host, whose home directory is `home`.
    #[must_use]
    pub fn with_home(self, home: &str) -> Self {
        Self {
            home: Some(home.to_owned()),
            ..self
        }
    }

    /// Every `which` call so far, in order: the program and the `PATH` it was asked over.
    pub fn seen(&self) -> Vec<(String, Option<String>)> {
        lock(&self.seen).clone()
    }
}

impl Default for FakeHost {
    /// `afkd-test-host`, on which `which` finds nothing, with no home directory.
    fn default() -> Self {
        Self::new("afkd-test-host", [])
    }
}

impl Host for FakeHost {
    fn hostname(&self) -> String {
        self.hostname.clone()
    }

    fn which(&self, program: &str, path: Option<&str>) -> Option<String> {
        lock(&self.seen).push((program.to_owned(), path.map(str::to_owned)));
        self.programs.get(program).cloned()
    }

    fn home(&self) -> Option<String> {
        self.home.clone()
    }
}

/// A scripted [`Random`]: each fill takes the next bytes of its script, and once too few
/// are left it fails, as a source that cannot be read does. The default has none.
#[derive(Debug, Default)]
pub struct FakeRandom {
    script: Mutex<VecDeque<u8>>,
}

impl FakeRandom {
    /// A source that gives `bytes` in order.
    pub fn new(bytes: impl IntoIterator<Item = u8>) -> Self {
        Self {
            script: Mutex::new(bytes.into_iter().collect()),
        }
    }
}

impl Random for FakeRandom {
    fn fill(&self, bytes: &mut [u8]) -> io::Result<()> {
        let mut script = lock(&self.script);
        if script.len() < bytes.len() {
            return Err(io::Error::other("the fake source has run dry"));
        }
        let wanted = bytes.len();
        for (byte, drawn) in bytes.iter_mut().zip(script.drain(..wanted)) {
            *byte = drawn;
        }
        Ok(())
    }
}

/// A scripted [`HttpClient`] that sends nothing: it answers each request with the next of
/// its answers, and with a `200` of no headers and an empty body once they run out. It
/// applies no sandbox rule, and records each request with the names of the sandboxes it
/// was sent from, outermost first.
#[derive(Debug, Default)]
pub struct FakeHttp {
    answers: Mutex<VecDeque<Result<HttpResponse, HttpError>>>,
    seen: Mutex<Vec<(HttpRequest, Vec<Option<String>>)>>,
}

impl FakeHttp {
    /// A client answering each request in turn with `answers`.
    pub fn answering(answers: impl IntoIterator<Item = Result<HttpResponse, HttpError>>) -> Self {
        Self {
            answers: Mutex::new(answers.into_iter().collect()),
            seen: Mutex::new(Vec::new()),
        }
    }

    /// Every request so far, in order, with the names of the sandboxes it was sent from.
    pub fn seen(&self) -> Vec<(HttpRequest, Vec<Option<String>>)> {
        lock(&self.seen).clone()
    }
}

impl HttpClient for FakeHttp {
    fn send(
        &self,
        request: &HttpRequest,
        sandbox: &SandboxStack,
    ) -> Result<HttpResponse, HttpError> {
        let names = sandbox
            .0
            .iter()
            .map(|p| p.name().map(str::to_owned))
            .collect();
        lock(&self.seen).push((request.clone(), names));
        lock(&self.answers).pop_front().unwrap_or_else(|| {
            Ok(HttpResponse {
                status: 200,
                ..HttpResponse::default()
            })
        })
    }
}

/// One scripted step a [`FakeFsWatch`] replays from a [`WatchScript`], modelling
/// what a real file-watch source would do on the next `next_events` call.
#[derive(Debug, Clone)]
enum WatchStep {
    /// Returns this batch of raw events immediately.
    Events(Vec<PathEvent>),
    /// Blocks on the passed token until it is flipped, then returns `Interrupted` —
    /// the "quiet window" case: in an armed wait the debounce timer flips the
    /// debounce-scoped child, so this returns `Interrupted` = "run".
    Quiet,
    /// Returns `Interrupted` immediately — the stop-at-source case during an idle
    /// block (the real stop is already flipped).
    Interrupted,
    /// Flips the **real** run stop (captured on the first call), then blocks until the
    /// passed token is flipped (the cascade reaches the debounce child) and returns
    /// `Interrupted` — a real shutdown arriving while armed.
    StopThenInterrupted,
    /// Returns `Failed(reason)` immediately — the source could not start (an absent
    /// root at arm), which the trigger turns into a `Faulted` drive.
    Failed(String),
}

/// A scripted, OS-free [`FsWatch`] source for the `watch` trigger tests: it replays
/// a [`WatchScript`] of [`WatchStep`]s, one per `next_events` call, so the whole
/// filter + debounce + single-slot path is exercised with **no real filesystem**
/// (exactly as [`FakeClock`] does for time and [`FakeWallClock`] for the calendar).
///
/// It holds the trigger's real run stop so a [`WatchStep::StopThenInterrupted`] step
/// can model a graceful shutdown that arrives mid-window. The trigger hands
/// `next_events` a run-scoped *child* of the run stop (the `[t]` gate wake), so the
/// arg cannot be scraped for the run stop — flipping a child never cascades
/// back up to its parent, so the real stop must be injected here.
#[derive(Debug)]
pub struct FakeFsWatch {
    steps: Mutex<VecDeque<WatchStep>>,
    run_stop: StopToken,
    /// Flipped as a blocking step ([`WatchStep::Quiet`]) parks, so a test delivering from
    /// another thread can prove the run arrived *during* the block.
    entered: Handshake,
}

/// A builder for a [`FakeFsWatch`]'s scripted [`WatchStep`] sequence — reads in test
/// order (`.events(..).quiet().interrupted()`), one step consumed per `next_events`.
#[derive(Debug, Default)]
pub struct WatchScript {
    steps: Vec<WatchStep>,
}

impl WatchScript {
    /// An empty script.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The next `next_events` returns this batch of events immediately.
    #[must_use]
    pub fn events(mut self, events: Vec<PathEvent>) -> Self {
        self.steps.push(WatchStep::Events(events));
        self
    }

    /// The next (armed) `next_events` blocks until the debounce child is flipped,
    /// then returns `Interrupted` — i.e. the quiet window elapsed and the trigger
    /// runs.
    #[must_use]
    pub fn quiet(mut self) -> Self {
        self.steps.push(WatchStep::Quiet);
        self
    }

    /// The next `next_events` returns `Interrupted` immediately (the real stop is
    /// flipped during an idle block).
    #[must_use]
    pub fn interrupted(mut self) -> Self {
        self.steps.push(WatchStep::Interrupted);
        self
    }

    /// The next (armed) `next_events` flips the real run stop, then returns
    /// `Interrupted` — a graceful shutdown arriving while a debounce window is open.
    #[must_use]
    pub fn stop_then_interrupted(mut self) -> Self {
        self.steps.push(WatchStep::StopThenInterrupted);
        self
    }

    /// The next `next_events` returns `Failed(reason)` — the source could not start
    /// (an absent or unwatchable root at arm), which faults the driving service.
    #[must_use]
    pub fn failed(mut self, reason: impl Into<String>) -> Self {
        self.steps.push(WatchStep::Failed(reason.into()));
        self
    }
}

impl FakeFsWatch {
    /// A fake source replaying `script`, one step per `next_events` call, over the
    /// trigger's real run `run_stop` (held so a `StopThenInterrupted` step can flip
    /// it). An exhausted script behaves like an idle block that ends on stop.
    #[must_use]
    pub fn new(script: WatchScript, run_stop: StopToken) -> Self {
        Self {
            steps: Mutex::new(script.steps.into_iter().collect()),
            run_stop,
            entered: Handshake::new(),
        }
    }

    /// The latch a blocking `next_events` flips as it parks — block on it to know the
    /// source read is genuinely blocked before delivering from another thread.
    pub fn entered(&self) -> Handshake {
        self.entered.clone()
    }
}

impl FsWatch for FakeFsWatch {
    fn next_events(&self, stop: &StopToken) -> WatchOutcome {
        let next = lock(&self.steps).pop_front();
        match next {
            Some(WatchStep::Events(events)) => WatchOutcome::Events(events),
            // The source itself decides to drain: return `Interrupted` at once. In an
            // *idle* read this ends the loop; the trigger does not depend on the run
            // stop being flipped first (the stop seam lives at the source). An
            // exhausted script (`None`) behaves the same — a quiet source that ends.
            Some(WatchStep::Interrupted) | None => WatchOutcome::Interrupted,
            // The quiet-window case: this is an *armed* read, so `stop` is the
            // debounce-scoped child the trigger's one-shot timer flips when the
            // window elapses. Block until that flip, then report `Interrupted` =
            // "the window went quiet" → the trigger runs.
            Some(WatchStep::Quiet) => {
                self.entered.signal();
                block_until_stopped(stop);
                WatchOutcome::Interrupted
            }
            // A real shutdown arriving mid-window: flip the real run stop, which
            // cascades into the debounce child `stop`, then report `Interrupted`. The
            // trigger disambiguates by reading the real stop and drains without running.
            Some(WatchStep::StopThenInterrupted) => {
                self.run_stop.stop();
                block_until_stopped(stop);
                WatchOutcome::Interrupted
            }
            // The source cannot start: report it and let the trigger fault its own
            // service. No filesystem is needed to pin the whole fault chain.
            Some(WatchStep::Failed(reason)) => WatchOutcome::Failed(reason),
        }
    }
}

/// Blocks until `stop` is flipped, in short polls (so a quiet-window wait wakes the
/// moment the debounce timer — or a real shutdown — flips the token).
fn block_until_stopped(stop: &StopToken) {
    while !stop.is_stopped() {
        stop.wait_timeout(Dur::from_millis(5));
    }
}

/// One scripted step a [`FakeWebhookSource`] replays from a [`DeliveryScript`],
/// modelling what the real webhook adapter would do on the next `next_delivery` call.
#[derive(Debug, Clone)]
enum DeliveryStep {
    /// Returns [`DeliveryOutcome::Delivered`] of this request immediately — an
    /// authenticated request arrived.
    Delivered(WebhookRequest),
    /// Returns [`DeliveryOutcome::Interrupted`] immediately — the stop-at-source case
    /// (the real stop is already flipped, or the server drained).
    Interrupted,
    /// Blocks on the passed token until it is flipped, then returns `Interrupted` — the
    /// idle-block case a forced run (`[t]`) wakes: the trigger's `[t]` gate flips the
    /// wake child, so this returns `Interrupted` and the trigger disambiguates it as a
    /// force a run of (the wake child flipped, not the real stop).
    Blocked,
    /// Flips the **real** run stop (captured on the first call), then blocks until the
    /// passed token is flipped (the cascade reaches the wake child) and returns
    /// `Interrupted` — a real shutdown arriving while blocked on the source.
    StopThenInterrupted,
    /// Returns [`DeliveryOutcome::Failed`] with this reason — the source has no endpoint
    /// (it could not bind, or the one it had died), which faults the driving service.
    Failed(String),
}

/// A scripted, OS-free [`WebhookSource`] for the `webhook` trigger tests: it replays a
/// [`DeliveryScript`] of [`DeliveryStep`]s, one per `next_delivery` call, so the whole
/// run + single-slot coalescing path is exercised with **no real HTTP server** (exactly
/// as [`FakeFsWatch`] does for the filesystem and [`FakeClock`] for time).
///
/// It holds the trigger's real run stop so a [`DeliveryStep::StopThenInterrupted`] step
/// can model a graceful shutdown arriving mid-block. The trigger hands `next_delivery` a
/// run-scoped *child* of the run stop (the `[t]` gate wake), so the arg cannot be
/// scraped for the run stop — flipping a child never cascades back up to its parent, so
/// the real stop must be injected here.
#[derive(Debug)]
pub struct FakeWebhookSource {
    steps: Mutex<VecDeque<DeliveryStep>>,
    run_stop: StopToken,
    /// Flipped as a blocking step ([`DeliveryStep::Blocked`]) parks, so a test delivering
    /// from another thread can prove the run arrived *during* the block.
    entered: Handshake,
}

/// A builder for a [`FakeWebhookSource`]'s scripted [`DeliveryStep`] sequence — reads in
/// test order (`.delivered().interrupted()`), one step consumed per `next_delivery`.
#[derive(Debug, Default)]
pub struct DeliveryScript {
    steps: Vec<DeliveryStep>,
}

impl DeliveryScript {
    /// An empty script.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The next `next_delivery` returns `Delivered` immediately (an authenticated
    /// request), of the empty request.
    #[must_use]
    pub fn delivered(self) -> Self {
        self.delivered_request(WebhookRequest::default())
    }

    /// The next `next_delivery` returns `Delivered` of `request` immediately.
    #[must_use]
    pub fn delivered_request(mut self, request: WebhookRequest) -> Self {
        self.steps.push(DeliveryStep::Delivered(request));
        self
    }

    /// The next `next_delivery` returns `Interrupted` immediately (the source drains).
    #[must_use]
    pub fn interrupted(mut self) -> Self {
        self.steps.push(DeliveryStep::Interrupted);
        self
    }

    /// The next `next_delivery` blocks until the wake child is flipped, then returns
    /// `Interrupted` — the idle block a `[t]` forced run wakes.
    #[must_use]
    pub fn blocked(mut self) -> Self {
        self.steps.push(DeliveryStep::Blocked);
        self
    }

    /// The next `next_delivery` flips the real run stop, then returns `Interrupted` — a
    /// graceful shutdown arriving while the trigger is blocked on the source.
    #[must_use]
    pub fn stop_then_interrupted(mut self) -> Self {
        self.steps.push(DeliveryStep::StopThenInterrupted);
        self
    }

    /// The next `next_delivery` returns `Failed(reason)` — the source has no endpoint
    /// (a bind that failed, or an endpoint lost mid-flight), which faults the driving
    /// service.
    #[must_use]
    pub fn failed(mut self, reason: impl Into<String>) -> Self {
        self.steps.push(DeliveryStep::Failed(reason.into()));
        self
    }
}

impl FakeWebhookSource {
    /// A fake source replaying `script`, one step per `next_delivery` call, over the
    /// trigger's real run `run_stop` (held so a `StopThenInterrupted` step can flip it).
    /// An exhausted script behaves like an idle block that ends on stop.
    #[must_use]
    pub fn new(script: DeliveryScript, run_stop: StopToken) -> Self {
        Self {
            steps: Mutex::new(script.steps.into_iter().collect()),
            run_stop,
            entered: Handshake::new(),
        }
    }

    /// The latch a blocking `next_delivery` flips as it parks — block on it to know the
    /// source read is genuinely blocked before delivering from another thread.
    pub fn entered(&self) -> Handshake {
        self.entered.clone()
    }
}

impl WebhookSource for FakeWebhookSource {
    fn next_delivery(&self, stop: &StopToken) -> DeliveryOutcome {
        let next = lock(&self.steps).pop_front();
        match next {
            Some(DeliveryStep::Delivered(request)) => DeliveryOutcome::Delivered(request),
            // The source drains: return `Interrupted` at once. An exhausted script
            // (`None`) behaves the same — a quiet source that ends.
            Some(DeliveryStep::Interrupted) | None => DeliveryOutcome::Interrupted,
            // The idle-block case: `stop` is the wake child the trigger's `[t]` gate
            // flips. Block until that flip, then report `Interrupted`.
            Some(DeliveryStep::Blocked) => {
                self.entered.signal();
                block_until_stopped(stop);
                DeliveryOutcome::Interrupted
            }
            // A real shutdown arriving mid-block: flip the real run stop, which cascades
            // into the wake child `stop`, then report `Interrupted`. The trigger
            // disambiguates by reading the real stop and drains without running.
            Some(DeliveryStep::StopThenInterrupted) => {
                self.run_stop.stop();
                block_until_stopped(stop);
                DeliveryOutcome::Interrupted
            }
            // The source has no endpoint: report it and let the trigger fault its own
            // service. No real socket is needed to pin the whole fault chain.
            Some(DeliveryStep::Failed(reason)) => DeliveryOutcome::Failed(reason),
        }
    }
}

/// A recording [`DueJournal`] (`run_missed`): the in-memory shape of the app's
/// file-backed journal, plus a verbatim call log.
///
/// It stores the gap it was handed rather than an epoch — the adapter owns the epoch
/// arithmetic, so at this seam "already passed" simply *is* [`Duration::ZERO`]. Shared by
/// the trigger tests (which read the restored wait and the write cadence) and the
/// supervisor tests (which read the stop edge's clears), so both assert against one
/// double.
#[derive(Debug, Default)]
pub struct RecordingDueJournal {
    calls: Mutex<Vec<String>>,
    due: Mutex<HashMap<String, Duration>>,
}

impl RecordingDueJournal {
    /// An empty journal — no owner has a record, as on a service's very first run.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A journal seeded with `owner`'s recorded remaining, as a previous run left it.
    /// [`Duration::ZERO`] is the "an instant fell due while afkd was down" case.
    #[must_use]
    pub fn seeded(owner: &str, gap: Duration) -> Self {
        let journal = Self::default();
        lock(&journal.due).insert(owner.to_owned(), gap);
        journal
    }

    /// Seeds one more owner (the two-service shapes the stop edge is asserted over).
    pub fn seed(&self, owner: &str, gap: Duration) {
        lock(&self.due).insert(owner.to_owned(), gap);
    }

    /// `owner`'s currently recorded remaining, read **without** logging a call — for an
    /// assertion that must not perturb the call log it also reads.
    pub fn recorded(&self, owner: &str) -> Option<Duration> {
        lock(&self.due).get(owner).copied()
    }

    /// Every call this journal saw, in order: `due_in:<owner>`, `set:<owner>:<secs>s`,
    /// `clear:<owner>`. The seam a write-cadence assertion reads.
    pub fn calls(&self) -> Vec<String> {
        lock(&self.calls).clone()
    }
}

impl crate::duejournal::DueJournal for RecordingDueJournal {
    fn due_in(&self, owner: &str) -> Option<Duration> {
        lock(&self.calls).push(format!("due_in:{owner}"));
        lock(&self.due).get(owner).copied()
    }

    fn set_due_in(&self, owner: &str, gap: Duration) {
        lock(&self.calls).push(format!("set:{owner}:{}s", gap.as_secs()));
        lock(&self.due).insert(owner.to_owned(), gap);
    }

    fn clear(&self, owner: &str) {
        lock(&self.calls).push(format!("clear:{owner}"));
        lock(&self.due).remove(owner);
    }
}

/// A [`SignalSource`] that hands out a fixed number of interrupts, then blocks
/// forever (so a watcher's extra read parks rather than panicking).
#[derive(Debug)]
pub struct ScriptedSignals {
    remaining: Mutex<usize>,
    idle: Condvar,
}

impl ScriptedSignals {
    /// A source that yields `count` interrupts, then blocks.
    #[must_use]
    pub fn new(count: usize) -> Self {
        Self {
            remaining: Mutex::new(count),
            idle: Condvar::new(),
        }
    }
}

impl SignalSource for ScriptedSignals {
    fn next_interrupt(&self) -> Interrupt {
        let mut remaining = self
            .remaining
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        loop {
            if *remaining > 0 {
                *remaining -= 1;
                return Interrupt::Signal;
            }
            remaining = self
                .idle
                .wait(remaining)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// A [`ProcessGroups`] double recording whether `kill_all` was called, the run tokens
/// `kill_group`/`kill_group_now` were asked to cut short and the ones `terminate_group` was
/// asked to stop.
#[derive(Debug, Default)]
pub struct MockProcessGroups {
    kills: AtomicUsize,
    killed_groups: Mutex<Vec<String>>,
    terminated_groups: Mutex<Vec<String>>,
    /// The services [`ProcessGroups::keeps_detached_alive`] answers `true` for.
    detached: HashSet<String>,
}

impl MockProcessGroups {
    /// A double that has not yet been asked to kill anything.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Answers [`ProcessGroups::keeps_detached_alive`] `true` for `service`: it keeps a
    /// detached process alive, as a bot `on_start` does.
    #[must_use]
    pub fn with_detached(mut self, service: &str) -> Self {
        self.detached.insert(service.to_owned());
        self
    }

    /// Whether `kill_all` was called at least once.
    pub fn killed(&self) -> bool {
        self.kills.load(Ordering::SeqCst) > 0
    }

    /// The run tokens `kill_group` was called with, in order.
    pub fn killed_groups(&self) -> Vec<String> {
        self.killed_groups
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The run tokens `terminate_group` was called with, in order.
    pub fn terminated_groups(&self) -> Vec<String> {
        lock(&self.terminated_groups).clone()
    }
}

impl ProcessGroups for MockProcessGroups {
    fn kill_group(&self, token: &str) {
        self.killed_groups
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(token.to_owned());
    }

    fn kill_group_now(&self, token: &str) {
        // The force path records into the same `killed_groups` Vec as `kill_group`
        // — the supervisor force test reads it to prove the token was cut. Only
        // the urgency differs in production; the mock records the request alike.
        self.killed_groups
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(token.to_owned());
    }

    fn terminate_group(&self, token: &str, _grace: Duration) {
        lock(&self.terminated_groups).push(token.to_owned());
    }

    fn kill_all(&self) {
        self.kills.fetch_add(1, Ordering::SeqCst);
    }

    fn keeps_detached_alive(&self, service: &str) -> bool {
        self.detached.contains(service)
    }
}

/// A [`StepsRunner`] that counts runs and returns a fixed [`Signal`].
#[derive(Debug)]
pub struct CountingRunner {
    runs: AtomicUsize,
    reply: Signal,
}

impl CountingRunner {
    /// A runner that returns [`Signal::Proceed`] on each run.
    #[must_use]
    pub fn new() -> Self {
        Self {
            runs: AtomicUsize::new(0),
            reply: Signal::Proceed,
        }
    }

    /// How many times [`StepsRunner::run_once`] was called.
    pub fn runs(&self) -> usize {
        self.runs.load(Ordering::SeqCst)
    }
}

impl Default for CountingRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl StepsRunner for CountingRunner {
    fn run_once(&self, _base: &RunContext) -> Signal {
        self.runs.fetch_add(1, Ordering::SeqCst);
        self.reply.clone()
    }

    fn run_body(&self, _base: &RunContext, body: &Body) -> Signal {
        // An empty body (the default `init`/`cleanup`) is an immediate Proceed and
        // is *not* counted as a run — so a service with empty lifecycle bodies
        // counts exactly as before. A non-empty body is treated as one run,
        // mirroring `run_once`.
        if body.is_empty() {
            return Signal::Proceed;
        }
        self.runs.fetch_add(1, Ordering::SeqCst);
        self.reply.clone()
    }
}

/// A [`StepsRunner`] that records, in call order, each lifecycle body it was
/// asked to run — tagged by the `$` line the test plants in the body — so
/// a supervisor test can assert the `init → on_trigger* → cleanup` ordering and
/// that `cleanup` ran on every exit path.
///
/// It also lets a body be marked to **fault** (an `init` fault gates the drive,
/// §5) by planting a sentinel step, or to **panic**, as a bug in the runner's own code
/// would, and records the per-run sandbox stack so a test can confirm `init`/`cleanup` ran
/// under the service sandbox (§7).
#[derive(Debug)]
pub struct RecordingRunner {
    /// The tag of each body run, in call order (e.g. `"init"`, `"run"`, `"cleanup"`).
    seen: Arc<Mutex<Vec<String>>>,
    /// Tags whose run must return [`Signal::Fault`] (e.g. a faulting `init`).
    faulting: HashSet<String>,
    /// Tags whose **first** run must fault and whose later runs proceed — the
    /// "broken dependency, then fixed" shape a re-arm test needs. Shared across
    /// (re-)arms via the retained spec, and drained as each such tag first runs.
    faulting_once: Arc<Mutex<HashSet<String>>>,
    /// Tags whose run panics once recorded, as a bug in afkd's own run code would.
    panicking: HashSet<String>,
    /// The sandbox stack stamped on each run's context, in call order.
    sandboxes: Arc<Mutex<Vec<SandboxStack>>>,
}

impl RecordingRunner {
    /// A runner that records every body and never faults.
    #[must_use]
    pub fn new() -> Self {
        Self {
            seen: Arc::new(Mutex::new(Vec::new())),
            faulting: HashSet::new(),
            faulting_once: Arc::new(Mutex::new(HashSet::new())),
            panicking: HashSet::new(),
            sandboxes: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// A runner where any body tagged `tag` faults when run.
    #[must_use]
    pub fn faulting_on(tag: &str) -> Self {
        let mut faulting = HashSet::new();
        faulting.insert(tag.to_owned());
        Self {
            faulting,
            ..Self::new()
        }
    }

    /// A runner where the **first** run of a body tagged `tag` faults and every later
    /// one proceeds — the operator's "the dependency was down, now it is fixed" shape,
    /// so a re-arm after an `init` crash can be observed *succeeding*.
    #[must_use]
    pub fn faulting_once_on(tag: &str) -> Self {
        let this = Self::new();
        lock(&this.faulting_once).insert(tag.to_owned());
        this
    }

    /// A runner where any body tagged one of `tags` panics in the runner's own code when
    /// run, after it is recorded, so a test can read how far the lifecycle got past the panic.
    #[must_use]
    pub fn panicking_on(tags: &[&str]) -> Self {
        Self {
            panicking: tags.iter().map(|&tag| tag.to_owned()).collect(),
            ..Self::new()
        }
    }

    /// A handle to the ordered tag log (shared with the runner so a test reads it
    /// after the supervisor consumed the runner).
    #[must_use]
    pub fn log(&self) -> Arc<Mutex<Vec<String>>> {
        Arc::clone(&self.seen)
    }

    /// A handle to the ordered per-run sandbox log.
    #[must_use]
    pub fn sandbox_log(&self) -> Arc<Mutex<Vec<SandboxStack>>> {
        Arc::clone(&self.sandboxes)
    }

    /// Builds a body tagged `tag` (a `$` line whose text is the tag): the runner reads
    /// the tag back from the body so a test can label each lifecycle block and later
    /// assert the order they ran in.
    #[must_use]
    pub fn body(tag: &str) -> Body {
        shell_body(tag)
    }

    fn record(&self, base: &RunContext, body: &Body) -> Signal {
        // An empty body (default init/cleanup) is an un-tagged no-op: record
        // nothing and proceed, so the default service behaves as before.
        let Some(tag) = shell_line(body).map(str::to_owned) else {
            return Signal::Proceed;
        };
        lock(&self.seen).push(tag.clone());
        lock(&self.sandboxes).push(base.sandbox.clone());
        assert!(!self.panicking.contains(&tag), "scripted panic in {tag}");
        // `faulting_once` is drained on its tag's first run, so a re-arm sees it succeed.
        if self.faulting.contains(&tag) || lock(&self.faulting_once).remove(&tag) {
            Signal::Fault(format!("scripted fault in {tag}"))
        } else {
            Signal::Proceed
        }
    }
}

impl Default for RecordingRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl StepsRunner for RecordingRunner {
    fn run_once(&self, base: &RunContext) -> Signal {
        self.record(base, &Self::body("run"))
    }

    fn run_body(&self, base: &RunContext, body: &Body) -> Signal {
        self.record(base, body)
    }
}

/// The shared [`StepsRunner`] double: it replays a scripted queue of [`Signal`]s and
/// records every [`RunContext`] it was handed, so a trigger/drive test can assert both
/// what the body *returned* and what the run was *given* (working dir, scratch dir,
/// env, thread, seams).
///
/// It is deliberately **passive** — it never runs anything, never blocks, and never
/// looks at a clock — so it introduces no timing coupling into a test that sequences
/// with barriers. A double that has to *act* during its run (run re-entrantly, seed a
/// board, destroy the working dir) stays local to its test with a comment saying so.
///
/// Three shapes fold into this one type:
///
/// - **scripted signals** — [`new`](Self::new)/[`proceeding`](Self::proceeding): each
///   run pops the next [`Signal`], and an exhausted script proceeds forever.
/// - **crafted facts** — [`with_facts`](Self::with_facts): the drive loop's
///   [`run_once_facts`](StepsRunner::run_once_facts) returns them verbatim, which is
///   how a test drives the terminal lifecycle dispatch off a known aggregate.
/// - **a panicking body** — [`panicking`](Self::panicking): it samples
///   [`recover::recovering`](crate::recover::recovering) *before* it unwinds, so a test
///   can prove the body ran inside a `RecoveryScope`.
#[derive(Debug)]
pub struct ScriptRunner {
    /// Replayed one per run; an exhausted script yields [`Signal::Proceed`].
    signals: Mutex<VecDeque<Signal>>,
    /// Every context handed to a run, in call order.
    seen: Mutex<Vec<RunContext>>,
    /// `Some` ⇒ [`StepsRunner::run_once_facts`] returns these verbatim.
    facts: Option<RunFacts>,
    /// `Some` ⇒ each run panics with this message instead of returning.
    panic: Option<String>,
    /// Whether the last run ran inside a panic `RecoveryScope`, sampled **on the
    /// running thread** immediately before the panic (it is a thread-local, so it
    /// cannot be read afterwards from the test's thread). Always sampled — the store
    /// is free, and the accessor simply goes unread for a non-panicking runner.
    recovering_at_run: AtomicBool,
}

impl ScriptRunner {
    /// A runner replaying `signals`, one per run, then proceeding forever.
    pub fn new(signals: impl IntoIterator<Item = Signal>) -> Self {
        Self {
            signals: Mutex::new(signals.into_iter().collect()),
            seen: Mutex::new(Vec::new()),
            facts: None,
            panic: None,
            recovering_at_run: AtomicBool::new(false),
        }
    }

    /// A runner whose every run proceeds cleanly.
    #[must_use]
    pub fn proceeding() -> Self {
        Self::new([])
    }

    /// A runner whose [`StepsRunner::run_once_facts`] returns `facts` verbatim — the
    /// value the vendor drive loops thread to the terminal lifecycle dispatch.
    #[must_use]
    pub fn with_facts(facts: RunFacts) -> Self {
        Self {
            facts: Some(facts),
            ..Self::new([])
        }
    }

    /// A runner whose every run panics with `msg`, modelling a unit body that blows
    /// up mid-run. Read [`recovering_at_run`](Self::recovering_at_run) afterwards to
    /// prove it ran under a `RecoveryScope`.
    pub fn panicking(msg: impl Into<String>) -> Self {
        Self {
            panic: Some(msg.into()),
            ..Self::new([])
        }
    }

    /// Every context handed to a run, in call order.
    pub fn seen(&self) -> Vec<RunContext> {
        lock(&self.seen).clone()
    }

    /// How many runs the runner was asked for.
    pub fn runs(&self) -> usize {
        lock(&self.seen).len()
    }

    /// Whether the most recent run ran inside a panic `RecoveryScope`.
    pub fn recovering_at_run(&self) -> bool {
        self.recovering_at_run.load(Ordering::SeqCst)
    }
}

impl Default for ScriptRunner {
    fn default() -> Self {
        Self::proceeding()
    }
}

impl StepsRunner for ScriptRunner {
    fn run_once(&self, base: &RunContext) -> Signal {
        lock(&self.seen).push(base.clone());
        if let Some(msg) = &self.panic {
            // Sampled on *this* thread, before unwinding: `recovering()` is a
            // thread-local, so the flag is the only way the test can read it back.
            self.recovering_at_run
                .store(crate::recover::recovering(), Ordering::SeqCst);
            panic!("{msg}");
        }
        if let Some(facts) = &self.facts {
            return facts.outcome.clone();
        }
        lock(&self.signals).pop_front().unwrap_or(Signal::Proceed)
    }

    fn run_once_facts(&self, base: &RunContext) -> RunFacts {
        match &self.facts {
            // Crafted facts are returned verbatim: no context recorded, no scripted
            // signal consumed — the runner *is* the facts fixture.
            Some(facts) => facts.clone(),
            // Otherwise fall through to the trait default (`RunFacts::of(run_once(..))`),
            // which does record the context and does pop one signal, exactly as a
            // plain `run_once` caller would.
            None => RunFacts::of(self.run_once(base)),
        }
    }

    fn run_body(&self, base: &RunContext, body: &Body) -> Signal {
        // An empty body (the default `init`/`cleanup`) is an immediate `Proceed`
        // (`step.rs`'s contract): nothing recorded, no scripted signal burned.
        if body.is_empty() {
            return Signal::Proceed;
        }
        self.run_once(base)
    }
}

/// One line a [`RecordingSink`] captured, with everything the [`LogSink`] seam
/// carries: which stream it came from, the **raw bytes** (so non-UTF-8 child output
/// is not laundered by the double), and the trace node the tagged entry stamped —
/// `None` for a plain [`LogSink::write_line`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorded {
    /// The stream the line arrived on.
    pub stream: LogStream,
    /// The fully-prefixed line, verbatim, trailing newline included.
    pub line: Vec<u8>,
    /// The trace node the line was tagged with, or `None` if it came in node-blind.
    pub node: Option<u64>,
}

/// The shared [`LogSink`] double: it records every line handed to it — the in-crate
/// stand-in for the tui crate's `ChannelLogSink` and the app crate's
/// `BroadcastLogSink`, which are the sinks production actually routes through.
///
/// It overrides [`write_line_tagged`](LogSink::write_line_tagged), so a line's trace
/// node survives into [`Recorded::node`] (ADR-0068). A test whose *subject* is the
/// trait's node-blind default forward must therefore keep a local sink that does
/// **not** override it — otherwise the shared double answers the question for it.
///
/// The accessors differ in what they preserve, which is the point: [`texts`](Self::texts)
/// keeps each line's trailing `\n` so a framing assertion still bites, while
/// [`trimmed`](Self::trimmed) drops it for the tests that assert on the text alone.
#[derive(Debug)]
pub struct RecordingSink {
    records: Mutex<Vec<Recorded>>,
}

impl RecordingSink {
    /// A fresh, empty sink.
    #[must_use]
    pub fn new() -> Self {
        Self {
            records: Mutex::new(Vec::new()),
        }
    }

    /// A fresh sink behind an `Arc`, for the common shape where the sink is installed
    /// on a context (`Arc::clone(&sink) as Arc<dyn LogSink>`) and read back after.
    #[must_use]
    pub fn shared() -> Arc<Self> {
        Arc::new(Self::new())
    }

    /// Every captured line, in call order, with stream and node intact.
    pub fn records(&self) -> Vec<Recorded> {
        lock(&self.records).clone()
    }

    /// Each captured `(stream, raw bytes)` pair, in call order.
    pub fn lines(&self) -> Vec<(LogStream, Vec<u8>)> {
        self.records()
            .into_iter()
            .map(|r| (r.stream, r.line))
            .collect()
    }

    /// Each captured `(stream, lossy text)` pair, verbatim — for the assertions that
    /// are about *which* stream a line arrived on as well as what it said.
    pub fn stream_texts(&self) -> Vec<(LogStream, String)> {
        self.records()
            .iter()
            .map(|r| (r.stream, String::from_utf8_lossy(&r.line).into_owned()))
            .collect()
    }

    /// Each captured line as lossy UTF-8, **verbatim** — trailing newline kept.
    pub fn texts(&self) -> Vec<String> {
        self.records()
            .iter()
            .map(|r| String::from_utf8_lossy(&r.line).into_owned())
            .collect()
    }

    /// Each captured line as lossy UTF-8 with its trailing whitespace trimmed.
    pub fn trimmed(&self) -> Vec<String> {
        self.texts()
            .iter()
            .map(|l| l.trim_end().to_owned())
            .collect()
    }

    /// Every captured line concatenated, verbatim — the whole capture as one string.
    pub fn text(&self) -> String {
        self.texts().concat()
    }

    /// Each captured `(node, raw bytes)` pair, in call order — the tagged view.
    pub fn tagged(&self) -> Vec<(Option<u64>, Vec<u8>)> {
        self.records()
            .into_iter()
            .map(|r| (r.node, r.line))
            .collect()
    }

    /// Whether any captured line contains `needle`.
    pub fn saw(&self, needle: &str) -> bool {
        self.texts().iter().any(|l| l.contains(needle))
    }
}

impl Default for RecordingSink {
    fn default() -> Self {
        Self::new()
    }
}

impl LogSink for RecordingSink {
    fn write_line(&self, stream: LogStream, line: &[u8]) {
        lock(&self.records).push(Recorded {
            stream,
            line: line.to_vec(),
            node: None,
        });
    }

    fn write_line_tagged(&self, stream: LogStream, line: &[u8], node: Option<u64>) {
        lock(&self.records).push(Recorded {
            stream,
            line: line.to_vec(),
            node,
        });
    }
}

/// A [`Reporter`] double recording every observed event as a tagged string, in
/// call order (ADR-0024) — so a supervisor/interp test can assert the
/// `service_armed → run_started → step_entered* → run_ok/run_failed` sequence.
/// `Mutex`-backed and shared via [`RecordingReporter::events`] so a test reads the
/// log after the supervisor has consumed the service.
///
/// ## Three events are inert by default
///
/// `service_stopping` and `service_next_run` are **not** recorded unless a test asks
/// for them by name ([`recording_stopping`](Self::recording_stopping),
/// [`recording_next_run`](Self::recording_next_run)), and `agent_finished` never is.
/// Each fires on a path the exact-match vectors span — a drain, every beat of a drive
/// loop, every `run_agent` — so recording them by default would splice entries into ~30
/// assertions that name the whole sequence. Opting in is per-recorder, so the test that
/// *is* about the drain edge gets it and nobody else pays.
#[derive(Debug, Default)]
pub struct RecordingReporter {
    events: Arc<Mutex<Vec<String>>>,
    /// Notified on every recorded event, so [`Self::wait_for`] is a rendezvous
    /// rather than a poll — the shape that keeps a control-sequencing test free of
    /// `sleep`.
    recorded: Condvar,
    /// The raw `remaining` of each `service_next_run`, kept alongside its tag so a
    /// countdown test can assert the values rather than their presence. Only pushed
    /// when [`Self::recording_next_run`] opted in.
    next_runs: Mutex<Vec<Option<Duration>>>,
    record_stopping: bool,
    record_next_run: bool,
    record_items: bool,
    /// The reason `reload_requested` refuses with, set by [`Self::refusing_reload`].
    refuse_reload: Option<String>,
    /// The reason `quit_requested` refuses with, set by [`Self::refusing_quit`].
    refuse_quit: Option<String>,
    /// The lines `read_line` answers with, in order, set by [`Self::typing`]; once they
    /// run out it is end of input.
    typed: Mutex<VecDeque<String>>,
    /// What `daemon_call` answers, in order, set by [`Self::answering`]; once they run out
    /// each call is `nil`.
    answers: Mutex<VecDeque<DaemonReply>>,
    /// The machine's name in the organization it joined, set by [`Self::joined_as`]; `None`
    /// for one that has joined none.
    machine: Option<String>,
}

impl RecordingReporter {
    /// A fresh recorder.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A fresh recorder behind an `Arc`, the shape a trigger test installs on a
    /// [`ReportHandle`] and reads back after (see [`Self::handle`]).
    #[must_use]
    pub fn shared() -> Arc<Self> {
        Arc::new(Self::new())
    }

    /// Also record `stopping:{service}` — the graceful-drain edge. Off by default
    /// because the drain emits it *before* the joiner posts `paused`, which would
    /// splice an entry into the drain-spanning exact-match vectors.
    #[must_use]
    pub fn recording_stopping(mut self) -> Self {
        self.record_stopping = true;
        self
    }

    /// Also record `run_item:{service}:{id}`, the item a run claimed. Off by default because a
    /// tracker's every run emits it, which would splice an entry into the vectors of the drive
    /// tests that run one.
    #[must_use]
    pub fn recording_items(mut self) -> Self {
        self.record_items = true;
        self
    }

    /// Also record the next-run countdown, two ways: the tag
    /// `next_run:{service}:{some|none}` (presence, for a jittered instant nobody can
    /// pin) and the raw `remaining` on [`Self::next_runs`] (the value, for a test
    /// that *is* about the countdown). Off by default because a drive loop emits it
    /// every beat, which would flood every supervisor vector.
    #[must_use]
    pub fn recording_next_run(mut self) -> Self {
        self.record_next_run = true;
        self
    }

    /// Refuses every `reload_requested` with `reason`, as a quitting daemon does; the
    /// request is still recorded.
    #[must_use]
    pub fn refusing_reload(mut self, reason: &str) -> Self {
        self.refuse_reload = Some(reason.to_owned());
        self
    }

    /// Refuses every `quit_requested` with `reason`, as a script's reporter does with no
    /// daemon to ask; the request is still recorded.
    #[must_use]
    pub fn refusing_quit(mut self, reason: &str) -> Self {
        self.refuse_quit = Some(reason.to_owned());
        self
    }

    /// Answers `read_line` with `lines`, one per call, then end of input, as a user
    /// typing them and then Ctrl-D would; the request is still recorded.
    #[must_use]
    pub fn typing(self, lines: &[&str]) -> Self {
        *lock(&self.typed) = lines.iter().map(ToString::to_string).collect();
        self
    }

    /// Answers `daemon_call` with `replies`, one per call, then `nil`, as a daemon reached
    /// over its control endpoint would; each request is still recorded.
    #[must_use]
    pub fn answering(self, replies: impl IntoIterator<Item = DaemonReply>) -> Self {
        *lock(&self.answers) = replies.into_iter().collect();
        self
    }

    /// Answers `machine` with `machine`, as the reporter of a daemon joined to an organization
    /// under that name does.
    #[must_use]
    pub fn joined_as(mut self, machine: &str) -> Self {
        self.machine = Some(machine.to_owned());
        self
    }

    /// A handle to the ordered event log, shared with the recorder.
    pub fn events(&self) -> Arc<Mutex<Vec<String>>> {
        Arc::clone(&self.events)
    }

    /// A [`ReportHandle`] bound to `service` that forwards into this recorder.
    pub fn handle(self: &Arc<Self>, service: &str) -> ReportHandle {
        ReportHandle::new(Arc::clone(self) as Arc<dyn Reporter>, service)
    }

    /// A snapshot of the ordered event log.
    pub fn snapshot(&self) -> Vec<String> {
        lock(&self.events).clone()
    }

    /// Whether any recorded event starts with `prefix` (e.g. `service_error:`).
    pub fn saw(&self, prefix: &str) -> bool {
        self.snapshot().iter().any(|e| e.starts_with(prefix))
    }

    /// The `remaining` of each recorded `service_next_run`, in call order — empty
    /// unless [`Self::recording_next_run`] opted in.
    pub fn next_runs(&self) -> Vec<Option<Duration>> {
        lock(&self.next_runs).clone()
    }

    /// Blocks until some recorded event starts with `prefix`, giving up after
    /// `within`. Returns whether the edge arrived.
    ///
    /// A rendezvous on the recorder's condvar, never a poll: it returns the instant
    /// the emitting thread records the event. The deadline is not a timing
    /// assumption — a passing run never reaches it — it is what makes a *missing*
    /// edge a failure instead of a wedged suite.
    pub fn wait_for(&self, prefix: &str, within: Duration) -> bool {
        let expiry = Instant::now() + within;
        let mut events = lock(&self.events);
        loop {
            if events.iter().any(|e| e.starts_with(prefix)) {
                return true;
            }
            let left = expiry.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            events = self
                .recorded
                .wait_timeout(events, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// Records one event and wakes every [`Self::wait_for`] waiter.
    fn push(&self, event: String) {
        lock(&self.events).push(event);
        self.recorded.notify_all();
    }
}

impl Reporter for RecordingReporter {
    fn service_armed(&self, service: &str) {
        self.push(format!("armed:{service}"));
    }
    fn service_paused(&self, service: &str, paused: bool) {
        self.push(format!("paused:{service}:{paused}"));
    }
    fn service_stopping(&self, service: &str) {
        // Inert unless `recording_stopping()` opted in: a graceful drain flips
        // `Running → Stopping` and emits this before the joiner posts `paused`, so
        // recording it by default would splice a `stopping:svc` entry into the
        // drain-spanning exact-match vectors the supervisor tests assert.
        if self.record_stopping {
            self.push(format!("stopping:{service}"));
        }
    }
    fn restart_after_run(&self, service: &str) {
        // Recorded unconditionally: only an `Adopt` landing mid-run emits it, so it cannot
        // splice into an exact-match vector no reload test owns.
        self.push(format!("restart_after_run:{service}"));
    }
    fn queue_waiting(&self, service: &str, queue: &str) {
        // Recorded unconditionally, unlike `stopping`/`agent_finished`: it fires only
        // when a run genuinely parks on a **contended** lane, so it cannot splice into
        // an exact-match vector no lane test owns.
        self.push(format!("queued:{service}:{queue}"));
    }
    fn queue_waiting_to_poll(&self, service: &str, queue: &str) {
        // Recorded apart from `queue_waiting`, rather than through the default, so a test can
        // tell the beat's pre-poll wait from a due run's.
        self.push(format!("queued_to_poll:{service}:{queue}"));
    }
    fn run_queue_waiting(&self, service: &str, queue: &str) {
        // Recorded unconditionally, like `queue_waiting`: the pair fires only when a
        // `with queue(…)` block genuinely parks on a contended lane.
        self.push(format!("run_queued:{service}:{queue}"));
    }
    fn run_queue_entered(&self, service: &str) {
        self.push(format!("run_queue_entered:{service}"));
    }
    fn check_started(&self, service: &str) {
        // Recorded unconditionally, like `queue_waiting`: the pair fires on every beat of
        // a poller — an *uncontended* one included — but only ever from a unit-driven
        // trigger's `drive_poll_loop`, so it still cannot splice into the exact-match vector
        // of any other trigger.
        self.push(format!("checking:{service}"));
    }
    fn check_finished(&self, service: &str) {
        self.push(format!("check_done:{service}"));
    }
    fn run_started(&self, service: &str) {
        self.push(format!("run_started:{service}"));
    }
    fn run_item(&self, service: &str, item: &Item) {
        if self.record_items {
            self.push(format!("run_item:{service}:{}", item.id));
        }
    }
    fn step_entered(&self, service: &str, breadcrumb: &str) {
        self.push(format!("step:{service}:{breadcrumb}"));
    }
    fn run_ok(&self, service: &str, _elapsed: Duration) {
        // Supervisor tests assert event order/identity by name only; the
        // engine-measured `elapsed` is irrelevant to them, so it is ignored. A test
        // whose subject *is* the forwarded payload keeps a local recorder.
        self.push(format!("run_ok:{service}"));
    }
    fn run_failed(&self, service: &str, reason: &str, _elapsed: Duration) {
        self.push(format!("run_failed:{service}:{reason}"));
    }
    fn run_parked(&self, service: &str, _elapsed: Duration) {
        self.push(format!("run_parked:{service}"));
    }
    fn run_stopped(&self, service: &str, _elapsed: Duration) {
        self.push(format!("run_stopped:{service}"));
    }
    fn agent_finished(
        &self,
        _service: &str,
        _turns: Option<u32>,
        _tokens: Option<u64>,
        _cost: Option<f64>,
    ) {
        // Inert: a `run_agent` emits this on every Finished, so recording it would
        // inject a spurious event into the exact-match vectors. The usage fold is
        // covered by the tui model tests, not these.
    }
    fn service_error(&self, service: &str, reason: &str) {
        self.push(format!("service_error:{service}:{reason}"));
    }
    fn service_crashed(&self, service: &str, reason: &str) {
        self.push(format!("crashed:{service}:{reason}"));
    }
    fn service_abandoned(&self, service: &str, reason: &str) {
        // Emitted only on a manual `Force`, never on a drain, so recording it does not
        // perturb the drain-spanning exact-match vectors.
        self.push(format!("abandoned:{service}:{reason}"));
    }
    fn quit_requested(&self, service: &str) -> Result<(), String> {
        // Emitted only on the `afkd_quit` step, never on a drain, so recording
        // it does not perturb the drain-spanning exact-match vectors.
        self.push(format!("quit_requested:{service}"));
        self.refuse_quit.clone().map_or(Ok(()), Err)
    }
    fn reload_requested(&self, service: &str) -> Result<(), String> {
        // Emitted only on the `afkd_reload` step, never on a drain, so recording
        // it does not perturb the drain-spanning exact-match vectors.
        self.push(format!("reload_requested:{service}"));
        self.refuse_reload.clone().map_or(Ok(()), Err)
    }
    fn queue_capacity_requested(&self, service: &str, queue: &str, capacity: usize) {
        // Emitted only on the `afkd_queue` step, never on a drain, so recording it does
        // not perturb the drain-spanning exact-match vectors.
        self.push(format!(
            "queue_capacity_requested:{service}:{queue}:{capacity}"
        ));
    }
    fn read_line(&self, service: &str, prompt: &str, _stop: &StopToken) -> Option<String> {
        // Emitted only on a body's `io.read_line`, never on a drain.
        self.push(format!("read_line:{service}:{prompt}"));
        lock(&self.typed).pop_front()
    }
    fn daemon_call(
        &self,
        service: &str,
        target: DaemonTarget<'_>,
        request: &DaemonRequest,
        _stop: &StopToken,
    ) -> DaemonReply {
        // Emitted only on a detached run's `afkd.*` call, never on a drain.
        self.push(format!("daemon_call:{service}:{target:?}:{request:?}"));
        lock(&self.answers).pop_front().unwrap_or(Ok(None))
    }
    fn machine(&self, _service: &str) -> Option<String> {
        // Not recorded: every run passed its `run` asks, which would splice an entry into the
        // vectors of every test that runs one.
        self.machine.clone()
    }
    fn service_next_run(&self, service: &str, remaining: Option<Duration>) {
        // Inert unless `recording_next_run()` opted in: a drive loop emits this every
        // beat. The tag buckets to presence (the instant is jittered, so `some`/`none`
        // is all a probe can pin); the raw value lands on `next_runs()` for the tests
        // that assert the countdown itself.
        if self.record_next_run {
            let bucket = if remaining.is_some() { "some" } else { "none" };
            self.push(format!("next_run:{service}:{bucket}"));
            lock(&self.next_runs).push(remaining);
        }
    }
}

/// A body of `stmts`, hand-built so no test needs a loaded program: a slot written in
/// `daemon.afk` at line 1, taking no parameters and passed no run.
#[must_use]
pub fn code_body(stmts: Vec<ir::Stmt>) -> Body {
    Body::new(Some(Arc::new(ir::Code {
        file: PathBuf::from("daemon.afk"),
        name: "main".to_owned(),
        line: 1,
        params: Vec::new(),
        slot_params: Vec::new(),
        passed_run: false,
        body: ir::Block { stmts },
    })))
}

/// The `$` line `cmd`, verbatim, at line 1.
#[must_use]
pub fn shell_stmt(cmd: &str) -> ir::Stmt {
    stmt(ir::StmtKind::Shell(ir::ShellLine::new(vec![
        ir::ShellPart::Text(cmd.to_owned()),
    ])))
}

/// A body of the one `$` line `cmd`.
#[must_use]
pub fn shell_body(cmd: &str) -> Body {
    code_body(vec![shell_stmt(cmd)])
}

/// The command line of a [`shell_body`], read back: its first plain `$` line, or `None`
/// for an empty body or one with none.
#[must_use]
pub fn shell_line(body: &Body) -> Option<&str> {
    shell_lines(body).into_iter().next()
}

/// Every plain `$` line of `body`'s top-level statements, in order — the multi-line sibling
/// of [`shell_line`].
#[must_use]
pub fn shell_lines(body: &Body) -> Vec<&str> {
    let stmts = body.code().map_or(&[][..], |code| &code.body.stmts);
    stmts
        .iter()
        .filter_map(|stmt| match &stmt.kind {
            ir::StmtKind::Shell(line) => match line.parts.as_slice() {
                [ir::ShellPart::Text(cmd)] => Some(cmd.as_str()),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// The std call `ns.name(args)` as a statement, its value dropped.
#[must_use]
pub fn call_stmt(ns: &'static str, name: &'static str, args: Vec<ir::Arg>) -> ir::Stmt {
    stmt(ir::StmtKind::Expr(ir::Expr::Call {
        callee: ir::Callee::Std { ns: Some(ns), name },
        args,
    }))
}

/// The send `agent(prompt)` as a statement, its reply dropped.
#[must_use]
pub fn send_stmt(agent: &str, prompt: &str) -> ir::Stmt {
    stmt(ir::StmtKind::Expr(ir::Expr::Send {
        agent: Box::new(ir::Expr::Def(ir::DefRef {
            kind: DefKind::Agent,
            identity: agent.to_owned(),
        })),
        prompt: Box::new(ir::Expr::Value(Value::Str(prompt.to_owned()))),
        settings: Vec::new(),
        tools: None,
        reply: ir::SendReply::Text,
    }))
}

/// `with git.worktree(rev) { body }`.
#[must_use]
pub fn worktree_stmt(rev: &str, body: Vec<ir::Stmt>) -> ir::Stmt {
    stmt(ir::StmtKind::With {
        scope: ir::Expr::Call {
            callee: ir::Callee::Std {
                ns: Some("git"),
                name: "worktree",
            },
            args: vec![ir::Arg {
                name: None,
                mutable: false,
                value: ir::Expr::Value(Value::Str(rev.to_owned())),
            }],
        },
        body: ir::Block { stmts: body },
    })
}

/// `with queue(lane) { body }`.
#[must_use]
pub fn queue_stmt(lane: &str, body: Vec<ir::Stmt>) -> ir::Stmt {
    stmt(ir::StmtKind::With {
        scope: ir::Expr::Call {
            callee: ir::Callee::Std {
                ns: None,
                name: "queue",
            },
            args: vec![ir::Arg {
                name: None,
                mutable: false,
                value: ir::Expr::Def(ir::DefRef {
                    kind: DefKind::Queue,
                    identity: lane.to_owned(),
                }),
            }],
        },
        body: ir::Block { stmts: body },
    })
}

/// `with fs.lock(path) { body }`.
#[must_use]
pub fn lock_stmt(path: &str, body: Vec<ir::Stmt>) -> ir::Stmt {
    stmt(ir::StmtKind::With {
        scope: ir::Expr::Call {
            callee: ir::Callee::Std {
                ns: Some("fs"),
                name: "lock",
            },
            args: vec![ir::Arg {
                name: None,
                mutable: false,
                value: ir::Expr::Value(Value::Str(path.to_owned())),
            }],
        },
        body: ir::Block { stmts: body },
    })
}

/// A statement of `kind` at line 1.
fn stmt(kind: ir::StmtKind) -> ir::Stmt {
    ir::Stmt { kind, line: 1 }
}

/// Builds a minimal [`Agent`] shell named `name` for interpreter tests: a generic
/// test worker kind, the default deadline, and no vendor settings.
#[must_use]
pub fn agent(name: &str) -> Agent {
    Agent {
        name: name.to_owned(),
        configuration: None,
        namespace: String::new(),
        line: 1,
        file: PathBuf::new(),
        worker_kind: "test-worker".into(),
        timeout: Dur::from_secs(3600),
        skills: Vec::new(),
        settings: SettingsTree::default(),
        plugin_settings: Vec::new(),
        reply: None,
        tools: Vec::new(),
        declared: None,
    }
}

/// How long a test double holds a reader or a wait back on a condition the test sets up,
/// before it goes on anyway, so a wrong test fails its assertions rather than hangs.
pub const HOLD_BOUND: Duration = Duration::from_secs(10);

/// A condition a test double holds back on until it holds.
pub type Gate = Arc<dyn Fn() -> bool + Send + Sync>;

/// A [`ToolHost`] double: each open hands out a listener whose first accept is one
/// connection reading the scripted lines, then none, and every connection writes into one
/// shared recording. It counts its opens. A script line `#gate` is not read: the connection
/// holds back there until the host's gate holds, at most [`HOLD_BOUND`].
#[derive(Default)]
pub struct FakeToolHost {
    /// The lines each connection reads, one a line.
    script: Vec<String>,
    /// What a `#gate` line waits for; one with no gate goes straight on.
    gate: Option<Gate>,
    /// What every connection wrote, in order.
    written: Arc<Mutex<Vec<u8>>>,
    opens: AtomicUsize,
    /// How many of the listeners it opened are alive, which it [`holds`](ToolHost::holds)
    /// its dir for.
    live: Arc<AtomicUsize>,
}

/// The mount dir of every server a [`FakeToolHost`] opens.
pub const FAKE_TOOLS_DIR: &str = "/tmp/afkd-tools-fake";

impl std::fmt::Debug for FakeToolHost {
    /// Prints the script and the count of opens, with no gate.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeToolHost")
            .field("script", &self.script)
            .field("opens", &self.opens)
            .finish_non_exhaustive()
    }
}

impl FakeToolHost {
    /// A host whose every connection reads `script`, one JSON-RPC message a line.
    #[must_use]
    pub fn new<S: Into<String>>(script: impl IntoIterator<Item = S>) -> Self {
        Self {
            script: script.into_iter().map(Into::into).collect(),
            ..Self::default()
        }
    }

    /// This host with `gate` as what each `#gate` line of its script waits for.
    #[must_use]
    pub fn with_gate(mut self, gate: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        self.gate = Some(Arc::new(gate));
        self
    }

    /// How many servers were opened.
    pub fn opens(&self) -> usize {
        self.opens.load(Ordering::SeqCst)
    }

    /// Every line the connections wrote, in order.
    pub fn answers(&self) -> Vec<String> {
        String::from_utf8_lossy(&lock(&self.written))
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// Waits up to `bound` for a written line holding `needle`: whether one came.
    pub fn wait_for(&self, needle: &str, bound: Duration) -> bool {
        let deadline = Instant::now() + bound;
        loop {
            if self.answers().iter().any(|line| line.contains(needle)) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl ToolHost for FakeToolHost {
    fn open(&self) -> Result<Box<dyn ToolListener>, String> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        self.live.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(FakeToolListener {
            connection: Mutex::new(Some(GatedLines {
                lines: self.script.iter().cloned().collect(),
                line: io::Cursor::default(),
                gate: self.gate.clone(),
            })),
            written: Arc::clone(&self.written),
            live: Arc::clone(&self.live),
        }))
    }

    /// Holds [`FAKE_TOOLS_DIR`] while a listener it opened is alive.
    fn holds(&self, dir: &Path) -> bool {
        dir == Path::new(FAKE_TOOLS_DIR) && self.live.load(Ordering::SeqCst) > 0
    }
}

/// The listener a [`FakeToolHost`] opens.
struct FakeToolListener {
    /// The lines of its one connection, until it is accepted.
    connection: Mutex<Option<GatedLines>>,
    written: Arc<Mutex<Vec<u8>>>,
    /// The host's count of live listeners, which this one is one of until it drops.
    live: Arc<AtomicUsize>,
}

impl Drop for FakeToolListener {
    fn drop(&mut self) {
        self.live.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The bytes of a [`FakeToolHost`]'s script, one line at a time, held back at each `#gate`
/// line until the gate holds.
struct GatedLines {
    /// The lines not read yet.
    lines: VecDeque<String>,
    /// What is left of the line being read, its newline included.
    line: io::Cursor<Vec<u8>>,
    gate: Option<Gate>,
}

impl io::Read for GatedLines {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let read = io::Read::read(&mut self.line, buf)?;
            if read > 0 || buf.is_empty() {
                return Ok(read);
            }
            let Some(line) = self.lines.pop_front() else {
                return Ok(0);
            };
            if line == "#gate" {
                if let Some(gate) = &self.gate {
                    let deadline = Instant::now() + HOLD_BOUND;
                    while !gate() && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                }
                continue;
            }
            self.line = io::Cursor::new(format!("{line}\n").into_bytes());
        }
    }
}

impl ToolListener for FakeToolListener {
    fn mount(&self) -> ToolMount {
        ToolMount {
            command: PathBuf::from("/usr/local/bin/afkd"),
            args: vec!["tool-proxy".to_owned(), "/tmp/afkd-tools-fake/s".to_owned()],
            dir: PathBuf::from(FAKE_TOOLS_DIR),
            read_only: vec![PathBuf::from("/usr/local/bin/afkd")],
        }
    }

    fn accept(&self, wait: Duration) -> io::Result<Option<ToolConnection>> {
        let Some(lines) = lock(&self.connection).take() else {
            std::thread::sleep(wait);
            return Ok(None);
        };
        Ok(Some(ToolConnection {
            lines: Box::new(io::BufReader::new(lines)),
            answers: Box::new(SharedWriter(Arc::clone(&self.written))),
            close: Box::new(|| {}),
        }))
    }
}

/// A writer appending to a shared buffer.
struct SharedWriter(Arc<Mutex<Vec<u8>>>);

impl io::Write for SharedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        lock(&self.0).extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// claude's and codex's manifest texts, read from their crates: the engine links neither
/// crate, so it reads their files.
pub const AGENT_MANIFESTS: [&str; 2] = [
    include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../claude/afkd-plugin.toml"
    )),
    include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../codex/afkd-plugin.toml"
    )),
];

/// claude's and codex's declarations, read from [`AGENT_MANIFESTS`]: the agent kinds a test's
/// load knows.
///
/// # Panics
///
/// When a manifest does not read, which its own crate's tests would catch first.
#[must_use]
pub fn agents() -> &'static [afkd_lang::AgentDecl] {
    static AGENTS: std::sync::LazyLock<Vec<afkd_lang::AgentDecl>> =
        std::sync::LazyLock::new(|| {
            AGENT_MANIFESTS
                .into_iter()
                .map(|text| {
                    afkd_lang::manifest::read_agent(text)
                        .unwrap_or_else(|problem| panic!("an agent manifest {problem}"))
                })
                .collect()
        });
    &AGENTS
}
