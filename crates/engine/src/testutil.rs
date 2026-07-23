//! Deterministic test doubles for the concept seams, shared by the module tests.
//!
//! None of these touch the real world: the filesystem is an in-memory map, the
//! command runner replays scripted statuses, the clock returns scripted
//! outcomes (or blocks on a stop token), and the signal source replays a fixed
//! number of interrupts. This is what lets the interpreter, triggers, and
//! supervisor be tested with zero processes, files, or sleeps.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::clock::{Clock, WaitOutcome};
use crate::command::{CommandOutcome, CommandRunner, CommandStatus};
use crate::context::RunContext;
use crate::filesystem::FileSystem;
use crate::fswatch::{FsWatch, PathEvent, WatchOutcome};
use crate::interrupt::{Interrupt, SignalSource};
use crate::process::ProcessGroups;
use crate::report::Reporter;
use crate::signal::Signal;
use crate::step::StepsRunner;
use crate::sync::StopToken;
use crate::wallclock::{CivilTime, WallClock, Weekday};
use crate::webhooksource::{DeliveryOutcome, WebhookSource};
use crate::worktree::{Worktree, WorktreeError, Worktrees};
use afkd_config::{Agent, SettingsTree, Step};
use std::time::Duration as Dur;

/// Lock a mutex, recovering the guard if a previous holder panicked. The mocks
/// hold plain recorded data, so a poisoned lock carries no torn invariant.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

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
pub(crate) struct Handshake(Arc<(Mutex<bool>, Condvar)>);

impl Handshake {
    /// An un-flipped latch.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Flip the latch and wake every waiter — called by the double on the way in.
    fn signal(&self) {
        let (flag, woken) = &*self.0;
        *lock(flag) = true;
        woken.notify_all();
    }

