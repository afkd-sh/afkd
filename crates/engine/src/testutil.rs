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
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::clock::{Clock, WaitOutcome};
use crate::command::{CommandOutcome, CommandRunner, CommandStatus, ShellOutcome, ShellRequest};
use crate::context::RunContext;
use crate::filesystem::FileSystem;
use crate::fswatch::{FsWatch, PathEvent, WatchOutcome};
use crate::interrupt::{Interrupt, SignalSource};
use crate::log::{LogSink, LogStream};
use crate::process::ProcessGroups;
use crate::report::{ReportHandle, Reporter};
use crate::signal::Signal;
use crate::step::{Body, RunFacts, StepsRunner};
use crate::sync::{lock, StopToken};
use crate::wallclock::{CivilTime, UnixClock, UnixTime, WallClock, Weekday};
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

/// Block on `woken` until `arrived` reports true, panicking with `what` if the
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
            .unwrap_or_else(|p| p.into_inner())
            .0;
    }
}

/// A one-way latch a double flips as it enters a blocking arm, so the owning test
/// can **block until** the other thread has provably got there — the positive
/// handshake that replaces "sleep a bit and hope".
///
/// Cloning shares the latch, so a double keeps one half and hands the test the other.
#[derive(Clone, Default)]
pub struct Handshake(Arc<(Mutex<bool>, Condvar)>);

impl Handshake {
    /// An un-flipped latch.
    pub fn new() -> Self {
        Self::default()
    }

    /// Flip the latch and wake every waiter — called by the double on the way in.
    fn signal(&self) {
        let (flag, woken) = &*self.0;
        *lock(flag) = true;
        woken.notify_all();
    }

    /// Block until the latch is flipped (returning at once if it already is).
    pub fn wait(&self) {
        let (flag, woken) = &*self.0;
        block_until(
            lock(flag),
            woken,
            |set| *set,
            |_| "the double never entered its blocking arm".to_string(),
        );
    }
}

/// A monotonically-rising tally a double bumps at a point of interest, which a test
/// can **block on** reaching a count. Where [`Handshake`] answers "has it got there
/// yet", this answers "has it got there *again*" — the shape needed to order a
/// re-park after a wake.
#[derive(Default)]
pub struct Counter {
    count: Mutex<usize>,
    changed: Condvar,
}

impl Counter {
    /// Record one more arrival and wake every waiter.
    fn bump(&self) {
        let mut count = lock(&self.count);
        *count += 1;
        self.changed.notify_all();
    }

    /// Block until the tally has reached at least `n`.
    fn await_at_least(&self, n: usize) {
        block_until(
            lock(&self.count),
            &self.changed,
            |count| *count >= n,
            |count| format!("waited for {n} arrival(s), saw {count}"),
        );
    }
}

/// An in-memory [`FileSystem`]: existence, contents, and recorded mutations.
///
/// Interior mutability is behind a `Mutex` (not a `RefCell`) so the mock is
/// `Sync` — an `in_parallel` branch borrows the interpreter's seams across scoped
/// threads (ADR-0009 §4), so every seam (real or fake) must be `Sync`.
#[derive(Default)]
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
}

impl MockFs {
    /// An empty filesystem.
    pub fn new() -> Self {
        Self::default()
    }

    /// A filesystem whose [`FileSystem::link_skill`] always fails (records the
    /// attempt, returns an error) — for the non-fatal link-failure path.
    pub fn failing_links(mut self) -> Self {
        self.fail_links = true;
        self
    }

    /// Make `path` exist with `contents` (readable and present).
    pub fn put(&self, path: impl Into<PathBuf>, contents: impl Into<String>) {
        let path = path.into();
        lock(&self.present).insert(path.clone());
        lock(&self.contents).insert(path, contents.into());
    }

    /// Make `path` exist with no readable contents.
    pub fn touch(&self, path: impl Into<PathBuf>) {
        lock(&self.present).insert(path.into());
    }

    /// Make `path` exist as a directory (ADR-0033 §6) — the dir-seeding companion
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
}

/// A [`Worker`] that replays scripted outcomes in order — an exhausted one yields
/// [`WorkerError::MockExhausted`] — and records every task it was handed, so a test can
/// read back the prompt, working dir and run facts a send built.
/// `Mutex`-backed so it is `Sync`, as every seam must be. Each run can be made to take
/// real time ([`Self::set_dwell`]), so a test can see how many overlap
/// ([`Self::peak_in_flight`]) and act while one is running ([`Self::wait_for_runs`]).
#[derive(Default)]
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
    blank_fields: Mutex<BTreeMap<String, BTreeMap<String, afkd_lang::Value>>>,
}

impl RecordingWorker {
    /// A worker with no scripted outcomes (every `run` is
    /// [`WorkerError::MockExhausted`]).
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue an outcome for a later [`Worker::run`].
    pub fn push(&self, outcome: RunOutcome) {
        lock(&self.scripted).push_back(Ok(outcome));
    }

    /// Queue an error for a later [`Worker::run`].
    pub fn push_error(&self, error: WorkerError) {
        lock(&self.scripted).push_back(Err(error));
    }

    /// Every task handed to [`Worker::run`], in order.
    pub fn tasks(&self) -> Vec<WorkerTask> {
        lock(&self.tasks).clone()
    }

    /// Make each later [`Worker::run`] sleep `dwell` in real time once it has recorded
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
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        tasks.len() >= n
    }

    /// Give `worker_kind` the extra reply fields `fields`, each at the value a send of it
    /// that did not finish reads — what a plugin kind's worker declares from its manifest.
    pub fn set_blank_reply_fields(
        &self,
        worker_kind: &str,
        fields: BTreeMap<String, afkd_lang::Value>,
    ) {
        lock(&self.blank_fields).insert(worker_kind.to_string(), fields);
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

    fn blank_reply_fields(&self, worker_kind: &str) -> BTreeMap<String, afkd_lang::Value> {
        lock(&self.blank_fields)
            .get(worker_kind)
            .cloned()
            .unwrap_or_default()
    }
}

/// A [`CommandRunner`] that replays scripted statuses and records the (verbatim)
/// command lines it was asked to run. `Mutex`-backed so the mock
/// is `Sync` for the `in_parallel` scoped-thread fan-out (ADR-0009 §4).
#[derive(Default)]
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
    /// The environment additions (`ctx.extra_env`) each `run` call carried, in
    /// order — so a test can prove an env scope merged its bindings onto the
    /// spawn's context (ADR-0023) and dropped them after.
    extra_envs: Mutex<Vec<std::collections::BTreeMap<String, String>>>,
    /// Scripted outcomes a later `run_shell` returns; a clean silent exit once
    /// exhausted.
    shell_scripted: Mutex<VecDeque<ShellOutcome>>,
    /// Every `run_shell` call, in order, with the context it carried.
    shells: Mutex<Vec<ShellCall>>,
    /// The timeout each `run` call was given, in order.
    run_timeouts: Mutex<Vec<Option<Duration>>>,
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
    pub extra_env: std::collections::BTreeMap<String, String>,
}

impl MockCommands {
    /// A runner with no scripted statuses (defaults to success).
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue the status a later [`CommandRunner::run`] call returns, wrapped in a
    /// neutral [`CommandOutcome`] (zero duration, no output) — so the ~80 existing
    /// `push(CommandStatus::…)` call sites are unchanged after the seam widening.
    pub fn push(&self, status: CommandStatus) {
        lock(&self.scripted).push_back(CommandOutcome {
            status,
            ..CommandOutcome::ok()
        });
    }

    /// Queue a full [`CommandOutcome`] a later [`CommandRunner::run`] call returns —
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

    /// The environment additions each `run` call carried on its context, in call
    /// order (ADR-0023) — used to assert an `in_env` scope merged its bindings onto
    /// the spawn and left the surrounding context's env unchanged.
    pub fn extra_envs(&self) -> Vec<std::collections::BTreeMap<String, String>> {
        lock(&self.extra_envs).clone()
    }

    /// Queue the outcome a later [`CommandRunner::run_shell`] call returns.
    pub fn push_shell(&self, outcome: ShellOutcome) {
        lock(&self.shell_scripted).push_back(outcome);
    }

