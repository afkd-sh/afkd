//! The workspace's synchronization primitives: the cooperative stop token shared
//! between the supervisor and a service loop, the poison-recovering lock helpers
//! every crate's guarded state takes its guard through, and the period a
//! stop-flag loop polls at.
//!
//! This is concrete synchronization *implementation* (a `Mutex<bool>` + a
//! `Condvar`, `lock()`, a `Duration`), not a seam the adapters implement, so it
//! lives in its own leaf module rather than alongside the seam traits (ADR-0005
//! decision 8 / the engine SoC critique N1). Both the real and the fake
//! [`crate::clock::Clock`] build their interruptible wait on [`StopToken`], and
//! every crate above — `system`, `forge`, `app`, and the forge vendors through
//! `afkd_forge::lock` — takes its guards through [`lock`] here rather than
//! keeping a copy.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard, Weak};
use std::time::Duration;

use crate::clock::WaitOutcome;

// Note: `StopToken::child` is the public API ADR-0009 §8 needs —
// a *scoped child* token that observes its parent (it is flipped, and its waiters
// woken, the moment the parent is flipped) yet can also be flipped on its own.
// An `in_parallel` runs its branches under a child stop so a flip on the run's
// stop propagates into the branches, while the block can *also* flip the child
// itself to cancel the remaining siblings on the first branch fault. The token
// carries two levels — a drain's or a service stop's wind-down and an abandon's
// cancel — and the child cascades each separately. A daemon quit adds a third
// thing on top, the hold, which only the service thread's park reads and which no
// child inherits.

/// A cooperative stop flag shared between the supervisor and a service loop.
///
/// It carries **two levels**, because a service going down and a service being
/// abandoned ask for different things:
///
/// - **Wind-down** ([`StopToken::wind_down`], read by [`StopToken::is_stopped`]):
///   take no new work. A drain, a service stop and a restart flip only this. The
///   trigger loop, its clock waits, the queue-lane wait, a claim commit point and
///   the attempt loop read it, and so does every interruptible wait inside a run,
///   so a `sleep` returns early on a drain or a stop while the run in flight
///   carries on to its end.
/// - **Cancel** ([`StopToken::stop`], read by [`StopToken::is_cancelled`]):
///   abandon the work in hand. An abandon (`afkd stop --abandon`) flips it, and
///   the wind-down with it, and so does `parallel`'s fail-fast on its branch
///   child. The evaluator's per-statement check reads it, so only an abandon
///   cuts a run at its next statement.
///
/// A daemon quit winds down through a **hold** ([`StopToken::hold`]) rather than a
/// bare wind-down: the same wind-down, plus an instruction to the service thread to
/// park before its `on_stop` ([`StopToken::park_while_held`]) until the drain
/// [releases](StopToken::release) it — so no service tears down what it keeps alive
/// while a run anywhere is still in flight. A cancel cuts the hold.
///
/// Either flip wakes any [`crate::clock::Clock::wait`] blocked on it immediately,
/// without killing children. Cloning shares the same underlying flags.
#[derive(Clone, Default)]
pub struct StopToken {
    inner: Arc<StopInner>,
}

impl std::fmt::Debug for StopToken {
    /// Report only the current flag values; the `Condvar` and `Arc` internals
    /// are not meaningful to print.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = lock(&self.inner.state);
        f.debug_struct("StopToken")
            .field("stopped", &state.stopped)
            .field("cancelled", &state.cancelled)
            .field("held", &state.held)
            .finish()
    }
}

#[derive(Default)]
struct StopInner {
    /// The flags and the registered children, behind one lock so a flip reaches
    /// this token and every child it has handed out atomically.
    state: Mutex<StopState>,
    woken: Condvar,
}

#[derive(Default)]
struct StopState {
    /// Whether this token is winding down: flipped by a wind-down or a cancel.
    stopped: bool,
    /// Whether this token is cancelled: flipped by a cancel only. Implies `stopped`.
    cancelled: bool,
    /// Whether a daemon quit holds this token's service thread before its `on_stop`
    /// (set by [`StopToken::hold`], cleared by [`StopToken::release`]). Never
    /// cascaded: only the service thread parks, never a run's scoped children.
    held: bool,
    /// The notice [`StopToken::park_while_held`] gives, once, when the service
    /// thread parks under the hold — the drain's "this one has nothing in flight".
    on_park: Option<Box<dyn FnOnce() + Send>>,
    /// Whether the service thread is parked in [`StopToken::park_while_held`] now.
    parked: bool,
    /// Children linked to this token (ADR-0009 §8). A flip here flips each of
    /// them at the same level and wakes their waiters, so a parent flip
    /// propagates into every scoped child without a watcher thread. A cancelled
    /// token drops its links (a later child is born cancelled); a token only
    /// wound down keeps them, so a later cancel still reaches every child. The
    /// link is **weak**: once a
    /// child's `StopToken` handle(s) all drop, its `StopInner` is freed and the
    /// `Weak` here no longer upgrades, so it is pruned (on the next registration
    /// or cascade) and the list stays bounded to live children.
    children: Vec<Weak<StopInner>>,
}