    /// Block until the latch is flipped (returning at once if it already is).
    pub(crate) fn wait(&self) {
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
pub(crate) struct Counter {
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
pub(crate) struct MockFs {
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
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// A filesystem whose [`FileSystem::link_skill`] always fails (records the
    /// attempt, returns an error) — for the non-fatal link-failure path.
    pub(crate) fn failing_links(mut self) -> Self {
        self.fail_links = true;
        self
    }

    /// Make `path` exist with `contents` (readable and present).
    pub(crate) fn put(&self, path: impl Into<PathBuf>, contents: impl Into<String>) {
        let path = path.into();
        lock(&self.present).insert(path.clone());
        lock(&self.contents).insert(path, contents.into());
    }

    /// Make `path` exist with no readable contents.
    pub(crate) fn touch(&self, path: impl Into<PathBuf>) {
        lock(&self.present).insert(path.into());
    }

    /// Make `path` exist as a directory (ADR-0033 §6) — the dir-seeding companion
    /// to [`Self::touch`].
    pub(crate) fn mkdir(&self, path: impl Into<PathBuf>) {
        let path = path.into();
        lock(&self.present).insert(path.clone());
        lock(&self.dirs).insert(path);
    }

    /// Paths passed to [`FileSystem::delete`], in order.
    pub(crate) fn deleted(&self) -> Vec<PathBuf> {
        lock(&self.deleted).clone()
    }

    /// The `(src, dst)` link-skill calls, in order (ADR-0017 §6).
    pub(crate) fn linked(&self) -> Vec<(PathBuf, PathBuf)> {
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

/// A [`CommandRunner`] that replays scripted statuses and records the (verbatim)
/// command lines it was asked to run. `Mutex`-backed so the mock
/// is `Sync` for the `in_parallel` scoped-thread fan-out (ADR-0009 §4).
#[derive(Default)]
pub(crate) struct MockCommands {
    scripted: Mutex<VecDeque<CommandOutcome>>,
    seen: Mutex<Vec<String>>,
    /// The confinement stack (`ctx.sandbox`) each `run` call carried, in order.
    /// Records the **opaque attachment list** so a test can prove an `in_sandbox`
    /// scope pushed its policy onto the spawn the `run_cmd` made (ADR-0015 §2).
    sandbox_stacks: Mutex<Vec<Vec<crate::sandbox::SandboxPolicy>>>,
    /// The backing store (`ctx.backing_store`) each `run` call carried, in order —
    /// so a test can prove `in_worktree` stamped the copy's store onto the body's
    /// context (ADR-0015 §5/§6) and dropped it after.
    backing_stores: Mutex<Vec<crate::worktree::BackingStore>>,
    /// The environment additions (`ctx.extra_env`) each `run` call carried, in
    /// order — so a test can prove an `in_env` scope merged its bindings onto the
    /// `run_cmd` spawn's context (ADR-0023) and dropped them after.
    extra_envs: Mutex<Vec<std::collections::BTreeMap<String, String>>>,
    /// The command lines a detached spawn ([`CommandRunner::spawn_detached`],
    /// ADR-0040) was asked to launch, in order — kept **separate** from `seen` so a
    /// test can prove the detached path (not `run`) was taken.
    detached_seen: Mutex<Vec<String>>,
    /// Scripted launch outcomes a later `spawn_detached` returns; defaults to
    /// `true` (launched) once exhausted, so a test only scripts a forced failure.
    detached_scripted: Mutex<VecDeque<bool>>,
}

impl MockCommands {
    /// A runner with no scripted statuses (defaults to success).
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Queue the status a later [`CommandRunner::run`] call returns, wrapped in a
    /// neutral [`CommandOutcome`] (zero duration, no output) — so the ~80 existing
    /// `push(CommandStatus::…)` call sites are unchanged after the seam widening.
    pub(crate) fn push(&self, status: CommandStatus) {
        lock(&self.scripted).push_back(CommandOutcome {
            status,
            ..CommandOutcome::ok()
        });
    }

    /// Queue a full [`CommandOutcome`] a later [`CommandRunner::run`] call returns —
    /// for the tests that script a specific measured duration or output line count.
    pub(crate) fn push_outcome(&self, outcome: CommandOutcome) {
        lock(&self.scripted).push_back(outcome);
    }

    /// The command lines run, in order (verbatim).
    pub(crate) fn seen(&self) -> Vec<String> {
        lock(&self.seen).clone()
    }

    /// The confinement attachment lists each `run` call carried on its context,
    /// in call order (ADR-0015 §2) — used to assert an `in_sandbox` scope pushed
    /// its policy for the body's dynamic extent and popped it after.
    pub(crate) fn sandbox_stacks(&self) -> Vec<Vec<crate::sandbox::SandboxPolicy>> {
        lock(&self.sandbox_stacks).clone()
    }

    /// The backing stores each `run` call carried on its context, in call order
    /// (ADR-0015 §5/§6) — used to assert `in_worktree` stamped the copy's store
    /// onto the body's spawns and left the surrounding context's store empty.
    pub(crate) fn backing_stores(&self) -> Vec<crate::worktree::BackingStore> {
        lock(&self.backing_stores).clone()
    }

    /// The environment additions each `run` call carried on its context, in call
    /// order (ADR-0023) — used to assert an `in_env` scope merged its bindings onto
    /// the spawn and left the surrounding context's env unchanged.
    pub(crate) fn extra_envs(&self) -> Vec<std::collections::BTreeMap<String, String>> {
        lock(&self.extra_envs).clone()
    }

    /// Queue the launch outcome a later [`CommandRunner::spawn_detached`] call
    /// returns (ADR-0040): `false` scripts a forced spawn failure. Mirrors
    /// [`Self::push`] for the awaited path.
    pub(crate) fn push_spawn(&self, launched: bool) {
        lock(&self.detached_scripted).push_back(launched);
    }

    /// The command lines a detached spawn was asked to launch, in order (verbatim)
    /// — separate from [`Self::seen`] so a test can prove the detached path was
    /// taken (ADR-0040).
    pub(crate) fn detached_seen(&self) -> Vec<String> {
        lock(&self.detached_seen).clone()
    }
}

impl CommandRunner for MockCommands {
    fn run(&self, cmd: &str, ctx: &RunContext) -> CommandOutcome {
        lock(&self.seen).push(cmd.to_string());
        lock(&self.sandbox_stacks).push(ctx.sandbox.0.clone());
        lock(&self.backing_stores).push(ctx.backing_store.clone());
        lock(&self.extra_envs).push(ctx.extra_env.clone());
        lock(&self.scripted)
            .pop_front()
            .unwrap_or_else(CommandOutcome::ok)
    }

    fn spawn_detached(&self, cmd: &str, ctx: &RunContext) -> bool {
        // Record the verbatim command on the detached-only log (proving the
        // detached path, not `run`, was taken) plus the carried confinement/env
        // exactly as `run` does, then return the scripted outcome (default
        // `true` = launched).
        lock(&self.detached_seen).push(cmd.to_string());
        lock(&self.sandbox_stacks).push(ctx.sandbox.0.clone());
        lock(&self.backing_stores).push(ctx.backing_store.clone());
        lock(&self.extra_envs).push(ctx.extra_env.clone());
        lock(&self.detached_scripted).pop_front().unwrap_or(true)
    }
}

/// A [`Worktrees`] double: succeeds (or fails) creation and records lifecycle.
/// `Mutex`-backed so the mock is `Sync` for the `in_parallel` fan-out.
#[derive(Default)]
pub(crate) struct MockWorktrees {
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
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// A double whose `create` always fails.
    pub(crate) fn failing() -> Self {
        Self {
            fail: true,
            ..Self::default()
        }
    }

    /// A double whose created copies carry `backing_store` (ADR-0015 §5/§6), so a
    /// test can prove `in_worktree` stamps it onto the body's context.
    pub(crate) fn with_backing_store(backing_store: crate::worktree::BackingStore) -> Self {
        Self {
            backing_store,
            ..Self::default()
        }
    }

    /// The base revisions `create` was asked for, in order.
    pub(crate) fn created(&self) -> Vec<String> {
        lock(&self.created).clone()
    }

    /// How many worktrees were torn down.
    pub(crate) fn teardown_count(&self) -> usize {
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
pub(crate) enum Tick {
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
pub(crate) struct ParkSwitch {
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
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            cancelled: Mutex::new(false),
            woken: Condvar::new(),
            waiters: Counter::default(),
            wakes: Counter::default(),
        })
    }

    /// Release every worker parked on this switch: set the flag and wake all waiters.
    pub(crate) fn cancel(&self) {
        let mut cancelled = lock(&self.cancelled);
        *cancelled = true;
        self.woken.notify_all();
    }

    /// Wake every parked worker **without** cancelling — so a test can prove a worker
    /// re-evaluated its exit condition and chose to park again. Nothing in production
    /// does this; it exists to turn "it is still parked" into an observed re-park.
    pub(crate) fn poke(&self) {
        // Taking the lock first is what closes the race: a worker that has bumped
        // `waiters` still holds it until `wait` atomically releases it.
        let _cancelled = lock(&self.cancelled);
        self.woken.notify_all();
    }

    /// Block until at least `n` workers have parked on this switch.
    pub(crate) fn await_waiters(&self, n: usize) {
        self.waiters.await_at_least(n);
    }

    /// Block until parked workers have re-evaluated their exit condition at least
    /// `n` times (a [`Self::poke`] or a [`Self::cancel`] each cause one).
    pub(crate) fn await_wakes(&self, n: usize) {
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
/// [`Tick::UntilStop`] so a loop never busy-spins past its script.
pub(crate) struct FakeClock {
    start: Instant,
    script: Mutex<VecDeque<Tick>>,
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
    pub(crate) fn new(ticks: impl IntoIterator<Item = Tick>) -> Self {
        Self {
            start: Instant::now(),
            script: Mutex::new(ticks.into_iter().collect()),
            waits: Mutex::new(Vec::new()),
            park: ParkSwitch::new(),
            entered: Handshake::new(),
        }
    }

    /// A clock whose [`Tick::Park`] workers block on `switch`, so the test that
    /// armed them can release every one at teardown (no leaked threads). All of a
    /// test's parked workers can share one switch.
    pub(crate) fn parkable(ticks: impl IntoIterator<Item = Tick>, switch: Arc<ParkSwitch>) -> Self {
        Self {
            start: Instant::now(),
            script: Mutex::new(ticks.into_iter().collect()),
            waits: Mutex::new(Vec::new()),
            park: switch,
            entered: Handshake::new(),
        }
    }

    /// The durations handed to [`Clock::wait`] so far, in call order (see the
    /// `waits` field).
    pub(crate) fn waits(&self) -> Vec<Duration> {
        self.waits.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// The latch a [`Tick::UntilStop`] wait flips as it enters its spin — block on it
    /// to know the wait is parked before flipping the stop from another thread.
    pub(crate) fn entered(&self) -> Handshake {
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
            script.pop_front().unwrap_or(Tick::UntilStop)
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
/// triggers read civil time through this to compute their next-fire gap with zero
/// real time or zone files. Each `civil_now` pops the next scripted time; once the
/// script is exhausted it repeats the last value (so a `drive` loop that re-reads
/// the clock after its scripted ticks does not panic). The `tz` argument is recorded
/// so a test can prove the schedule's zone was threaded through.
///
/// [`civil_now`]: WallClock::civil_now
pub(crate) struct FakeWallClock {
    times: Mutex<VecDeque<CivilTime>>,
    last: Mutex<CivilTime>,
    seen_tz: Mutex<Vec<String>>,
}

impl FakeWallClock {
    /// A wall clock driven by `times`, returned one per `civil_now` call (the last
    /// repeating once the script is exhausted). `times` must be non-empty.
    pub(crate) fn new(times: impl IntoIterator<Item = CivilTime>) -> Self {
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
    pub(crate) fn seen_zones(&self) -> Vec<String> {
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

/// One scripted step a [`FakeFsWatch`] replays from a [`WatchScript`], modelling
/// what a real file-watch source would do on the next `next_events` call.
#[derive(Debug, Clone)]
enum WatchStep {
    /// Return this batch of raw events immediately.
    Events(Vec<PathEvent>),
    /// Block on the passed token until it is flipped, then return `Interrupted` —
    /// the "quiet window" case: in an armed wait the debounce timer flips the
    /// debounce-scoped child, so this returns `Interrupted` = "fire".
    Quiet,
    /// Return `Interrupted` immediately — the stop-at-source case during an idle
    /// block (the real stop is already flipped).
    Interrupted,
    /// Flip the **real** run stop (captured on the first call), then block until the
    /// passed token is flipped (the cascade reaches the debounce child) and return
    /// `Interrupted` — a real shutdown arriving while armed.
    StopThenInterrupted,
}

/// A scripted, OS-free [`FsWatch`] source for the `watch` trigger tests: it replays
/// a [`WatchScript`] of [`WatchStep`]s, one per `next_events` call, so the whole
/// filter + debounce + single-slot path is exercised with **no real filesystem**
/// (exactly as [`FakeClock`] does for time and [`FakeWallClock`] for the calendar).
///
/// It holds the trigger's real run stop so a [`WatchStep::StopThenInterrupted`] step
/// can model a graceful shutdown that arrives mid-window. The trigger hands
/// `next_events` a fire-scoped *child* of the run stop (the `[t]` gate wake), so the
/// arg can no longer be scraped for the run stop — flipping a child never cascades
/// back up to its parent, so the real stop must be injected here.
pub(crate) struct FakeFsWatch {
    steps: Mutex<VecDeque<WatchStep>>,
    run_stop: StopToken,
    /// Flipped as a blocking step ([`WatchStep::Quiet`]) parks, so a test firing from
    /// another thread can prove the fire arrived *during* the block.
    entered: Handshake,
}

/// A builder for a [`FakeFsWatch`]'s scripted [`WatchStep`] sequence — reads in test
/// order (`.events(..).quiet().interrupted()`), one step consumed per `next_events`.
#[derive(Default)]
pub(crate) struct WatchScript {
    steps: Vec<WatchStep>,
}

impl WatchScript {
    /// An empty script.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// The next `next_events` returns this batch of events immediately.
    pub(crate) fn events(mut self, events: Vec<PathEvent>) -> Self {
        self.steps.push(WatchStep::Events(events));
        self
    }

    /// The next (armed) `next_events` blocks until the debounce child is flipped,
    /// then returns `Interrupted` — i.e. the quiet window elapsed and the trigger
    /// fires.
    pub(crate) fn quiet(mut self) -> Self {
        self.steps.push(WatchStep::Quiet);
        self
    }

    /// The next `next_events` returns `Interrupted` immediately (the real stop is
    /// flipped during an idle block).
    pub(crate) fn interrupted(mut self) -> Self {
        self.steps.push(WatchStep::Interrupted);
        self
    }

    /// The next (armed) `next_events` flips the real run stop, then returns
    /// `Interrupted` — a graceful shutdown arriving while a debounce window is open.
    pub(crate) fn stop_then_interrupted(mut self) -> Self {
        self.steps.push(WatchStep::StopThenInterrupted);
        self
    }
}

impl FakeFsWatch {
    /// A fake source replaying `script`, one step per `next_events` call, over the
    /// trigger's real run `run_stop` (held so a `StopThenInterrupted` step can flip
    /// it). An exhausted script behaves like an idle block that ends on stop.
    pub(crate) fn new(script: WatchScript, run_stop: StopToken) -> Self {
        Self {
            steps: Mutex::new(script.steps.into_iter().collect()),
            run_stop,
            entered: Handshake::new(),
        }
    }

    /// The latch a blocking `next_events` flips as it parks — block on it to know the
    /// source read is genuinely blocked before firing from another thread.
    pub(crate) fn entered(&self) -> Handshake {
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
            // "the window went quiet" → the trigger fires.
            Some(WatchStep::Quiet) => {
                self.entered.signal();
                block_until_stopped(stop);
                WatchOutcome::Interrupted
            }
            // A real shutdown arriving mid-window: flip the real run stop, which
            // cascades into the debounce child `stop`, then report `Interrupted`. The
            // trigger disambiguates by reading the real stop and drains without firing.
            Some(WatchStep::StopThenInterrupted) => {
                self.run_stop.stop();
                block_until_stopped(stop);
                WatchOutcome::Interrupted
            }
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
    /// Return [`DeliveryOutcome::Fired`] immediately — an authenticated request arrived.
    Fired,
    /// Return [`DeliveryOutcome::Interrupted`] immediately — the stop-at-source case
    /// (the real stop is already flipped, or the server drained).
    Interrupted,
    /// Block on the passed token until it is flipped, then return `Interrupted` — the
    /// idle-block case a force-fire (`[t]`) wakes: the trigger's `[t]` gate flips the
    /// wake child, so this returns `Interrupted` and the trigger disambiguates it as a
    /// force-fire (the wake child flipped, not the real stop).
    Blocked,
    /// Flip the **real** run stop (captured on the first call), then block until the
    /// passed token is flipped (the cascade reaches the wake child) and return
    /// `Interrupted` — a real shutdown arriving while blocked on the source.
    StopThenInterrupted,
}

/// A scripted, OS-free [`WebhookSource`] for the `webhook` trigger tests: it replays a
/// [`DeliveryScript`] of [`DeliveryStep`]s, one per `next_delivery` call, so the whole
/// fire + single-slot coalescing path is exercised with **no real HTTP server** (exactly
/// as [`FakeFsWatch`] does for the filesystem and [`FakeClock`] for time).
///
/// It holds the trigger's real run stop so a [`DeliveryStep::StopThenInterrupted`] step
/// can model a graceful shutdown arriving mid-block. The trigger hands `next_delivery` a
/// fire-scoped *child* of the run stop (the `[t]` gate wake), so the arg can no longer be
/// scraped for the run stop — flipping a child never cascades back up to its parent, so
/// the real stop must be injected here.
pub(crate) struct FakeWebhookSource {
    steps: Mutex<VecDeque<DeliveryStep>>,
    run_stop: StopToken,
    /// Flipped as a blocking step ([`DeliveryStep::Blocked`]) parks, so a test firing
    /// from another thread can prove the fire arrived *during* the block.
    entered: Handshake,
}

/// A builder for a [`FakeWebhookSource`]'s scripted [`DeliveryStep`] sequence — reads in
/// test order (`.fired().interrupted()`), one step consumed per `next_delivery`.
#[derive(Default)]
pub(crate) struct DeliveryScript {
    steps: Vec<DeliveryStep>,
}

impl DeliveryScript {
    /// An empty script.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// The next `next_delivery` returns `Fired` immediately (an authenticated request).
    pub(crate) fn fired(mut self) -> Self {
        self.steps.push(DeliveryStep::Fired);
        self
    }

    /// The next `next_delivery` returns `Interrupted` immediately (the source drains).
    pub(crate) fn interrupted(mut self) -> Self {
        self.steps.push(DeliveryStep::Interrupted);
        self
    }

    /// The next `next_delivery` blocks until the wake child is flipped, then returns
    /// `Interrupted` — the idle block a `[t]` force-fire wakes.
    pub(crate) fn blocked(mut self) -> Self {
        self.steps.push(DeliveryStep::Blocked);
        self
    }

    /// The next `next_delivery` flips the real run stop, then returns `Interrupted` — a
    /// graceful shutdown arriving while the trigger is blocked on the source.
    pub(crate) fn stop_then_interrupted(mut self) -> Self {
        self.steps.push(DeliveryStep::StopThenInterrupted);
        self
    }
}

impl FakeWebhookSource {
    /// A fake source replaying `script`, one step per `next_delivery` call, over the
    /// trigger's real run `run_stop` (held so a `StopThenInterrupted` step can flip it).
    /// An exhausted script behaves like an idle block that ends on stop.
    pub(crate) fn new(script: DeliveryScript, run_stop: StopToken) -> Self {
        Self {
            steps: Mutex::new(script.steps.into_iter().collect()),
            run_stop,
            entered: Handshake::new(),
        }
    }

    /// The latch a blocking `next_delivery` flips as it parks — block on it to know the
    /// source read is genuinely blocked before firing from another thread.
    pub(crate) fn entered(&self) -> Handshake {
        self.entered.clone()
    }
}

impl WebhookSource for FakeWebhookSource {
    fn next_delivery(&self, stop: &StopToken) -> DeliveryOutcome {
        let step = lock(&self.steps).pop_front();
        match step {
            Some(DeliveryStep::Fired) => DeliveryOutcome::Fired,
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
            // disambiguates by reading the real stop and drains without firing.
            Some(DeliveryStep::StopThenInterrupted) => {
                self.run_stop.stop();
                block_until_stopped(stop);
                DeliveryOutcome::Interrupted
            }
        }
    }
}

/// A [`SignalSource`] that hands out a fixed number of interrupts, then blocks
/// forever (so a watcher's extra read parks rather than panicking).
pub(crate) struct ScriptedSignals {
    remaining: Mutex<usize>,
    idle: Condvar,
    /// How many exhausted reads have parked on `idle` — bumped under the `remaining`
    /// lock, so a registered waiter is direct evidence the read is blocked.
    waiters: Counter,
}

impl ScriptedSignals {
    /// A source that yields `count` interrupts, then blocks.
    pub(crate) fn new(count: usize) -> Self {
        Self {
            remaining: Mutex::new(count),
            idle: Condvar::new(),
            waiters: Counter::default(),
        }
    }

    /// Block until at least `n` exhausted reads have parked on the idle wait.
    pub(crate) fn await_waiters(&self, n: usize) {
        self.waiters.await_at_least(n);
    }
}

impl SignalSource for ScriptedSignals {
    fn next_interrupt(&self) -> Interrupt {
        let mut remaining = self.remaining.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if *remaining > 0 {
                *remaining -= 1;
                return Interrupt;
            }
            self.waiters.bump();
            remaining = self.idle.wait(remaining).unwrap_or_else(|p| p.into_inner());
        }
    }
}

/// A [`ProcessGroups`] double recording whether `kill_all` was called and the
/// run tokens `kill_group`/`kill_group_now` were asked to cut short.
#[derive(Default)]
pub(crate) struct MockProcessGroups {
    kills: AtomicUsize,
    killed_groups: Mutex<Vec<String>>,
}

impl MockProcessGroups {
    /// A double that has not yet been asked to kill anything.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Whether `kill_all` was called at least once.
    pub(crate) fn killed(&self) -> bool {
        self.kills.load(Ordering::SeqCst) > 0
    }

    /// The run tokens `kill_group` was called with, in order.
    pub(crate) fn killed_groups(&self) -> Vec<String> {
        self.killed_groups
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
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

    fn kill_all(&self) {
        self.kills.fetch_add(1, Ordering::SeqCst);
    }
}

/// A [`StepsRunner`] that counts fires and returns a fixed [`Signal`].
pub(crate) struct CountingRunner {
    runs: AtomicUsize,
    reply: Signal,
}

impl CountingRunner {
    /// A runner that returns [`Signal::Proceed`] on each fire.
    pub(crate) fn new() -> Self {
        Self {
            runs: AtomicUsize::new(0),
            reply: Signal::Proceed,
        }
    }

    /// How many times [`StepsRunner::run_once`] was called.
    pub(crate) fn runs(&self) -> usize {
        self.runs.load(Ordering::SeqCst)
    }
}

impl StepsRunner for CountingRunner {
    fn run_once(&self, _base: &RunContext) -> Signal {
        self.runs.fetch_add(1, Ordering::SeqCst);
        self.reply.clone()
    }

    fn run_body(&self, _base: &RunContext, body: &[Step]) -> Signal {
        // An empty body (the default `init`/`cleanup`) is an immediate Proceed and
        // is *not* counted as a fire — so a service with empty lifecycle bodies
        // counts exactly as before. A non-empty body is treated as one fire,
        // mirroring `run_once`.
        if body.is_empty() {
            return Signal::Proceed;
        }
        self.runs.fetch_add(1, Ordering::SeqCst);
        self.reply.clone()
    }
}

/// A [`StepsRunner`] that records, in call order, each lifecycle body it was
/// asked to run — tagged by a recording [`Step`] the test plants in the body — so
/// a supervisor test can assert the `init → on_trigger* → cleanup` ordering and
/// that `cleanup` ran on every exit path.
///
/// It also lets a body be marked to **fault** (an `init` fault gates the drive,
/// §5) by planting a sentinel step, and records the per-run sandbox stack so a
/// test can confirm `init`/`cleanup` ran under the service sandbox (§7).
pub(crate) struct RecordingRunner {
    /// The tag of each body run, in call order (e.g. `"init"`, `"fire"`, `"cleanup"`).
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
    pub(crate) fn new() -> Self {
        Self {
            seen: Arc::new(Mutex::new(Vec::new())),
            faulting: HashSet::new(),
            faulting_once: Arc::new(Mutex::new(HashSet::new())),
            sandboxes: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// A runner where any body tagged `tag` faults when run.
    pub(crate) fn faulting_on(tag: &str) -> Self {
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
    pub(crate) fn faulting_once_on(tag: &str) -> Self {
        let this = Self::new();
        lock(&this.faulting_once).insert(tag.to_string());
        this
    }

    /// A handle to the ordered tag log (shared with the runner so a test reads it
    /// after the supervisor consumed the runner).
    pub(crate) fn log(&self) -> Arc<Mutex<Vec<String>>> {
        Arc::clone(&self.seen)
    }

    /// A handle to the ordered per-run sandbox log.
    pub(crate) fn sandbox_log(&self) -> Arc<Mutex<Vec<crate::sandbox::SandboxStack>>> {
        Arc::clone(&self.sandboxes)
    }

    /// Build a one-step body tagged `tag` (a `run_cmd` whose text is the tag): the
    /// runner reads the tag back from the body so a test can label each lifecycle
    /// block and later assert the order they ran in.
    pub(crate) fn body(tag: &str) -> Vec<Step> {
        vec![Step::RunCmd {
            cmd: tag.to_string(),
            timeout: None,
            detached: false,
        }]
    }

    fn record(&self, base: &RunContext, body: &[Step]) -> Signal {
        let tag = match body.first() {
            Some(Step::RunCmd { cmd, .. }) => cmd.clone(),
            // An empty body (default init/cleanup) is an un-tagged no-op: record
            // nothing and proceed, so the default service behaves as before.
            _ => return Signal::Proceed,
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
        self.record(base, &Self::body("fire"))
    }

    fn run_body(&self, base: &RunContext, body: &[Step]) -> Signal {
        self.record(base, body)
    }
}

/// A [`Reporter`] double recording every observed event as a tagged string, in
/// call order (ADR-0024) — so a supervisor/interp test can assert the
/// `service_armed → fire_started → step_entered* → fire_ok/fire_failed` sequence.
/// `Mutex`-backed and shared via [`RecordingReporter::events`] so a test reads the
/// log after the supervisor has consumed the service.
#[derive(Default)]
pub(crate) struct RecordingReporter {
    events: Arc<Mutex<Vec<String>>>,
}

impl RecordingReporter {
    /// A fresh recorder.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// A handle to the ordered event log, shared with the recorder.
    pub(crate) fn events(&self) -> Arc<Mutex<Vec<String>>> {
        Arc::clone(&self.events)
    }
}

impl Reporter for RecordingReporter {
    fn service_armed(&self, service: &str) {
        lock(&self.events).push(format!("armed:{service}"));
    }
    fn service_paused(&self, service: &str, paused: bool) {
        lock(&self.events).push(format!("paused:{service}:{paused}"));
    }
    fn service_stopping(&self, _service: &str) {
        // Inert here: a graceful drain flips `Running → Stopping` and emits this
        // before the joiner posts `paused`, so recording it would splice a
        // `stopping:svc` entry into the drain-spanning exact-match vectors these
        // supervisor tests assert. The drain-emission proof uses a dedicated
        // `StoppingRecorder` (see the supervisor tests) instead.
    }
    fn fire_started(&self, service: &str) {
        lock(&self.events).push(format!("fire_started:{service}"));
    }
    fn step_entered(&self, service: &str, breadcrumb: &str) {
        lock(&self.events).push(format!("step:{service}:{breadcrumb}"));
    }
    fn fire_ok(&self, service: &str, _elapsed: Duration) {
        // Supervisor tests assert event order/identity by name only; the
        // engine-measured `elapsed` is irrelevant to them, so it is ignored.
        lock(&self.events).push(format!("fire_ok:{service}"));
    }
    fn fire_failed(&self, service: &str, reason: &str, _elapsed: Duration) {
        lock(&self.events).push(format!("fire_failed:{service}:{reason}"));
    }
    fn agent_finished(
        &self,
        _service: &str,
        _turns: Option<u32>,
        _tokens: Option<u64>,
        _cost: Option<f64>,
    ) {
        // Inert here: supervisor tests assert event order/identity by name, and a
        // `run_agent` now emits this on every Finished — recording it would inject a
        // spurious event into those exact-match vectors. The usage fold is covered by
        // the tui model tests, not these.
    }
    fn service_error(&self, service: &str, reason: &str) {
        lock(&self.events).push(format!("service_error:{service}:{reason}"));
    }
    fn service_crashed(&self, service: &str, reason: &str) {
        lock(&self.events).push(format!("crashed:{service}:{reason}"));
    }
    fn service_abandoned(&self, service: &str, reason: &str) {
        // Fires only on a manual `Force`, never on a drain, so recording it does not
        // perturb the drain-spanning exact-match vectors.
        lock(&self.events).push(format!("abandoned:{service}:{reason}"));
    }
    fn quit_requested(&self, service: &str) {
        // Fires only on the `afkd_quit` step, never on a drain, so recording
        // it does not perturb the drain-spanning exact-match vectors.
        lock(&self.events).push(format!("quit_requested:{service}"));
    }
    fn reload_requested(&self, service: &str) {
        // Fires only on the `afkd_reload` step, never on a drain, so recording
        // it does not perturb the drain-spanning exact-match vectors.
        lock(&self.events).push(format!("reload_requested:{service}"));
    }
}

/// Build a minimal [`Agent`] shell named `name` for interpreter tests: a generic
/// test worker kind, the default deadline, and no vendor settings.
pub(crate) fn agent(name: &str) -> Agent {
    Agent {
        name: name.to_string(),
        namespace: String::new(),
        line: 1,
        worker_kind: "test-worker".into(),
        timeout: Dur::from_secs(3600),
        skills: Vec::new(),
        settings: SettingsTree::default(),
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
        assert!(matches!(signals.next_interrupt(), Interrupt));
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
        assert!(cmds.run("echo hi", &ctx).status.succeeded());
        // Exhausted script defaults to success.
        assert!(cmds.run("echo bye", &ctx).status.succeeded());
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
    fn counting_runner_counts_fires_and_non_empty_bodies() {
        let runner = CountingRunner::new();
        let ctx = ctx();
        assert_eq!(runner.runs(), 0);
        assert!(matches!(runner.run_once(&ctx), Signal::Proceed));
        assert_eq!(runner.runs(), 1);
        // An empty lifecycle body proceeds without counting.
        assert!(matches!(runner.run_body(&ctx, &[]), Signal::Proceed));
        assert_eq!(runner.runs(), 1);
        // A non-empty body counts as one fire.
        let body = [Step::RunCmd {
            cmd: "x".to_string(),
            timeout: None,
            detached: false,
        }];
        assert!(matches!(runner.run_body(&ctx, &body), Signal::Proceed));
        assert_eq!(runner.runs(), 2);
    }

    #[test]
    fn recording_runner_records_tags_faults_and_skips_untagged() {
        let runner = RecordingRunner::faulting_on("boom");
        let ctx = ctx();
        // A `run_once` records the implicit "fire" tag and proceeds.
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
        assert!(matches!(runner.run_body(&ctx, &[]), Signal::Proceed));
        assert_eq!(
            *lock(&runner.log()),
            vec!["fire".to_string(), "init".to_string(), "boom".to_string()]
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
        assert_eq!(*lock(&runner.log()), vec!["fire".to_string()]);
    }
}