    /// The `run_shell` calls made, in order.
    pub fn shells(&self) -> Vec<ShellCall> {
        lock(&self.shells).clone()
    }
}

impl CommandRunner for MockCommands {
    fn run(&self, cmd: &str, timeout: Option<Duration>, ctx: &RunContext) -> CommandOutcome {
        lock(&self.seen).push(cmd.to_string());
        lock(&self.run_timeouts).push(timeout);
        lock(&self.sandbox_stacks).push(ctx.sandbox.0.clone());
        lock(&self.backing_stores).push(ctx.backing_store.clone());
        lock(&self.extra_envs).push(ctx.extra_env.clone());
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
}

/// A [`Worktrees`] double: succeeds (or fails) creation and records lifecycle.
/// `Mutex`-backed so the mock is `Sync` for the `in_parallel` fan-out.
#[derive(Default)]
pub struct MockWorktrees {
    fail: bool,
    /// The backing store the created copy carries (ADR-0015 §5/§6) — empty by
    /// default (the pre-Slice-2 shape); set via [`MockWorktrees::with_backing_store`]
    /// to prove the store reaches a worktree body's spawns.
    backing_store: crate::worktree::BackingStore,
    created: Mutex<Vec<String>>,
    torn_down: Mutex<Vec<Worktree>>,
}

impl MockWorktrees {
    /// A double whose `create` always succeeds.
    pub fn new() -> Self {
        Self::default()
    }

    /// A double whose `create` always fails.
    pub fn failing() -> Self {
        Self {
            fail: true,
            ..Self::default()
        }
    }

    /// A double whose created copies carry `backing_store` (ADR-0015 §5/§6), so a
    /// test can prove `in_worktree` stamps it onto the body's context.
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

    /// How many worktrees were torn down.
    pub fn teardown_count(&self) -> usize {
        lock(&self.torn_down).len()
    }
}

impl Worktrees for MockWorktrees {
    fn create(
        &self,
        from: &str,
        token: &crate::context::RunToken,
    ) -> Result<Worktree, WorktreeError> {
        if self.fail {
            return Err(WorktreeError::new(from, "mock failure"));
        }
        lock(&self.created).push(from.to_string());
        Ok(Worktree::new(
            format!("/wt/{}", token.as_str()),
            format!("run/{}", token.as_str()),
        )
        .with_backing_store(self.backing_store.clone()))
    }

    fn teardown(&self, worktree: Worktree) {
        lock(&self.torn_down).push(worktree);
    }
}

/// One scripted reply from [`FakeClock::wait`].
#[derive(Debug, Clone, Copy)]
pub enum Tick {
    /// Return [`WaitOutcome::Elapsed`].
    Elapsed,
    /// Return [`WaitOutcome::Interrupted`].
    Interrupted,
    /// Block until the stop token is flipped, then return
    /// [`WaitOutcome::Interrupted`] (a "running until graceful stop" service).
    UntilStop,
    /// Block ignoring the stop token (a service that never drains, to force the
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
/// This is the seam the flaky-deadlock fix turns on: the old `Tick::Park` leaked a
/// worker that could never terminate (and, on drain, a detached joiner blocked on
/// its `handle.join()`), so a `Tick::Park` test left permanently-blocked OS threads
/// behind that accumulated across the one-process test binary. A `ParkSwitch` makes
/// each such worker *releasable* while keeping it "never drains under the graceful
/// stop" (it still ignores the service stop token).
pub struct ParkSwitch {
    cancelled: Mutex<bool>,
    woken: Condvar,
    /// How many times a worker has parked on this switch — bumped **under the
    /// `cancelled` lock**, immediately before each `wait`, so a [`Self::poke`] that
    /// observed the bump cannot notify before the worker is inside the wait.
    waiters: Counter,
    /// How many times a parked worker has returned from its `wait` and re-evaluated
    /// its exit condition — the observable that makes "it woke, saw the flipped stop,
    /// and parked again anyway" a fact rather than an inference.
    wakes: Counter,
}

impl ParkSwitch {
    /// A fresh, un-cancelled switch.
    #[allow(clippy::new_ret_no_self)] // shared by a test and its clock(s), so always Arc-wrapped
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            cancelled: Mutex::new(false),
            woken: Condvar::new(),
            waiters: Counter::default(),
            wakes: Counter::default(),
        })
    }

    /// Release every worker parked on this switch: set the flag and wake all waiters.
    pub fn cancel(&self) {
        let mut cancelled = lock(&self.cancelled);
        *cancelled = true;
        self.woken.notify_all();
    }

    /// Wake every parked worker **without** cancelling — so a test can prove a worker
    /// re-evaluated its exit condition and chose to park again. Nothing in production
    /// does this; it exists to turn "it is still parked" into an observed re-park.
    pub fn poke(&self) {
        // Taking the lock first is what closes the race: a worker that has bumped
        // `waiters` still holds it until `wait` atomically releases it.
        let _cancelled = lock(&self.cancelled);
        self.woken.notify_all();
    }

    /// Block until at least `n` workers have parked on this switch.
    pub fn await_waiters(&self, n: usize) {
        self.waiters.await_at_least(n);
    }

    /// Block until parked workers have re-evaluated their exit condition at least
    /// `n` times (a [`Self::poke`] or a [`Self::cancel`] each cause one).
    pub fn await_wakes(&self, n: usize) {
        self.wakes.await_at_least(n);
    }

    /// Block until [`Self::cancel`] is called (returning at once if already
    /// cancelled) — where a [`Tick::Park`] worker waits instead of parking forever.
    fn wait_until_cancelled(&self) {
        let mut cancelled = lock(&self.cancelled);
        while !*cancelled {
            self.waiters.bump();
            cancelled = self
                .woken
                .wait(cancelled)
                .unwrap_or_else(|p| p.into_inner());
            self.wakes.bump();
        }
    }
}

/// A [`Clock`] that returns scripted [`Tick`]s. Exhausted scripts behave like
/// [`Tick::UntilStop`] so a loop never busy-spins past its script — or, for a drive
/// loop that exits on an interrupt rather than on the stop token, like
/// [`Tick::Interrupted`] (see [`FakeClock::interrupting`]).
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
    /// Flipped as a [`Tick::UntilStop`] wait enters its spin, so a test driving that
    /// arm from another thread can block until the wait is provably parked instead of
    /// sleeping a guess. Ignored by every other arm.
    entered: Handshake,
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
            entered: Handshake::new(),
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
        self.waits.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// The latch a [`Tick::UntilStop`] wait flips as it enters its spin — block on it
    /// to know the wait is parked before flipping the stop from another thread.
    pub fn entered(&self) -> Handshake {
        self.entered.clone()
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Instant {
        self.start
    }

    fn wait(&self, dur: Duration, stop: &StopToken) -> WaitOutcome {
        self.waits
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(dur);
        let tick = {
            let mut script = self.script.lock().unwrap_or_else(|p| p.into_inner());
            script.pop_front().unwrap_or(self.exhausted)
        };
        match tick {
            Tick::Elapsed => WaitOutcome::Elapsed,
            Tick::Interrupted => WaitOutcome::Interrupted,
            Tick::UntilStop => {
                self.entered.signal();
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
/// [`civil_now`]: WallClock::civil_now
pub struct FakeWallClock {
    times: Mutex<VecDeque<CivilTime>>,
    last: Mutex<CivilTime>,
    seen_tz: Mutex<Vec<String>>,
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
        });
        Self {
            times: Mutex::new(queue),
            last: Mutex::new(last),
            seen_tz: Mutex::new(Vec::new()),
        }
    }

    /// The zone names `civil_now` was asked for, in order — proof the schedule's
    /// `tz` was threaded through.
    pub fn seen_zones(&self) -> Vec<String> {
        lock(&self.seen_tz).clone()
    }
}

impl WallClock for FakeWallClock {
    fn civil_now(&self, tz: &str) -> CivilTime {
        lock(&self.seen_tz).push(tz.to_string());
        let mut times = lock(&self.times);
        match times.pop_front() {
            Some(t) => {
                *lock(&self.last) = t;
                t
            }
            None => *lock(&self.last),
        }
    }
}

/// A scripted [`UnixClock`]: one [`UnixTime`] per `unix_now` call, the last repeating
/// once the script runs dry. An empty script answers `2026-10-09T15:16:00+02:00`.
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
}

