//! The workspace's synchronization primitives: the cooperative stop token shared between
//! the supervisor and a service loop, the poison-recovering lock helpers every crate takes
//! its guards through, and the period a stop-flag loop polls at.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard, Weak};
use std::time::Duration;

use crate::clock::WaitOutcome;

/// A cooperative stop flag shared between the supervisor and a service loop, with two
/// levels because a service going down and one being abandoned ask for different things:
///
/// - wind-down ([`StopToken::wind_down`], read by [`StopToken::is_stopped`]): take no new
///   work. A drain, a service stop and a restart flip only this, so interruptible waits
///   return early while the run in flight carries on to its end;
/// - cancel ([`StopToken::stop`], read by [`StopToken::is_cancelled`]): abandon the work
///   in hand. An abandon and `parallel`'s fail-fast flip it, and the evaluator ends the
///   run at its next statement.
///
/// Either flip wakes a blocked wait at once, without killing children. Clones share flags.
#[derive(Clone, Default)]
pub struct StopToken {
    inner: Arc<StopInner>,
}

impl std::fmt::Debug for StopToken {
    /// Reports only the current flag values.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = lock(&self.inner.state);
        f.debug_struct("StopToken")
            .field("stopped", &state.stopped)
            .field("cancelled", &state.cancelled)
            .finish()
    }
}

#[derive(Default)]
struct StopInner {
    /// The flags and the registered children, behind one lock so a flip reaches this token
    /// and every child atomically.
    state: Mutex<StopState>,
    woken: Condvar,
}

#[derive(Default)]
struct StopState {
    /// Whether this token is winding down, by a wind-down or a cancel.
    stopped: bool,
    /// Whether this token is cancelled; implies `stopped`.
    cancelled: bool,
    /// Children linked to this token, flipped at the same level with no watcher thread. A
    /// cancelled token drops its links; a wound-down one keeps them so a later cancel still
    /// reaches every child. Links are weak and pruned once a child drops, so the list stays
    /// bounded to live children.
    children: Vec<Weak<StopInner>>,
}

impl StopToken {
    /// A fresh, un-flipped token.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Cancels the token and wakes every waiter: both levels flip, cascading into every child.
    pub fn stop(&self) {
        flip(&self.inner, true);
    }

    /// Winds the token down and wakes every waiter: only [`StopToken::is_stopped`] flips. It
    /// cascades at the same level and keeps the links, so a later cancel still reaches them.
    pub fn wind_down(&self) {
        flip(&self.inner, false);
    }

    /// Whether the token is winding down, the level a reader checks before starting
    /// something: a poll, a claim, an attempt, another wait.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        lock(&self.inner.state).stopped
    }

    /// Whether the token is cancelled, the level a reader checks before abandoning work in
    /// hand: the evaluator's per-statement check and `parallel`'s launch loop.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        lock(&self.inner.state).cancelled
    }

    /// A scoped child: it flips at the same level the moment this token does, yet can also
    /// be flipped on its own. A `parallel` runs each branch under one, so it can cancel the
    /// remaining siblings on the first fault. A child of a cancelled parent is born
    /// cancelled and unlinked; of a wound-down parent, born wound down and linked.
    #[must_use]
    pub fn child(&self) -> Self {
        let child = Self::new();
        let mut state = lock(&self.inner.state);
        if state.cancelled {
            // A born-cancelled child needs no link.
            flip(&child.inner, true);
        } else {
            if state.stopped {
                flip(&child.inner, false);
            }
            state.children.retain(|c| c.strong_count() > 0);
            state.children.push(Arc::downgrade(&child.inner));
        }
        child
    }

    /// Blocks up to `dur`, returning [`WaitOutcome::Interrupted`] the moment the token is
    /// flipped, or at once if it already is.
    #[expect(
        clippy::must_use_candidate,
        reason = "a poll loop sleeps on it and reads is_stopped() next, so it may drop the outcome"
    )]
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

/// Flips one `StopInner` at the given level, wakes its waiters, and cascades into its
/// children; takes each level's lock in turn.
fn flip(inner: &Arc<StopInner>, cancel: bool) {
    let children: Vec<Arc<StopInner>> = {
        let mut state = lock(&inner.state);
        state.stopped = true;
        state.cancelled |= cancel;
        inner.woken.notify_all();
        if state.cancelled {
            // Once cancelled the links are not needed: later children are born cancelled.
            std::mem::take(&mut state.children)
                .iter()
                .filter_map(Weak::upgrade)
                .collect()
        } else {
            // Only wound down: keep the live links, so a later cancel still reaches them.
            state.children.retain(|c| c.strong_count() > 0);
            state.children.iter().filter_map(Weak::upgrade).collect()
        }
    };
    for child in children {
        flip(&child, cancel);
    }
}

/// How long a stop-flag loop parks between checks: prompt without busy-spinning.
pub const STOP_POLL: Duration = Duration::from_millis(50);