impl StopToken {
    /// A fresh, un-flipped token.
    pub fn new() -> Self {
        Self::default()
    }

    /// Cancel the token — an abandon, or a `parallel` sibling cancel — and wake
    /// every waiter: both levels flip, so [`StopToken::is_stopped`] and
    /// [`StopToken::is_cancelled`] both hold. Cascades into every linked child,
    /// so a parent-stop propagates into each scoped child (ADR-0009 §8).
    pub fn stop(&self) {
        flip(&self.inner, true);
    }

    /// Wind the token down — a daemon drain, or a service stop or restart — and
    /// wake every waiter: only [`StopToken::is_stopped`] flips, so nothing new
    /// starts and every interruptible wait returns early, while the code in
    /// flight is not cancelled. Cascades into every linked child at the same
    /// level, and keeps the links, so a later [`StopToken::stop`] still cancels
    /// them.
    pub fn wind_down(&self) {
        flip(&self.inner, false);
    }

    /// Wind the token down for a daemon quit and **hold** its service thread: the
    /// [`StopToken::wind_down`] flip, plus an instruction to the thread to park in
    /// [`StopToken::park_while_held`] before its `on_stop` until a
    /// [`StopToken::release`] (or a cancel) frees it. `on_park` is called once, by
    /// the thread, as it parks.
    ///
    /// The hold is set before the wind-down flips, so a thread whose drive returns
    /// because of *this* wind-down always finds it.
    pub fn hold(&self, on_park: impl FnOnce() + Send + 'static) {
        {
            let mut state = lock(&self.inner.state);
            state.held = true;
            state.on_park = Some(Box::new(on_park));
        }
        flip(&self.inner, false);
    }

    /// Lift a [`StopToken::hold`]: the parked service thread wakes and goes on to
    /// its `on_stop`. The token stays wound down, so the wake can never read as an
    /// elapsed [`StopToken::wait_timeout`].
    pub fn release(&self) {
        let mut state = lock(&self.inner.state);
        state.held = false;
        state.on_park = None;
        self.inner.woken.notify_all();
    }