/// One scripted step a [`FakeFsWatch`] replays from a [`WatchScript`], modelling
/// what a real file-watch source would do on the next `next_events` call.
#[derive(Debug, Clone)]
enum WatchStep {
    /// Return this batch of raw events immediately.
    Events(Vec<PathEvent>),
    /// Block on the passed token until it is flipped, then return `Interrupted` —
    /// the "quiet window" case: in an armed wait the debounce timer flips the
    /// debounce-scoped child, so this returns `Interrupted` = "run".
    Quiet,
    /// Return `Interrupted` immediately — the stop-at-source case during an idle
    /// block (the real stop is already flipped).
    Interrupted,
    /// Flip the **real** run stop (captured on the first call), then block until the
    /// passed token is flipped (the cascade reaches the debounce child) and return
    /// `Interrupted` — a real shutdown arriving while armed.
    StopThenInterrupted,
    /// Return `Failed(reason)` immediately — the source could not start (an absent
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
/// arg can no longer be scraped for the run stop — flipping a child never cascades
/// back up to its parent, so the real stop must be injected here.
pub struct FakeFsWatch {
    steps: Mutex<VecDeque<WatchStep>>,
    run_stop: StopToken,
    /// Flipped as a blocking step ([`WatchStep::Quiet`]) parks, so a test delivering from
    /// another thread can prove the run arrived *during* the block.
    entered: Handshake,
}

/// A builder for a [`FakeFsWatch`]'s scripted [`WatchStep`] sequence — reads in test
/// order (`.events(..).quiet().interrupted()`), one step consumed per `next_events`.
#[derive(Default)]
pub struct WatchScript {
    steps: Vec<WatchStep>,
}

impl WatchScript {
    /// An empty script.
    pub fn new() -> Self {
        Self::default()
    }

    /// The next `next_events` returns this batch of events immediately.
    pub fn events(mut self, events: Vec<PathEvent>) -> Self {
        self.steps.push(WatchStep::Events(events));
        self
    }

    /// The next (armed) `next_events` blocks until the debounce child is flipped,
    /// then returns `Interrupted` — i.e. the quiet window elapsed and the trigger
    /// runs.
    pub fn quiet(mut self) -> Self {
        self.steps.push(WatchStep::Quiet);
        self
    }

    /// The next `next_events` returns `Interrupted` immediately (the real stop is
    /// flipped during an idle block).
    pub fn interrupted(mut self) -> Self {
        self.steps.push(WatchStep::Interrupted);
        self
    }

    /// The next (armed) `next_events` flips the real run stop, then returns
    /// `Interrupted` — a graceful shutdown arriving while a debounce window is open.
    pub fn stop_then_interrupted(mut self) -> Self {
        self.steps.push(WatchStep::StopThenInterrupted);
        self
    }

