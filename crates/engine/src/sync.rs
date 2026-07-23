//! The cooperative stop primitive shared between the supervisor and a service
//! loop.
//!
//! This is concrete synchronization *implementation* (a `Mutex<bool>` + a
//! `Condvar`), not a seam the adapters implement, so it lives in its own leaf
//! module rather than alongside the seam traits (ADR-0005 decision 8 / the
//! engine SoC critique N1). Both the real and the fake [`crate::clock::Clock`]
//! build their interruptible wait on it.

use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::Duration;

use crate::clock::WaitOutcome;

// Note: `StopToken::child` is the new public API this slice adds —
// a *scoped child* token that observes its parent (it is flipped, and its waiters
// woken, the moment the parent is flipped) yet can also be flipped on its own.
// ADR-0009 §4/§8 needs exactly this: an `in_parallel` runs its branches under a
// child stop so a graceful-shutdown flip on the run's stop propagates into the
// branches, while the block can *also* flip the child itself to cancel the
// remaining siblings on the first branch fault.

/// A cooperative stop flag shared between the supervisor and a service loop.
///
/// Flipping it (`stop`) wakes any [`crate::clock::Clock::wait`] blocked on it
/// immediately, so a graceful shutdown cancels pending interval waits without
/// killing children. Cloning shares the same underlying flag.
#[derive(Clone, Default)]
pub struct StopToken {
    inner: Arc<StopInner>,
}

impl std::fmt::Debug for StopToken {
    /// Report only the current flag value; the `Condvar` and `Arc` internals are
    /// not meaningful to print.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StopToken")
            .field("stopped", &self.is_stopped())
            .finish()
    }
}

#[derive(Default)]
struct StopInner {
    /// The flag and the registered children, behind one lock so a `stop()` flips
    /// this token and every child it has handed out atomically.
    state: Mutex<StopState>,
    woken: Condvar,
}

#[derive(Default)]
struct StopState {
    /// Whether this token has been flipped.
    stopped: bool,
    /// Children linked to this token (ADR-0009 §8). A `stop()` here flips each of
    /// them and wakes their waiters, so a parent-stop propagates into every
    /// scoped child without a watcher thread. The link is **weak**: once a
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

    /// Flip the token and wake every waiter — and cascade into every linked
    /// child, so a parent-stop propagates into each scoped child (ADR-0009 §8).
    pub fn stop(&self) {
        flip(&self.inner);
    }

    /// Whether the token has been flipped.
    pub fn is_stopped(&self) -> bool {
        lock(&self.inner.state).stopped
    }

    /// A **scoped child** of this token (ADR-0009 §8): a fresh token that flips —
    /// and whose waiters wake — the moment *this* (parent) token is flipped, yet
    /// can also be flipped on its own (via [`StopToken::stop`]) without touching
    /// the parent.
    ///
    /// An `in_parallel` runs each branch under a child of the run's stop: a
    /// graceful-shutdown flip on the run's stop propagates into the branches
    /// (§4), and the block flips the child itself to cooperatively cancel the
    /// remaining siblings on the first branch fault (§4) — both observed through
    /// the same child token a branch's interruptible `sleep`/wait blocks on.
    ///
    /// If the parent is *already* stopped, the child is created already stopped.
    /// The link is **weak** and bounded to live children: when the returned
    /// child's `StopToken` handle(s) all drop (e.g. when a parallel block's scope
    /// ends), its `StopInner` is freed, so the dead weak link is pruned from the
    /// parent here (and on cascade). The `children` list therefore never grows
    /// past the count of currently-live children, even across a long-lived
    /// parent that hands out many short-lived children.
    pub fn child(&self) -> StopToken {
        let child = StopToken::new();
        let mut state = lock(&self.inner.state);
        if state.stopped {
            // Parent already stopped: start the child stopped too. No link is
            // kept — a born-stopped child needs no cascade.
            flip(&child.inner);
        } else {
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

/// Flip one `StopInner`: set its flag, wake its waiters, and cascade into every
/// child it has handed out (each of which cascades into its own children). Run
/// under no held lock from the caller; takes each level's lock in turn.
fn flip(inner: &Arc<StopInner>) {
    let children = {
        let mut state = lock(&inner.state);
        state.stopped = true;
        inner.woken.notify_all();
        // Take the children out: once flipped, the parent need not keep the
        // links (children created afterward are born stopped, so no further
        // cascade is needed), and dropping the weak refs here clears the list.
        std::mem::take(&mut state.children)
    };
    // Upgrade each weak link; cascade into the live children and drop the dead.
    for child in children {
        if let Some(child) = child.upgrade() {
            flip(&child);
        }
    }
}

/// Lock a mutex, recovering the guard even if a previous holder panicked.
///
/// The stop state is a flag plus a child list; a poisoned lock carries no torn
/// invariant, so recovering the guard is correct here and keeps the pure crate
/// free of `unwrap`/`expect` on a fallible path.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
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
        // short-lived children — one per `in_parallel` block per fire. Each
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
        let _ = live;
    }

    #[test]
    fn a_child_of_an_already_stopped_parent_starts_stopped() {
        // Stamping a branch under a child after the run already stopped must not
        // lose the stop: the child is born flipped.
        let parent = StopToken::new();
        parent.stop();
        let child = parent.child();
        assert!(child.is_stopped());
    }

    #[test]
    fn wait_timeout_elapses_when_not_flipped() {
        // The token is never flipped, so a real (short, capped) wait runs the
        // blocking branch and returns Elapsed once the deadline passes — the
        // "interval fired normally" path a service loop takes between fires.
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
    fn debug_reports_the_flag() {
        // The Debug impl prints only the current flag value.
        let token = StopToken::new();
        assert!(format!("{token:?}").contains("stopped: false"));
        token.stop();
        assert!(format!("{token:?}").contains("stopped: true"));
    }
}