    /// The service thread's one park point before its `on_stop`. Without a hold it
    /// returns `true` at once, whatever the cancel level — a service stop, a restart
    /// and an abandon never park. Under a hold it gives the `on_park` notice and
    /// blocks until a [`StopToken::release`] (`true`: run `on_stop`) or a cancel
    /// (`false`: a force quit cut the hold, so `on_stop` is skipped).
    pub fn park_while_held(&self) -> bool {
        let on_park = {
            let mut state = lock(&self.inner.state);
            if !state.held {
                return true;
            }
            state.parked = true;
            state.on_park.take()
        };
        // Called with the lock dropped: the notice may block on its own channel.
        if let Some(on_park) = on_park {
            on_park();
        }
        let mut state = lock(&self.inner.state);
        while state.held && !state.cancelled {
            state = self
                .inner
                .woken
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        state.parked = false;
        !state.cancelled
    }

    /// Whether the service thread is parked under a hold right now — the
    /// supervisor tests' barrier for "this service reached the end of its work".
    #[cfg(test)]
    pub(crate) fn is_parked(&self) -> bool {
        lock(&self.inner.state).parked
    }

    /// Whether the token is winding down — by a wind-down or a cancel. The level a
    /// reader wants when it decides whether to *start* something: a poll, a
    /// claim, an attempt, a round, or another turn of an interruptible wait.
    pub fn is_stopped(&self) -> bool {
        lock(&self.inner.state).stopped
    }

    /// Whether the token is cancelled — by a cancel only, never by a wind-down.
    /// The level a reader wants when it decides whether to *abandon* the work in
    /// hand: the evaluator's per-statement check and `parallel`'s launch loop.
    pub fn is_cancelled(&self) -> bool {
        lock(&self.inner.state).cancelled
    }

    /// A **scoped child** of this token (ADR-0009 §8): a fresh token that flips —
    /// and whose waiters wake — the moment *this* (parent) token is flipped, at
    /// the same level, yet can also be flipped on its own (via
    /// [`StopToken::stop`]) without touching the parent.
    ///
    /// An `in_parallel` runs each branch under a child of the run's stop: a flip
    /// on the run's stop propagates into the branches (§4), and the block flips
    /// the child itself to cooperatively cancel the remaining siblings on the
    /// first branch fault (§4) — both observed through the same child token a
    /// branch's interruptible `sleep`/wait blocks on.
    ///
    /// A child of a parent *already* cancelled is born cancelled and not linked.
    /// A child of a parent only wound down is born wound down and **is** linked,
    /// so the parent's later cancel still reaches it.
    /// The link is **weak** and bounded to live children: when the returned
    /// child's `StopToken` handle(s) all drop (e.g. when a parallel block's scope
    /// ends), its `StopInner` is freed, so the dead weak link is pruned from the
    /// parent here (and on cascade). The `children` list therefore never grows
    /// past the count of currently-live children, even across a long-lived
    /// parent that hands out many short-lived children.
    pub fn child(&self) -> StopToken {
        let child = StopToken::new();
        let mut state = lock(&self.inner.state);
        if state.cancelled {
            // Parent already cancelled: start the child cancelled too. No link is
            // kept — a born-cancelled child needs no cascade.
            flip(&child.inner, true);
        } else {
            if state.stopped {
                // Parent wound down: so is the child, and it stays linked below.
                flip(&child.inner, false);
            }
            // Prune links to children that have since dropped, then register.
            state.children.retain(|c| c.strong_count() > 0);
            state.children.push(Arc::downgrade(&child.inner));
        }
        child
    }

    /// Block up to `dur`, returning [`WaitOutcome::Interrupted`] the moment the
    /// token is flipped (or if it was already flipped). Real and fake clocks
    /// build their interruptible wait on this.
    pub fn wait_timeout(&self, dur: Duration) -> WaitOutcome {
        let state = lock(&self.inner.state);
        if state.stopped {
            return WaitOutcome::Interrupted;
        }
        let (state, _timeout) = self
            .inner
            .woken
            .wait_timeout(state, dur)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.stopped {
            WaitOutcome::Interrupted
        } else {
            WaitOutcome::Elapsed
        }
    }
}

/// Flip one `StopInner`: set its wind-down flag (and its cancel flag when
/// `cancel`), wake its waiters, and cascade into every child it has handed out
/// (each of which cascades into its own children). Run under no held lock from
/// the caller; takes each level's lock in turn.
fn flip(inner: &Arc<StopInner>, cancel: bool) {
    let children: Vec<Arc<StopInner>> = {
        let mut state = lock(&inner.state);
        state.stopped = true;
        state.cancelled |= cancel;
        inner.woken.notify_all();
        if state.cancelled {
            // Take the children out: once cancelled, the parent need not keep the
            // links (children created afterward are born cancelled, so no further
            // cascade is needed), and dropping the weak refs here clears the list.
            std::mem::take(&mut state.children)
                .iter()
                .filter_map(Weak::upgrade)
                .collect()
        } else {
            // Only wound down: keep the live links, so a later cancel still
            // reaches each child, and prune the dead ones.
            state.children.retain(|c| c.strong_count() > 0);
            state.children.iter().filter_map(Weak::upgrade).collect()
        }
    };
    for child in children {
        flip(&child, cancel);
    }
}

/// How long a stop-flag loop parks between checks, so a flipped [`StopToken`] or
/// shutdown flag is honoured promptly without busy-spinning the CPU. The one
/// number every such loop in the daemon shares — the control-wire accept loop, the
/// webhook accept/delivery loops, and the filesystem watcher's drain.
pub const STOP_POLL: Duration = Duration::from_millis(50);

/// Lock a mutex, recovering the guard even if a previous holder panicked.
///
/// Every caller's guarded state is plain data — a flag, a `Vec`, a recorded
/// table — carrying no torn invariant, so recovering the guard is correct rather
/// than a papered-over bug, and it keeps each
/// `#![deny(clippy::unwrap_used, clippy::expect_used)]` crate free of
/// `unwrap`/`expect` on a fallible path.
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Read-lock an `RwLock`, recovering the guard even if a previous holder panicked
/// — the [`lock`] rule for the reader half of a shared table.
pub fn read_lock<T>(m: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    m.read().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Write-lock an `RwLock`, recovering the guard even if a previous holder
/// panicked — the [`lock`] rule for the writer half of a shared table.
pub fn write_lock<T>(m: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    m.write().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_token_reports_and_wakes() {
        let token = StopToken::new();
        assert!(!token.is_stopped());
        // Already flipped => immediate Interrupted, no real waiting.
        token.stop();
        assert!(token.is_stopped());
        assert_eq!(
            token.wait_timeout(Duration::from_secs(3600)),
            WaitOutcome::Interrupted
        );
    }

    #[test]
    fn stop_token_clone_shares_flag() {
        let a = StopToken::new();
        let b = a.clone();
        a.stop();
        assert!(b.is_stopped());
    }

    #[test]
    fn parent_stop_propagates_into_a_child() {
        // A child flips — and its waiters wake — when the parent flips (ADR-0009
        // §8): graceful shutdown propagates into an `in_parallel`'s branches.
        let parent = StopToken::new();
        let child = parent.child();
        assert!(!child.is_stopped());
        parent.stop();
        assert!(child.is_stopped());
        // A child wait returns Interrupted at once now the parent (hence child) is
        // flipped — the same wait a branch's `sleep` blocks on.
        assert_eq!(
            child.wait_timeout(Duration::from_secs(3600)),
            WaitOutcome::Interrupted
        );
    }

    #[test]
    fn a_child_can_be_flipped_without_touching_the_parent() {
        // The block flips the child to cancel siblings on the first fault; the
        // parent run stop must stay un-flipped (the run is not shutting down).
        let parent = StopToken::new();
        let child = parent.child();
        child.stop();
        assert!(child.is_stopped());
        assert!(!parent.is_stopped(), "the parent run stop is untouched");
    }

    #[test]
    fn dropped_children_do_not_accumulate() {
        // A long-lived parent (per-service-lifetime stop) hands out many
        // short-lived children — one per `in_parallel` block per run. Each
        // child's handle drops at the end of its scope, so its weak link must be
        // pruned: the `children` list stays bounded to live children, it does NOT
        // grow with the number of blocks ever run.
        let parent = StopToken::new();
        for _ in 0..100 {
            let child = parent.child();
            // `child` drops here, freeing its `StopInner`.
            let _ = child;
        }
        // One more registration prunes the 100 dead weak links, then adds itself.
        let live = parent.child();
        assert_eq!(
            lock(&parent.inner.state).children.len(),
            1,
            "dead weak links must be pruned; only the one live child remains"
        );
        // A wind-down keeps the links but prunes the dead ones as it cascades: a
        // drained parent that still hands out children stays bounded too.
        for _ in 0..100 {
            let _ = parent.child();
        }
        parent.wind_down();
        assert_eq!(
            lock(&parent.inner.state).children.len(),
            1,
            "a wind-down prunes dead weak links and keeps the live one"
        );
        assert!(live.is_stopped());
    }

    #[test]
    fn a_child_of_an_already_stopped_parent_starts_stopped() {
        // Stamping a branch under a child after the run already stopped must not
        // lose the stop: the child is born flipped.
        let parent = StopToken::new();
        parent.stop();
        let child = parent.child();
        assert!(child.is_stopped());
        assert!(child.is_cancelled());
    }

    #[test]
    fn wait_timeout_elapses_when_not_flipped() {
        // The token is never flipped, so a real (short, capped) wait runs the
        // blocking branch and returns Elapsed once the deadline passes — the
        // "interval ran normally" path a service loop takes between runs.
        let token = StopToken::new();
        assert_eq!(
            token.wait_timeout(Duration::from_millis(20)),
            WaitOutcome::Elapsed
        );
        assert!(!token.is_stopped());
    }

    #[test]
    fn wait_timeout_wakes_mid_wait_when_flipped() {
        // A flip from another thread cuts a pending wait short — the
        // graceful-shutdown-during-a-pending-interval path. Sequenced with a second,
        // test-owned token rather than a sleep: the waiter flips `ready` in the two
        // instructions before it enters `wait_timeout`, and this thread blocks on
        // `ready` (production API throughout, no polling).
        //
        // Two honest limits, so nobody reads more into this than it proves. (a) The
        // handshake does not *guarantee* the blocking branch is taken: if `other.stop()`
        // wins the race to the flag, `wait_timeout` returns `Interrupted` on the
        // fast path instead. That branch's coverage belongs to the sibling
        // `wait_timeout_elapses_when_not_flipped`, which can never take the fast path;
        // the contract here is "a flip cuts a pending wait short". (b) That contract is
        // asserted rather than assumed by bounding the waiter's wall-clock span well
        // below the 3600s timeout, so a regression that let the wait run to term fails
        // loudly instead of hanging CI for an hour.
        let token = StopToken::new();
        let other = token.clone();
        let ready = StopToken::new();
        let entered = ready.clone();
        let waiter = std::thread::spawn(move || {
            entered.stop();
            let started = std::time::Instant::now();
            // A long timeout the flip below must cut short well before it elapses.
            (
                token.wait_timeout(Duration::from_secs(3600)),
                started.elapsed(),
            )
        });
        ready.wait_timeout(Duration::from_secs(3600));
        other.stop();
        let (outcome, waited) = waiter.join().unwrap();
        assert_eq!(outcome, WaitOutcome::Interrupted);
        assert!(
            waited < Duration::from_secs(60),
            "the flip cut the wait short, it did not run to term: {waited:?}"
        );
    }

    #[test]
    fn lock_recovers_a_poisoned_guard() {
        // Poison the mutex: a thread panics while holding it.
        let m = Arc::new(Mutex::new(7));
        let poisoner = Arc::clone(&m);
        std::thread::spawn(move || {
            let _guard = poisoner.lock().unwrap();
            panic!("poison the lock");
        })
        .join()
        .expect_err("the poisoning thread panics");
        assert!(m.is_poisoned());

        // The helper still yields the guard, with the data intact.
        assert_eq!(*lock(&m), 7);

        // The `RwLock` siblings recover the same way: a writer panics holding the
        // lock, and both halves still hand back a guard over intact data.
        let rw = Arc::new(RwLock::new(vec!["alpha".to_string()]));
        let poisoner = Arc::clone(&rw);
        std::thread::spawn(move || {
            let _guard = poisoner.write().unwrap();
            panic!("poison the rwlock");
        })
        .join()
        .expect_err("the poisoning thread panics");
        assert!(rw.is_poisoned());

        assert_eq!(read_lock(&rw).as_slice(), ["alpha".to_string()]);
        write_lock(&rw).push("beta".to_string());
        assert_eq!(
            read_lock(&rw).as_slice(),
            ["alpha".to_string(), "beta".to_string()]
        );
    }

    #[test]
    fn debug_reports_the_flags() {
        // The Debug impl prints only the current flag values, both levels.
        let token = StopToken::new();
        assert!(format!("{token:?}").contains("stopped: false, cancelled: false"));
        token.wind_down();
        assert!(format!("{token:?}").contains("stopped: true, cancelled: false"));
        token.stop();
        assert!(format!("{token:?}").contains("stopped: true, cancelled: true"));
    }

    #[test]
    fn stop_flips_both_levels() {
        // An abandon gives up the work in hand: it winds down and cancels.
        let token = StopToken::new();
        assert!(!token.is_cancelled());
        token.stop();
        assert!(token.is_stopped());
        assert!(token.is_cancelled());
    }

    #[test]
    fn wind_down_flips_stopped_not_cancelled_and_wakes_waiters() {
        // A drain: nothing new starts and a pending wait returns at once, but the
        // run in flight is not cancelled. Sequenced with a test-owned `ready`
        // token, as `wait_timeout_wakes_mid_wait_when_flipped` is.
        let token = StopToken::new();
        let other = token.clone();
        let ready = StopToken::new();
        let entered = ready.clone();
        let waiter = std::thread::spawn(move || {
            entered.stop();
            let started = std::time::Instant::now();
            (
                token.wait_timeout(Duration::from_secs(3600)),
                started.elapsed(),
            )
        });
        ready.wait_timeout(Duration::from_secs(3600));
        other.wind_down();
        let (outcome, waited) = waiter.join().unwrap();
        assert_eq!(outcome, WaitOutcome::Interrupted);
        assert!(waited < Duration::from_secs(60), "{waited:?}");
        assert!(other.is_stopped());
        assert!(!other.is_cancelled(), "a wind-down never cancels");
        // A wind-down after a wind-down is a no-op, and a stop still cancels.
        other.wind_down();
        assert!(!other.is_cancelled());
        other.stop();
        assert!(other.is_cancelled());
    }

    #[test]
    fn a_wind_down_cascades_into_a_child_and_a_later_stop_still_cancels_it() {
        // A drain or a service stop on the run's token winds a `parallel` block's
        // branches down too, and an abandon after it must still reach them: the
        // link survives the wind-down.
        let parent = StopToken::new();
        let child = parent.child();
        let grandchild = child.child();
        parent.wind_down();
        for token in [&child, &grandchild] {
            assert!(token.is_stopped());
            assert!(!token.is_cancelled());
            assert_eq!(
                token.wait_timeout(Duration::from_secs(3600)),
                WaitOutcome::Interrupted
            );
        }
        assert_eq!(lock(&parent.inner.state).children.len(), 1, "still linked");
        parent.stop();
        assert!(child.is_cancelled());
        assert!(grandchild.is_cancelled());
        assert!(
            lock(&parent.inner.state).children.is_empty(),
            "a cancel drops the links"
        );
    }

    #[test]
    fn a_child_of_a_wound_down_parent_is_born_wound_down_not_cancelled() {
        // A `parallel` block that starts during a drain: its branches launch
        // (not cancelled), but their waits return early (wound down), and the
        // child is linked so the parent's later cancel reaches it.
        let parent = StopToken::new();
        parent.wind_down();
        let child = parent.child();
        assert!(child.is_stopped());
        assert!(!child.is_cancelled());
        parent.stop();
        assert!(child.is_cancelled());
    }

    #[test]
    fn a_child_stop_leaves_a_wound_down_parent_uncancelled() {
        // The block's sibling cancel during a drain cancels its own branches
        // only: the run stays wound down, not cancelled.
        let parent = StopToken::new();
        parent.wind_down();
        let child = parent.child();
        child.stop();
        assert!(child.is_cancelled());
        assert!(parent.is_stopped());
        assert!(!parent.is_cancelled());
    }

    /// Poll `cond` until it holds or ten seconds pass — a bounded barrier on another
    /// thread's progress that cannot hang CI.
    fn eventually(cond: impl Fn() -> bool) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            if cond() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        cond()
    }

    #[test]
    fn a_hold_winds_down_and_parks_until_released() {
        // A daemon quit: the service takes no new work (wound down, not cancelled),
        // its thread parks before `on_stop` and says so once, and the release lets it
        // go on to `on_stop`.
        let token = StopToken::new();
        let notices = Arc::new(Mutex::new(0));
        let counted = Arc::clone(&notices);
        token.hold(move || *lock(&counted) += 1);
        assert!(token.is_stopped());
        assert!(!token.is_cancelled(), "a hold never cancels");
        assert!(format!("{token:?}").contains("held: true"));
        let parker = token.clone();
        let parked = std::thread::spawn(move || parker.park_while_held());
        assert!(eventually(|| token.is_parked()), "the thread parks");
        assert_eq!(*lock(&notices), 1, "the park notice fires once");
        assert!(!parked.is_finished(), "a held park waits for the release");
        token.release();
        assert!(parked.join().unwrap(), "a release lets on_stop run");
        assert!(!token.is_parked());
        assert!(token.is_stopped(), "a release leaves the token wound down");
        // Released, the park point is a no-op and the notice is spent.
        assert!(token.park_while_held());
        assert_eq!(*lock(&notices), 1);
    }

    #[test]
    fn a_cancel_frees_a_held_park_and_reports_skip() {
        // A second interrupt during the hold: the cancel wakes the parked thread and
        // tells it to skip `on_stop`.
        let token = StopToken::new();
        token.hold(|| {});
        let parker = token.clone();
        let parked = std::thread::spawn(move || parker.park_while_held());
        assert!(eventually(|| token.is_parked()));
        token.stop();
        assert!(!parked.join().unwrap(), "a cancelled hold skips on_stop");
        assert!(!token.is_parked());
    }

    #[test]
    fn park_without_a_hold_returns_at_once_even_cancelled() {
        // A service stop, a restart and an abandon never hold: the park point lets
        // `on_stop` run straight away, cancelled or not.
        let token = StopToken::new();
        assert!(token.park_while_held());
        token.wind_down();
        assert!(token.park_while_held());
        token.stop();
        assert!(token.park_while_held());
    }

    #[test]
    fn a_hold_winds_children_down_but_does_not_hold_them() {
        // A run's scoped children see the quit's wind-down, but only the service
        // thread parks: a child's park point is a no-op.
        let parent = StopToken::new();
        let child = parent.child();
        parent.hold(|| {});
        assert!(child.is_stopped());
        assert!(!child.is_cancelled());
        assert!(child.park_while_held());
    }
}