    /// The next `next_events` returns `Failed(reason)` — the source could not start
    /// (an absent or unwatchable root at arm), which faults the driving service.
    pub fn failed(mut self, reason: impl Into<String>) -> Self {
        self.steps.push(WatchStep::Failed(reason.into()));
        self
    }
}

impl FakeFsWatch {
    /// A fake source replaying `script`, one step per `next_events` call, over the
    /// trigger's real run `run_stop` (held so a `StopThenInterrupted` step can flip
    /// it). An exhausted script behaves like an idle block that ends on stop.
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
        let step = lock(&self.steps).pop_front();
        match step {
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

/// Block until `stop` is flipped, in short polls (so a quiet-window wait wakes the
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
    /// Return [`DeliveryOutcome::Delivered`] of this request immediately — an
    /// authenticated request arrived.
    Delivered(WebhookRequest),
    /// Return [`DeliveryOutcome::Interrupted`] immediately — the stop-at-source case
    /// (the real stop is already flipped, or the server drained).
    Interrupted,
    /// Block on the passed token until it is flipped, then return `Interrupted` — the
    /// idle-block case a forced run (`[t]`) wakes: the trigger's `[t]` gate flips the
    /// wake child, so this returns `Interrupted` and the trigger disambiguates it as a
    /// force a run of (the wake child flipped, not the real stop).
    Blocked,
    /// Flip the **real** run stop (captured on the first call), then block until the
    /// passed token is flipped (the cascade reaches the wake child) and return
    /// `Interrupted` — a real shutdown arriving while blocked on the source.
    StopThenInterrupted,
    /// Return [`DeliveryOutcome::Failed`] with this reason — the source has no endpoint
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
/// run-scoped *child* of the run stop (the `[t]` gate wake), so the arg can no longer be
/// scraped for the run stop — flipping a child never cascades back up to its parent, so
/// the real stop must be injected here.
pub struct FakeWebhookSource {
    steps: Mutex<VecDeque<DeliveryStep>>,
    run_stop: StopToken,
    /// Flipped as a blocking step ([`DeliveryStep::Blocked`]) parks, so a test delivering
    /// from another thread can prove the run arrived *during* the block.
    entered: Handshake,
}

/// A builder for a [`FakeWebhookSource`]'s scripted [`DeliveryStep`] sequence — reads in
/// test order (`.delivered().interrupted()`), one step consumed per `next_delivery`.
#[derive(Default)]
pub struct DeliveryScript {
    steps: Vec<DeliveryStep>,
}

impl DeliveryScript {
    /// An empty script.
    pub fn new() -> Self {
        Self::default()
    }

    /// The next `next_delivery` returns `Delivered` immediately (an authenticated
    /// request), of the empty request.
    pub fn delivered(self) -> Self {
        self.delivered_request(WebhookRequest::default())
    }

    /// The next `next_delivery` returns `Delivered` of `request` immediately.
    pub fn delivered_request(mut self, request: WebhookRequest) -> Self {
        self.steps.push(DeliveryStep::Delivered(request));
        self
    }

    /// The next `next_delivery` returns `Interrupted` immediately (the source drains).
    pub fn interrupted(mut self) -> Self {
        self.steps.push(DeliveryStep::Interrupted);
        self
    }

    /// The next `next_delivery` blocks until the wake child is flipped, then returns
    /// `Interrupted` — the idle block a `[t]` forced run wakes.
    pub fn blocked(mut self) -> Self {
        self.steps.push(DeliveryStep::Blocked);
        self
    }

    /// The next `next_delivery` flips the real run stop, then returns `Interrupted` — a
    /// graceful shutdown arriving while the trigger is blocked on the source.
    pub fn stop_then_interrupted(mut self) -> Self {
        self.steps.push(DeliveryStep::StopThenInterrupted);
        self
    }

    /// The next `next_delivery` returns `Failed(reason)` — the source has no endpoint
    /// (a bind that failed, or an endpoint lost mid-flight), which faults the driving
    /// service.
    pub fn failed(mut self, reason: impl Into<String>) -> Self {
        self.steps.push(DeliveryStep::Failed(reason.into()));
        self
    }
}

impl FakeWebhookSource {
    /// A fake source replaying `script`, one step per `next_delivery` call, over the
    /// trigger's real run `run_stop` (held so a `StopThenInterrupted` step can flip it).
    /// An exhausted script behaves like an idle block that ends on stop.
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
        let step = lock(&self.steps).pop_front();
        match step {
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

/// A recording [`DueJournal`] (`catch_up`): the in-memory shape of the app's
/// file-backed journal, plus a verbatim call log.
///
/// It stores the gap it was handed rather than an epoch — the adapter owns the epoch
/// arithmetic, so at this seam "already passed" simply *is* [`Duration::ZERO`]. Shared by
/// the trigger tests (which read the restored wait and the write cadence) and the
/// supervisor tests (which read the stop edge's clears), so both assert against one
/// double.
#[derive(Default)]
pub struct RecordingDueJournal {
    calls: Mutex<Vec<String>>,
    due: Mutex<HashMap<String, Duration>>,
}

impl RecordingDueJournal {
    /// An empty journal — no owner has a record, as on a service's very first run.
    pub fn new() -> Self {
        Self::default()
    }

    /// A journal seeded with `owner`'s recorded remaining, as a previous run left it.
    /// [`Duration::ZERO`] is the "an instant fell due while afkd was down" case.
    pub fn seeded(owner: &str, gap: Duration) -> Self {
        let journal = Self::default();
        lock(&journal.due).insert(owner.to_string(), gap);
        journal
    }

    /// Seed one more owner (the two-service shapes the stop edge is asserted over).
    pub fn seed(&self, owner: &str, gap: Duration) {
        lock(&self.due).insert(owner.to_string(), gap);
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
        lock(&self.due).insert(owner.to_string(), gap);
    }

    fn clear(&self, owner: &str) {
        lock(&self.calls).push(format!("clear:{owner}"));
        lock(&self.due).remove(owner);
    }
}

/// A [`SignalSource`] that hands out a fixed number of interrupts, then blocks
/// forever (so a watcher's extra read parks rather than panicking).
pub struct ScriptedSignals {
    remaining: Mutex<usize>,
    idle: Condvar,
    /// How many exhausted reads have parked on `idle` — bumped under the `remaining`
    /// lock, so a registered waiter is direct evidence the read is blocked.
    waiters: Counter,
}

impl ScriptedSignals {
    /// A source that yields `count` interrupts, then blocks.
    pub fn new(count: usize) -> Self {
        Self {
            remaining: Mutex::new(count),
            idle: Condvar::new(),
            waiters: Counter::default(),
        }
    }

    /// Block until at least `n` exhausted reads have parked on the idle wait.
    pub fn await_waiters(&self, n: usize) {
        self.waiters.await_at_least(n);
    }
}

impl SignalSource for ScriptedSignals {
    fn next_interrupt(&self) -> Interrupt {
        let mut remaining = self.remaining.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if *remaining > 0 {
                *remaining -= 1;
                return Interrupt::Signal;
            }
            self.waiters.bump();
            remaining = self.idle.wait(remaining).unwrap_or_else(|p| p.into_inner());
        }
    }
}

/// A [`ProcessGroups`] double recording whether `kill_all` was called and the
/// run tokens `kill_group`/`kill_group_now`/`terminate_group` were asked to cut short.
#[derive(Default)]
pub struct MockProcessGroups {
    kills: AtomicUsize,
    killed_groups: Mutex<Vec<String>>,
    terminated: Mutex<Vec<(String, Duration)>>,
    /// The services [`ProcessGroups::keeps_detached_alive`] answers `true` for.
    detached: HashSet<String>,
}

impl MockProcessGroups {
    /// A double that has not yet been asked to kill anything.
    pub fn new() -> Self {
        Self::default()
    }

    /// Answer [`ProcessGroups::keeps_detached_alive`] `true` for `service`: it keeps a
    /// detached process alive, as a bot `on_start` does.
    pub fn with_detached(mut self, service: &str) -> Self {
        self.detached.insert(service.to_string());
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
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// The `(token, grace)` pairs `terminate_group` was called with, in order.
    pub fn terminated(&self) -> Vec<(String, Duration)> {
        lock(&self.terminated).clone()
    }
}

impl ProcessGroups for MockProcessGroups {
    fn kill_group(&self, token: &str) {
        self.killed_groups
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(token.to_string());
    }

    fn kill_group_now(&self, token: &str) {
        // The force path records into the same `killed_groups` Vec as `kill_group`
        // — the supervisor force test reads it to prove the token was cut. Only
        // the urgency differs in production; the mock records the request alike.
        self.killed_groups
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(token.to_string());
    }

    fn terminate_group(&self, token: &str, grace: Duration) {
        lock(&self.terminated).push((token.to_string(), grace));
    }

    fn kill_all(&self) {
        self.kills.fetch_add(1, Ordering::SeqCst);
    }

    fn keeps_detached_alive(&self, service: &str) -> bool {
        self.detached.contains(service)
    }
}

/// A [`StepsRunner`] that counts runs and returns a fixed [`Signal`].
pub struct CountingRunner {
    runs: AtomicUsize,
    reply: Signal,
}

impl CountingRunner {
    /// A runner that returns [`Signal::Proceed`] on each run.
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
/// §5) by planting a sentinel step, and records the per-run sandbox stack so a
/// test can confirm `init`/`cleanup` ran under the service sandbox (§7).
pub struct RecordingRunner {
    /// The tag of each body run, in call order (e.g. `"init"`, `"run"`, `"cleanup"`).
    seen: Arc<Mutex<Vec<String>>>,
    /// Tags whose run must return [`Signal::Fault`] (e.g. a faulting `init`).
    faulting: HashSet<String>,
    /// Tags whose **first** run must fault and whose later runs proceed — the
    /// "broken dependency, then fixed" shape a re-arm test needs. Shared across
    /// (re-)arms via the retained spec, and drained as each such tag first runs.
    faulting_once: Arc<Mutex<HashSet<String>>>,
    /// The sandbox stack stamped on each run's context, in call order.
    sandboxes: Arc<Mutex<Vec<crate::sandbox::SandboxStack>>>,
}

impl RecordingRunner {
    /// A runner that records every body and never faults.
    pub fn new() -> Self {
        Self {
            seen: Arc::new(Mutex::new(Vec::new())),
            faulting: HashSet::new(),
            faulting_once: Arc::new(Mutex::new(HashSet::new())),
            sandboxes: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// A runner where any body tagged `tag` faults when run.
    pub fn faulting_on(tag: &str) -> Self {
        let mut faulting = HashSet::new();
        faulting.insert(tag.to_string());
        Self {
            faulting,
            ..Self::new()
        }
    }

    /// A runner where the **first** run of a body tagged `tag` faults and every later
    /// one proceeds — the operator's "the dependency was down, now it is fixed" shape,
    /// so a re-arm after an `init` crash can be observed *succeeding*.
    pub fn faulting_once_on(tag: &str) -> Self {
        let this = Self::new();
        lock(&this.faulting_once).insert(tag.to_string());
        this
    }

    /// A handle to the ordered tag log (shared with the runner so a test reads it
    /// after the supervisor consumed the runner).
    pub fn log(&self) -> Arc<Mutex<Vec<String>>> {
        Arc::clone(&self.seen)
    }

    /// A handle to the ordered per-run sandbox log.
    pub fn sandbox_log(&self) -> Arc<Mutex<Vec<crate::sandbox::SandboxStack>>> {
        Arc::clone(&self.sandboxes)
    }

    /// Build a body tagged `tag` (a `$` line whose text is the tag): the runner reads
    /// the tag back from the body so a test can label each lifecycle block and later
    /// assert the order they ran in.
    pub fn body(tag: &str) -> Body {
        shell_body(tag)
    }

    fn record(&self, base: &RunContext, body: &Body) -> Signal {
        // An empty body (default init/cleanup) is an un-tagged no-op: record
        // nothing and proceed, so the default service behaves as before.
        let Some(tag) = shell_line(body).map(str::to_string) else {
            return Signal::Proceed;
        };
        lock(&self.seen).push(tag.clone());
        lock(&self.sandboxes).push(base.sandbox.clone());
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
    pub fn proceeding() -> Self {
        Self::new([])
    }

    /// A runner whose [`StepsRunner::run_once_facts`] returns `facts` verbatim — the
    /// value the vendor drive loops thread to the terminal lifecycle dispatch.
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
pub struct RecordingSink {
    records: Mutex<Vec<Recorded>>,
}

impl RecordingSink {
    /// A fresh, empty sink.
    pub fn new() -> Self {
        Self {
            records: Mutex::new(Vec::new()),
        }
    }

    /// A fresh sink behind an `Arc`, for the common shape where the sink is installed
    /// on a context (`Arc::clone(&sink) as Arc<dyn LogSink>`) and read back after.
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
            .map(|l| l.trim_end().to_string())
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
/// `service_stopping`, `agent_finished` and `service_next_run` are **not** recorded
/// unless a test asks for them by name ([`recording_stopping`](Self::recording_stopping),
/// [`recording_agent_finished`](Self::recording_agent_finished),
/// [`recording_next_run`](Self::recording_next_run)). Each fires on a path the
/// exact-match vectors span — a drain, every `run_agent`, every beat of a drive loop —
/// so recording them by default would splice entries into ~30 assertions that name the
/// whole sequence. Opting in is per-recorder, so the test that *is* about the drain
/// edge gets it and nobody else pays.
#[derive(Default)]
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
    record_agent_finished: bool,
    record_next_run: bool,
    /// The reason `reload_requested` refuses with, set by [`Self::refusing_reload`].
    refuse_reload: Option<String>,
}

impl RecordingReporter {
    /// A fresh recorder.
    pub fn new() -> Self {
        Self::default()
    }

    /// A fresh recorder behind an `Arc`, the shape a trigger test installs on a
    /// [`ReportHandle`] and reads back after (see [`Self::handle`]).
    pub fn shared() -> Arc<Self> {
        Arc::new(Self::new())
    }

    /// Also record `stopping:{service}` — the graceful-drain edge. Off by default
    /// because the drain emits it *before* the joiner posts `paused`, which would
    /// splice an entry into the drain-spanning exact-match vectors.
    pub fn recording_stopping(mut self) -> Self {
        self.record_stopping = true;
        self
    }

    /// Also record `agent_finished:{service}`. Off by default because every
    /// `run_agent` emits it, which would inject a spurious event into the vectors
    /// that assert a run's whole sequence.
    pub fn recording_agent_finished(mut self) -> Self {
        self.record_agent_finished = true;
        self
    }

    /// Also record the next-run countdown, two ways: the tag
    /// `next_run:{service}:{some|none}` (presence, for a jittered instant nobody can
    /// pin) and the raw `remaining` on [`Self::next_runs`] (the value, for a test
    /// that *is* about the countdown). Off by default because a drive loop emits it
    /// every beat, which would flood every supervisor vector.
    pub fn recording_next_run(mut self) -> Self {
        self.record_next_run = true;
        self
    }

    /// Refuse every `reload_requested` with `reason`, as a quitting daemon does; the
    /// request is still recorded.
    pub fn refusing_reload(mut self, reason: &str) -> Self {
        self.refuse_reload = Some(reason.to_string());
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

    /// Block until some recorded event starts with `prefix`, giving up after
    /// `within`. Returns whether the edge arrived.
    ///
    /// A rendezvous on the recorder's condvar, never a poll: it returns the instant
    /// the emitting thread records the event. The deadline is not a timing
    /// assumption — a passing run never reaches it — it is what makes a *missing*
    /// edge a failure instead of a wedged suite.
    pub fn wait_for(&self, prefix: &str, within: Duration) -> bool {
        self.wait_for_any(&[prefix], within)
    }

    /// [`wait_for`](Self::wait_for) over several prefixes at once, returning as soon as
    /// **any** of them arrives — for an edge with more than one spelling, like a run
    /// ending as either `run_ok:{svc}` or `run_failed:{svc}:`.
    pub fn wait_for_any(&self, prefixes: &[&str], within: Duration) -> bool {
        let expiry = Instant::now() + within;
        let mut events = lock(&self.events);
        loop {
            if events
                .iter()
                .any(|e| prefixes.iter().any(|p| e.starts_with(p)))
            {
                return true;
            }
            let left = expiry.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            events = self
                .recorded
                .wait_timeout(events, left)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }

    /// Record one event and wake every [`Self::wait_for`] waiter.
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
    fn queue_waiting(&self, service: &str, queue: &str) {
        // Recorded unconditionally, unlike `stopping`/`agent_finished`: it fires only
        // when a run genuinely parks on a **contended** lane, so it cannot splice into
        // an exact-match vector no lane test owns.
        self.push(format!("queued:{service}:{queue}"));
    }
    fn check_started(&self, service: &str) {
        // Recorded unconditionally, like `queue_waiting`: the pair fires on every beat of
        // a poller — an *uncontended* one included — but only ever from a forge trigger's
        // `drive_poll_loop`, so it still cannot splice into a non-forge exact-match vector.
        self.push(format!("checking:{service}"));
    }
    fn check_finished(&self, service: &str) {
        self.push(format!("check_done:{service}"));
    }
    fn run_started(&self, service: &str) {
        self.push(format!("run_started:{service}"));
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
    fn agent_finished(
        &self,
        service: &str,
        _turns: Option<u32>,
        _tokens: Option<u64>,
        _cost: Option<f64>,
    ) {
        // Inert unless `recording_agent_finished()` opted in: a `run_agent` emits this
        // on every Finished, so recording it by default would inject a spurious event
        // into the exact-match vectors. The usage fold is covered by the tui model
        // tests, not these.
        if self.record_agent_finished {
            self.push(format!("agent_finished:{service}"));
        }
    }
    fn service_error(&self, service: &str, reason: &str) {
        self.push(format!("service_error:{service}:{reason}"));
    }
    fn service_crashed(&self, service: &str, reason: &str) {
        self.push(format!("crashed:{service}:{reason}"));
    }
    fn service_abandoned(&self, service: &str, reason: &str) {
        // Fires only on a manual `Force`, never on a drain, so recording it does not
        // perturb the drain-spanning exact-match vectors.
        self.push(format!("abandoned:{service}:{reason}"));
    }
    fn quit_requested(&self, service: &str) {
        // Fires only on the `afkd_quit` step, never on a drain, so recording
        // it does not perturb the drain-spanning exact-match vectors.
        self.push(format!("quit_requested:{service}"));
    }
    fn reload_requested(&self, service: &str) -> Result<(), String> {
        // Fires only on the `afkd_reload` step, never on a drain, so recording
        // it does not perturb the drain-spanning exact-match vectors.
        self.push(format!("reload_requested:{service}"));
        self.refuse_reload.clone().map_or(Ok(()), Err)
    }
    fn queue_capacity_requested(&self, service: &str, queue: &str, capacity: usize) {
        // Fires only on the `afkd_queue` step, never on a drain, so recording it does
        // not perturb the drain-spanning exact-match vectors.
        self.push(format!(
            "queue_capacity_requested:{service}:{queue}:{capacity}"
        ));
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
/// `daemon.afkd` at line 1, taking no parameters and passed no run.
pub fn code_body(stmts: Vec<ir::Stmt>) -> Body {
    Body::new(Some(Arc::new(ir::Code {
        file: PathBuf::from("daemon.afkd"),
        line: 1,
        params: Vec::new(),
        slot_params: Vec::new(),
        passed_run: false,
        body: ir::Block { stmts },
    })))
}

/// The `$` line `cmd`, verbatim, at line 1.
pub fn shell_stmt(cmd: &str) -> ir::Stmt {
    stmt(ir::StmtKind::Shell(vec![ir::Part::Text(cmd.to_string())]))
}

/// A body of the one `$` line `cmd`.
pub fn shell_body(cmd: &str) -> Body {
    code_body(vec![shell_stmt(cmd)])
}

/// The command line of a [`shell_body`], read back: its first plain `$` line, or `None`
/// for an empty body or one with none.
pub fn shell_line(body: &Body) -> Option<&str> {
    shell_lines(body).into_iter().next()
}

/// Every plain `$` line of `body`'s top-level statements, in order — the multi-line
/// sibling of [`shell_line`].
pub fn shell_lines(body: &Body) -> Vec<&str> {
    let stmts = body.code().map_or(&[][..], |code| &code.body.stmts);
    stmts
        .iter()
        .filter_map(|stmt| match &stmt.kind {
            ir::StmtKind::Shell(parts) => match parts.as_slice() {
                [ir::Part::Text(cmd)] => Some(cmd.as_str()),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// The std call `ns.name(args)` as a statement, its value dropped.
pub fn call_stmt(ns: &'static str, name: &'static str, args: Vec<ir::Arg>) -> ir::Stmt {
    stmt(ir::StmtKind::Expr(ir::Expr::Call {
        callee: ir::Callee::Std { ns: Some(ns), name },
        args,
    }))
}

/// The send `agent <- prompt` as a statement, its reply dropped.
pub fn send_stmt(agent: &str, prompt: &str) -> ir::Stmt {
    stmt(ir::StmtKind::Expr(ir::Expr::Send {
        agent: Box::new(ir::Expr::Def(ir::DefRef {
            kind: DefKind::Agent,
            identity: agent.to_string(),
        })),
        prompt: Box::new(ir::Expr::Value(Value::Str(prompt.to_string()))),
    }))
}

/// `with git.worktree(rev) { body }`.
pub fn worktree_stmt(rev: &str, body: Vec<ir::Stmt>) -> ir::Stmt {
    stmt(ir::StmtKind::With {
        scope: ir::Expr::Call {
            callee: ir::Callee::Std {
                ns: Some("git"),
                name: "worktree",
            },
            args: vec![ir::Arg {
                name: None,
                value: ir::Expr::Value(Value::Str(rev.to_string())),
            }],
        },
        body: ir::Block { stmts: body },
    })
}

/// A statement of `kind` at line 1.
fn stmt(kind: ir::StmtKind) -> ir::Stmt {
    ir::Stmt { kind, line: 1 }
}

/// Build a minimal [`Agent`] shell named `name` for interpreter tests: a generic
/// test worker kind, the default deadline, and no vendor settings.
pub fn agent(name: &str) -> Agent {
    Agent {
        name: name.to_string(),
        namespace: String::new(),
        line: 1,
        worker_kind: "test-worker".into(),
        timeout: Dur::from_secs(3600),
        skills: Vec::new(),
        settings: SettingsTree::default(),
        plugin_settings: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    //! These pin the *recording/replaying* logic of the test doubles themselves:
    //! the mocks carry real bookkeeping (recording calls, returning injected
    //! results, scripting outcomes) that other engine tests rely on, so the
    //! behavior is worth exercising directly.
    use super::*;
    use crate::context::RunToken;

    /// A minimal base context for driving the runner/command mocks.
    fn ctx() -> RunContext {
        RunContext::new("/work", "/scratch/run1", RunToken::new("run1"))
    }

    #[test]
    fn mock_fs_delete_present_succeeds_and_records() {
        // Deleting a present file returns Ok and records the path; a second delete
        // of the (now absent) path errors but is still recorded.
        let fs = MockFs::new();
        fs.put("/a", "x");
        assert!(fs.exists(Path::new("/a")));
        assert!(fs.delete(Path::new("/a")).is_ok());
        assert!(!fs.exists(Path::new("/a")));
        assert!(fs.read(Path::new("/a")).is_err());
        assert!(fs.delete(Path::new("/a")).is_err());
        assert_eq!(fs.deleted(), vec![PathBuf::from("/a"), PathBuf::from("/a")]);
    }

    #[test]
    fn mock_fs_directory_ops_model_std_fs() {
        // ADR-0033 §6: the in-memory dir model mirrors `std::fs` — `mkdir`/`is_dir`,
        // strict `create_dir`/`remove_dir`, and recursive `remove_dir_all`.
        let fs = MockFs::new();
        fs.mkdir("/d");
        assert!(fs.is_dir(Path::new("/d")));
        assert!(!fs.is_dir(Path::new("/d/none")));

        // Strict create_dir: parent present ⇒ Ok; already-exists / missing-parent ⇒ Err.
        assert!(fs.create_dir(Path::new("/d/sub")).is_ok());
        assert!(fs.is_dir(Path::new("/d/sub")));
        assert!(fs.create_dir(Path::new("/d/sub")).is_err());
        assert!(fs.create_dir(Path::new("/nope/leaf")).is_err());

        // remove_dir is strict: a non-empty dir errors; an empty one succeeds.
        fs.touch("/d/sub/child");
        assert!(fs.remove_dir(Path::new("/d/sub")).is_err());
        fs.remove_dir_all(Path::new("/d/sub")).unwrap();
        assert!(!fs.exists(Path::new("/d/sub")));
        assert!(!fs.exists(Path::new("/d/sub/child")));
        fs.remove_dir(Path::new("/d")).unwrap();
        assert!(!fs.exists(Path::new("/d")));

        // create_dir_all is mkdir -p: idempotent over a dir, errors over a file.
        fs.create_dir_all(Path::new("/x/y/z")).unwrap();
        assert!(fs.is_dir(Path::new("/x/y/z")));
        assert!(fs.create_dir_all(Path::new("/x/y/z")).is_ok());
        fs.touch("/file");
        assert!(fs.create_dir_all(Path::new("/file")).is_err());
        // Removing an absent directory errors.
        assert!(fs.remove_dir(Path::new("/absent")).is_err());
    }

    #[test]
    fn mock_fs_touch_create_dir_and_link_skill_make_paths_present() {
        let fs = MockFs::new();
        fs.touch("/t");
        assert!(fs.exists(Path::new("/t")));
        // touch leaves no readable contents.
        assert!(fs.read(Path::new("/t")).is_err());

        fs.create_dir_all(Path::new("/dir/sub")).unwrap();
        assert!(fs.exists(Path::new("/dir/sub")));

        fs.link_skill(Path::new("/src"), Path::new("/dst")).unwrap();
        assert!(fs.exists(Path::new("/dst")));
    }

    #[test]
    fn fake_clock_now_is_stable_and_wait_replays_ticks() {
        let clock = FakeClock::new([Tick::Elapsed, Tick::Interrupted]);
        // `now` is a fixed instant.
        let t0 = clock.now();
        assert_eq!(clock.now(), t0);

        let stop = StopToken::new();
        assert_eq!(clock.wait(Dur::from_secs(1), &stop), WaitOutcome::Elapsed);
        assert_eq!(
            clock.wait(Dur::from_secs(1), &stop),
            WaitOutcome::Interrupted
        );
        // Exhausted script behaves like UntilStop: with the token already
        // flipped, the wait returns at once without spinning.
        stop.stop();
        assert_eq!(
            clock.wait(Dur::from_secs(1), &stop),
            WaitOutcome::Interrupted
        );
    }

    #[test]
    fn fake_clock_until_stop_blocks_then_wakes_on_stop() {
        // Drive the UntilStop spin loop with a not-yet-flipped token: the wait parks
        // (in 50ms increments) until another thread flips the stop. The clock's
        // entered-latch orders the two threads — the flip provably lands on a wait
        // that has already parked, with no sleep to guess at.
        let clock = Arc::new(FakeClock::new([Tick::UntilStop]));
        let entered = clock.entered();
        let stop = StopToken::new();
        let c = Arc::clone(&clock);
        let s = stop.clone();
        let waiter = std::thread::spawn(move || c.wait(Dur::from_secs(1), &s));
        entered.wait();
        stop.stop();
        assert_eq!(waiter.join().unwrap(), WaitOutcome::Interrupted);
    }

    #[test]
    fn park_switch_releases_a_parked_clock_worker() {
        // A `Tick::Park` worker blocks on the switch **ignoring even a flipped stop
        // token**, and only `cancel` releases it — the releasable-park contract the
        // supervisor deadlock fix relies on.
        //
        // The ignoring half is proven causally rather than by sampling: the worker is
        // parked, the stop is flipped, a `poke` wakes it *without* cancelling, and it
        // is observed re-evaluating its exit condition (a wake) with the stop already
        // flipped and then parking a second time. "Still parked N ms later" would also
        // be true of a thread that had not yet been scheduled.
        let park = ParkSwitch::new();
        let clock = Arc::new(FakeClock::parkable([Tick::Park], Arc::clone(&park)));
        let stop = StopToken::new();
        let c = Arc::clone(&clock);
        let s = stop.clone();
        let waiter = std::thread::spawn(move || c.wait(Dur::from_secs(1), &s));

        park.await_waiters(1);
        stop.stop();
        park.poke();
        park.await_wakes(1);
        park.await_waiters(2);
        assert!(
            !waiter.is_finished(),
            "a woken worker that saw the flipped stop parked again rather than draining"
        );

        park.cancel();
        assert_eq!(waiter.join().unwrap(), WaitOutcome::Interrupted);
    }

    #[test]
    fn scripted_signals_yields_then_blocks() {
        // The first `count` reads return an interrupt; the next read blocks until
        // signalled (here, never — so it must be left parked on its own thread). The
        // registered waiter *is* the proof: a thread parked inside `next_interrupt` is
        // direct evidence the exhausted read blocks, where "had not finished yet" is
        // equally true of a thread that has not been scheduled.
        let signals = Arc::new(ScriptedSignals::new(1));
        assert_eq!(signals.next_interrupt(), Interrupt::Signal);
        let s = Arc::clone(&signals);
        let waiter = std::thread::spawn(move || s.next_interrupt());
        signals.await_waiters(1);
        assert!(!waiter.is_finished(), "the exhausted source must block");
        // Detach the parked thread; it will never complete and that is the point.
        drop(waiter);
    }

    #[test]
    fn mock_commands_records_and_replays() {
        let cmds = MockCommands::new();
        cmds.push(CommandStatus::ok());
        let ctx = ctx();
        assert!(cmds.run("echo hi", None, &ctx).status.succeeded());
        // Exhausted script defaults to success.
        assert!(cmds.run("echo bye", None, &ctx).status.succeeded());
        assert_eq!(cmds.seen(), vec!["echo hi", "echo bye"]);
        // Two run calls each recorded the carried (empty) confinement state.
        assert_eq!(cmds.sandbox_stacks().len(), 2);
        assert_eq!(cmds.backing_stores().len(), 2);
    }

    #[test]
    fn mock_worktrees_create_teardown_and_failing() {
        let token = RunToken::new("svc");
        let wts = MockWorktrees::new();
        let wt = wts.create("HEAD", &token).unwrap();
        assert_eq!(wts.created(), vec!["HEAD".to_string()]);
        wts.teardown(wt);
        assert_eq!(wts.teardown_count(), 1);

        let failing = MockWorktrees::failing();
        assert!(failing.create("HEAD", &token).is_err());
        assert!(failing.created().is_empty());
    }

    #[test]
    fn mock_worktrees_with_backing_store_stamps_the_copy() {
        let store = crate::worktree::BackingStore::default();
        let token = RunToken::new("svc");
        let wts = MockWorktrees::with_backing_store(store.clone());
        let wt = wts.create("HEAD", &token).unwrap();
        assert_eq!(wt.backing_store(), &store);
    }

    #[test]
    fn mock_process_groups_records_kills() {
        let pg = MockProcessGroups::new();
        assert!(!pg.killed());
        assert!(pg.killed_groups().is_empty());
        pg.kill_group("run/abc");
        pg.kill_all();
        assert!(pg.killed());
        assert_eq!(pg.killed_groups(), vec!["run/abc".to_string()]);
    }

    #[test]
    fn counting_runner_counts_runs_and_non_empty_bodies() {
        let runner = CountingRunner::new();
        let ctx = ctx();
        assert_eq!(runner.runs(), 0);
        assert!(matches!(runner.run_once(&ctx), Signal::Proceed));
        assert_eq!(runner.runs(), 1);
        // An empty lifecycle body proceeds without counting.
        assert!(matches!(
            runner.run_body(&ctx, &Body::default()),
            Signal::Proceed
        ));
        assert_eq!(runner.runs(), 1);
        // A non-empty body counts as one run.
        assert!(matches!(
            runner.run_body(&ctx, &shell_body("x")),
            Signal::Proceed
        ));
        assert_eq!(runner.runs(), 2);
    }

    #[test]
    fn recording_runner_records_tags_faults_and_skips_untagged() {
        let runner = RecordingRunner::faulting_on("boom");
        let ctx = ctx();
        // A `run_once` records the implicit "run" tag and proceeds.
        assert!(matches!(runner.run_once(&ctx), Signal::Proceed));
        // A tagged body that is not the faulting tag proceeds.
        assert!(matches!(
            runner.run_body(&ctx, &RecordingRunner::body("init")),
            Signal::Proceed
        ));
        // The faulting tag returns a Fault.
        assert!(matches!(
            runner.run_body(&ctx, &RecordingRunner::body("boom")),
            Signal::Fault(_)
        ));
        // An empty / non-RunCmd body is an un-tagged no-op: not recorded.
        assert!(matches!(
            runner.run_body(&ctx, &Body::default()),
            Signal::Proceed
        ));
        assert_eq!(
            *lock(&runner.log()),
            vec!["run".to_string(), "init".to_string(), "boom".to_string()]
        );
        // One sandbox entry per recorded run (the no-op body recorded nothing).
        assert_eq!(lock(&runner.sandbox_log()).len(), 3);
    }

    #[test]
    fn recording_runner_default_is_new() {
        // The `Default` impl yields a fresh, non-faulting recorder.
        let runner = RecordingRunner::default();
        let ctx = ctx();
        assert!(matches!(runner.run_once(&ctx), Signal::Proceed));
        assert_eq!(*lock(&runner.log()), vec!["run".to_string()]);
    }

    #[test]
    fn script_runner_replays_signals_then_proceeds_and_records_each_context() {
        // The scripted arm: one signal per run, in order, and an exhausted script
        // proceeds forever — with every context recorded so a trigger test can assert
        // what the run was handed.
        let runner = ScriptRunner::new([Signal::Fault("boom".into()), Signal::Proceed]);
        let ctx = ctx();
        assert!(matches!(runner.run_once(&ctx), Signal::Fault(m) if m == "boom"));
        assert!(matches!(runner.run_once(&ctx), Signal::Proceed));
        assert!(
            matches!(runner.run_once(&ctx), Signal::Proceed),
            "exhausted"
        );
        assert_eq!(runner.runs(), 3);
        assert_eq!(
            runner
                .seen()
                .iter()
                .map(|c| c.scratch_dir.clone())
                .collect::<Vec<_>>(),
            vec![ctx.scratch_dir.clone(); 3],
        );

        // An EMPTY body is `step.rs`'s immediate Proceed: nothing recorded, no signal
        // burned. A non-empty one is one run, so it *does* burn the next signal.
        let runner = ScriptRunner::new([Signal::Fault("body".into())]);
        assert!(matches!(
            runner.run_body(&ctx, &Body::default()),
            Signal::Proceed
        ));
        assert_eq!(runner.runs(), 0, "an empty body records nothing");
        let body = RecordingRunner::body("work");
        assert!(matches!(runner.run_body(&ctx, &body), Signal::Fault(m) if m == "body"));
        assert_eq!(runner.runs(), 1);

        // `facts: None` falls through to the trait default, which records the context
        // AND pops one scripted signal — the shape every plain vendor drive loop sees.
        let runner = ScriptRunner::new([Signal::Fault("once".into())]);
        let facts = runner.run_once_facts(&ctx);
        assert!(matches!(facts.outcome, Signal::Fault(ref m) if m == "once"));
        assert_eq!(facts.duration, Duration::ZERO, "the default stamps nothing");
        assert_eq!(runner.runs(), 1, "the fall-through recorded the context");
    }

    #[test]
    fn script_runner_with_facts_returns_them_verbatim_and_records_nothing() {
        // The crafted-facts arm: the drive loop's `run_once_facts` gets the fixture back
        // untouched (duration, cost, turns, tokens, run id — the aggregate the terminal
        // lifecycle dispatch reads), with no context recorded and no signal popped.
        let crafted = RunFacts {
            outcome: Signal::Fault("cargo test: 3 failed".into()),
            duration: Duration::from_millis(1234),
            cost: 0.42,
            turns: Some(7),
            tokens: Some(9_001),
            run_id: Some("260724-033814-issue-12-1".into()),
        };
        let runner = ScriptRunner::with_facts(crafted.clone());
        let ctx = ctx();
        let got = runner.run_once_facts(&ctx);
        assert!(matches!(got.outcome, Signal::Fault(ref m) if m == "cargo test: 3 failed"));
        assert_eq!(
            (got.duration, got.cost, got.turns, got.tokens, got.run_id),
            (
                crafted.duration,
                crafted.cost,
                crafted.turns,
                crafted.tokens,
                crafted.run_id.clone(),
            ),
            "the whole aggregate comes back untouched",
        );
        assert_eq!(runner.runs(), 0, "crafted facts record no context");
        // `run_once` still answers with the crafted outcome (as the retired per-vendor
        // `FactsRunner`s did), and *that* entry does record.
        assert!(matches!(runner.run_once(&ctx), Signal::Fault(m) if m == "cargo test: 3 failed"));
        assert_eq!(runner.runs(), 1);
    }

    #[test]
    fn script_runner_panicking_samples_the_recovery_scope_before_it_unwinds() {
        // The panic arm: the flag is sampled on the running thread (`recovering()` is a
        // thread-local), so a `run_unit` test can read it back after catching the unwind.
        let runner = ScriptRunner::panicking("unit body blew up");
        let ctx = ctx();
        assert!(
            !runner.recovering_at_run(),
            "nothing sampled before the run"
        );
        let scoped = crate::recover::RecoveryScope::enter();
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runner.run_once(&ctx);
        }));
        drop(scoped);
        assert!(caught.is_err(), "the run panicked");
        assert!(
            runner.recovering_at_run(),
            "the sample was taken inside the RecoveryScope, before the unwind"
        );
        assert_eq!(
            runner.runs(),
            1,
            "the context was recorded before the panic"
        );
    }

    #[test]
    fn recording_sink_records_stream_line_and_node() {
        // A realistic burst rather than one ASCII placeholder: a wide-glyph/unicode
        // line, an invalid-UTF-8 byte, an empty line, and a tagged/untagged pair — so
        // `texts()` (verbatim), `trimmed()`, `text()` and `tagged()` are pinned apart
        // rather than agreeing vacuously.
        let sink = RecordingSink::new();
        sink.write_line(LogStream::Stdout, "[svc] デプロイ — naïve ✨\n".as_bytes());
        sink.write_line(LogStream::Stderr, &[b'[', b'x', b']', b' ', 0xFF, b'\n']);
        sink.write_line(LogStream::Stdout, b"");
        sink.write_line_tagged(LogStream::Stdout, b"[svc] tagged\n", Some(7));
        sink.write_line_tagged(LogStream::Stderr, b"[svc] untagged\n", None);

        // `lines()` keeps the raw bytes: the 0xFF is not laundered by the double.
        assert_eq!(
            sink.lines()[1],
            (LogStream::Stderr, vec![b'[', b'x', b']', b' ', 0xFF, b'\n']),
        );
        // `texts()` is verbatim — every trailing `\n` survives, so a framing assertion
        // still bites — and lossy-decodes the invalid byte.
        assert_eq!(
            sink.texts(),
            vec![
                "[svc] デプロイ — naïve ✨\n".to_string(),
                "[x] \u{fffd}\n".to_string(),
                String::new(),
                "[svc] tagged\n".to_string(),
                "[svc] untagged\n".to_string(),
            ],
        );
        // `trimmed()` differs from `texts()` exactly in the newline, empty line included.
        assert_eq!(
            sink.trimmed(),
            vec![
                "[svc] デプロイ — naïve ✨".to_string(),
                "[x] \u{fffd}".to_string(),
                String::new(),
                "[svc] tagged".to_string(),
                "[svc] untagged".to_string(),
            ],
        );
        assert_eq!(sink.text(), sink.texts().concat(), "text() is the concat");
        // The node survives only through the tagged entry; a plain `write_line` is `None`.
        assert_eq!(
            sink.records().iter().map(|r| r.node).collect::<Vec<_>>(),
            vec![None, None, None, Some(7), None],
        );
        assert_eq!(sink.tagged()[3], (Some(7), b"[svc] tagged\n".to_vec()));
        assert_eq!(
            sink.stream_texts()[0],
            (LogStream::Stdout, "[svc] デプロイ — naïve ✨\n".to_string()),
        );
        assert!(sink.saw("naïve"), "saw() matches a multi-byte needle");
        assert!(!sink.saw("nothing here"));
    }

    #[test]
    fn fake_clock_interrupting_never_parks_past_its_script() {
        // The drift guard for the vendor drive loops: an exhausted `interrupting` clock
        // answers `Interrupted` forever, so a loop that exits on an interrupt terminates
        // even though the stop token is NEVER flipped. A `FakeClock::new` under the same
        // script would spin on `UntilStop` and hang the suite instead of failing it.
        let clock = FakeClock::interrupting([Tick::Elapsed]);
        let never_stopped = StopToken::new();
        assert_eq!(
            clock.wait(Duration::from_secs(60), &never_stopped),
            WaitOutcome::Elapsed,
        );
        for _ in 0..3 {
            assert_eq!(
                clock.wait(Duration::from_secs(90), &never_stopped),
                WaitOutcome::Interrupted,
                "an exhausted interrupting script never blocks",
            );
        }
        assert!(!never_stopped.is_stopped(), "the token was never flipped");
        assert_eq!(
            clock.waits(),
            vec![
                Duration::from_secs(60),
                Duration::from_secs(90),
                Duration::from_secs(90),
                Duration::from_secs(90),
            ],
        );
        // The default policy is unchanged: `new` still exhausts to `UntilStop`, which an
        // already-flipped token resolves at once.
        let parking = FakeClock::new([]);
        let stopped = StopToken::new();
        stopped.stop();
        assert_eq!(
            parking.wait(Duration::from_secs(1), &stopped),
            WaitOutcome::Interrupted,
        );
    }

    #[test]
    fn recording_reporter_stays_inert_on_stopping_and_next_run_until_opted_in() {
        // The landmine: three events fire on paths the exact-match vectors span, so they
        // are inert unless a test asks for them by name.
        let quiet = RecordingReporter::new();
        quiet.service_stopping("svc");
        quiet.agent_finished("svc", Some(3), Some(9), Some(0.5));
        quiet.service_next_run("svc", Some(Duration::from_secs(45)));
        quiet.run_ok("svc", Duration::from_millis(12));
        assert_eq!(
            quiet.snapshot(),
            vec!["run_ok:svc".to_string()],
            "only the always-on event was recorded",
        );
        assert!(quiet.next_runs().is_empty());

        // Opted in: the tag lands in call order AND the raw `remaining` on the typed log,
        // so a presence probe and a countdown assertion are both served.
        let loud = RecordingReporter::new()
            .recording_stopping()
            .recording_agent_finished()
            .recording_next_run();
        loud.service_stopping("svc");
        loud.agent_finished("svc", None, None, None);
        loud.service_next_run("svc", Some(Duration::from_secs(45)));
        loud.service_next_run("svc", None);
        assert_eq!(
            loud.snapshot(),
            vec![
                "stopping:svc".to_string(),
                "agent_finished:svc".to_string(),
                "next_run:svc:some".to_string(),
                "next_run:svc:none".to_string(),
            ],
        );
        assert_eq!(
            loud.next_runs(),
            vec![Some(Duration::from_secs(45)), None],
            "the typed log carries the value the tag buckets away",
        );
    }

    #[test]
    fn recording_reporter_wait_for_blocks_on_an_edge_and_bounds_a_missing_one() {
        // The rendezvous: `wait_for` returns the moment another thread records the edge
        // (no sleep on either side), and a missing edge FAILS at the deadline rather than
        // wedging the suite.
        let recorder = RecordingReporter::shared();
        let emitter = Arc::clone(&recorder);
        let handle = std::thread::spawn(move || emitter.handle("worker").service_paused(true));
        assert!(
            recorder.wait_for("paused:worker", Duration::from_secs(5)),
            "the edge arrived",
        );
        handle.join().expect("emitter thread");

        // Either spelling of a run's end satisfies `wait_for_any`.
        recorder.run_failed("worker", "boom", Duration::ZERO);
        assert!(recorder.wait_for_any(
            &["run_ok:worker", "run_failed:worker:"],
            Duration::from_secs(5)
        ));

        assert!(
            !recorder.wait_for("crashed:worker", Duration::from_millis(50)),
            "an edge that never arrives is a bounded failure, not a hang",
        );
    }
}