/// Locks a mutex, recovering the guard even if a previous holder panicked. Every caller's
/// guarded state is plain data with no torn invariant, so recovering is correct, and it
/// keeps the `unwrap`-denying crates free of `expect` on a fallible path.
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Read-locks an `RwLock`, recovering the guard as [`lock`] does.
pub fn read_lock<T>(m: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    m.read().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Write-locks an `RwLock`, recovering the guard as [`lock`] does.
pub fn write_lock<T>(m: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    m.write().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One row per sequence of flips on a parent and its child, and the four flags after:
    /// (parent stopped, parent cancelled, child stopped, child cancelled). A stop
    /// (abandon) flips both levels; a wind-down (drain) flips `stopped` only. Both
    /// cascade down to a child, whether it was born before or after (a branch stamped
    /// after the run stopped is born flipped), and a later stop still reaches a wound-down
    /// child. Nothing propagates up: a child's stop (the block cancelling its siblings on
    /// the first fault) leaves the run's own token as it was. A stopped child's wait
    /// returns at once.
    #[test]
    fn a_stop_tree_propagates_down_and_never_up() {
        #[derive(Clone, Copy, Debug)]
        enum Op {
            Born,
            ParentStop,
            ParentWindDown,
            ChildStop,
        }
        use Op::*;
        type Flags = (bool, bool, bool, bool);
        let rows: &[(&[Op], Flags)] = &[
            (&[Born], (false, false, false, false)),
            (&[Born, ParentStop], (true, true, true, true)),
            (&[Born, ChildStop], (false, false, true, true)),
            (&[ParentStop, Born], (true, true, true, true)),
            (&[Born, ParentWindDown], (true, false, true, false)),
            (
                &[Born, ParentWindDown, ParentWindDown],
                (true, false, true, false),
            ),
            (
                &[Born, ParentWindDown, ParentStop],
                (true, true, true, true),
            ),
            (&[ParentWindDown, Born], (true, false, true, false)),
            (
                &[ParentWindDown, Born, ParentStop],
                (true, true, true, true),
            ),
            (
                &[ParentWindDown, Born, ChildStop],
                (true, false, true, true),
            ),
        ];
        for (ops, expected) in rows {
            let parent = StopToken::new();
            let mut child = None;
            for op in *ops {
                match op {
                    Born => child = Some(parent.child()),
                    ParentStop => parent.stop(),
                    ParentWindDown => parent.wind_down(),
                    ChildStop => child.as_ref().unwrap().stop(),
                }
            }
            let child = child.unwrap();
            let flags = (
                parent.is_stopped(),
                parent.is_cancelled(),
                child.is_stopped(),
                child.is_cancelled(),
            );
            assert_eq!(flags, *expected, "{ops:?}");
            if child.is_stopped() {
                assert_eq!(
                    child.wait_timeout(Duration::from_secs(3600)),
                    WaitOutcome::Interrupted,
                    "{ops:?}"
                );
            }
        }

        // The cascade reaches a grandchild, and the link survives a wind-down so an
        // abandon after a drain still reaches a `parallel` block's branches. A cancel
        // drops the links.
        let parent = StopToken::new();
        let child = parent.child();
        let grandchild = child.child();
        parent.wind_down();
        assert!(grandchild.is_stopped() && !grandchild.is_cancelled());
        assert_eq!(lock(&parent.inner.state).children.len(), 1, "still linked");
        parent.stop();
        assert!(grandchild.is_cancelled());
        assert!(lock(&parent.inner.state).children.is_empty());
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
    fn wait_timeout_wakes_mid_wait_when_flipped() {
        // Never flipped, a real (short, capped) wait runs the blocking branch and returns
        // Elapsed once the deadline passes: the "interval ran normally" path a service
        // loop takes between runs.
        let token = StopToken::new();
        assert_eq!(
            token.wait_timeout(Duration::from_millis(20)),
            WaitOutcome::Elapsed
        );

        // A flip from another thread, a stop or a drain's wind-down, cuts a pending wait
        // short: the graceful-shutdown-during-a-pending-interval path. Sequenced with a
        // second, test-owned token rather than a sleep: the waiter flips `ready` in the
        // two instructions before it enters `wait_timeout`, and this thread blocks on
        // `ready` (production API throughout, no polling).
        //
        // Two honest limits, so nobody reads more into this than it proves. (a) The
        // handshake does not *guarantee* the blocking branch is taken: if the flip wins
        // the race to the flag, `wait_timeout` returns `Interrupted` on the fast path
        // instead; the Elapsed leg above is the one that can never take it. The contract
        // here is "a flip cuts a pending wait short". (b) That contract is asserted
        // rather than assumed by bounding the waiter's wall-clock span well below the
        // 3600s timeout, so a regression that let the wait run to term fails loudly
        // instead of hanging CI for an hour.
        type Flip = (&'static str, fn(&StopToken));
        let flips: [Flip; 2] = [
            ("stop", StopToken::stop),
            ("wind_down", StopToken::wind_down),
        ];
        for (label, flip) in flips {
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
            flip(&other);
            let (outcome, waited) = waiter.join().unwrap();
            assert_eq!(outcome, WaitOutcome::Interrupted, "{label}");
            assert!(
                waited < Duration::from_secs(60),
                "{label}: the flip cut the wait short, it did not run to term: {waited:?}"
            );
        }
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
        let rw = Arc::new(RwLock::new(vec!["alpha".to_owned()]));
        let poisoner = Arc::clone(&rw);
        std::thread::spawn(move || {
            let _guard = poisoner.write().unwrap();
            panic!("poison the rwlock");
        })
        .join()
        .expect_err("the poisoning thread panics");
        assert!(rw.is_poisoned());

        assert_eq!(read_lock(&rw).as_slice(), ["alpha".to_owned()]);
        write_lock(&rw).push("beta".to_owned());
        assert_eq!(
            read_lock(&rw).as_slice(),
            ["alpha".to_owned(), "beta".to_owned()]
        );
    }
}
