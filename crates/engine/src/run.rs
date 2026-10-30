//! The no-overlap rule the engine's drive loops keep, and the operator run-now gate they
//! share. Every drive loop is single-threaded and synchronous, so a second run cannot
//! start while one is in flight; whatever arrives mid-run is buffered by the loop's source
//! and collapses into one follow-up.
//!
//! The [`RunGate`] lets the `[t]` key force a run of any idle service by handing each wait
//! a run-scoped child of the loop's stop token. A request flips only that child, so an
//! in-run `sleep`, blocked on the run's own stop, is never shortened by it.

use std::sync::Mutex;

use crate::sync::{lock, StopToken};

/// The operator run-now gate for one drive loop: a pending flag plus the run-scoped child
/// the loop's current wait is blocked on. Shared behind the retained trigger, so a
/// request reaches the live drive across re-arms.
#[derive(Default)]
pub struct RunGate {
    inner: Mutex<GateInner>,
}

impl std::fmt::Debug for RunGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunGate").finish_non_exhaustive()
    }
}

/// Whether a run is pending, and the child token the current wait is parked on.
#[derive(Default)]
struct GateInner {
    /// A run is pending. A flag, not a count: a burst of `[t]` presses collapses to one.
    pending: bool,
    /// The run-scoped child the loop's current wait is blocked on; `None` between beats.
    wake: Option<StopToken>,
}

impl RunGate {
    /// A fresh gate with no pending run and no installed wait.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records an operator run and wakes a blocked wait at once. The flag is set even with no
    /// wait installed, so a run arriving between beats is not lost.
    pub fn request(&self) {
        let mut inner = lock(&self.inner);
        inner.pending = true;
        if let Some(wake) = &inner.wake {
            wake.stop();
        }
    }

    /// Installs the child of `stop` the loop's next wait blocks on. With a run already
    /// pending it is born flipped, so the wait returns at once.
    pub(crate) fn begin_wait(&self, stop: &StopToken) -> StopToken {
        let mut inner = lock(&self.inner);
        let child = stop.child();
        if inner.pending {
            child.stop();
        }
        inner.wake = Some(child.clone());
        child
    }

    /// Clears the installed wake child once the loop's wait has returned.
    pub(crate) fn end_wait(&self) {
        lock(&self.inner).wake = None;
    }

    /// Takes the pending run: clears the flag and reports whether one was queued.
    pub fn take(&self) -> bool {
        let mut inner = lock(&self.inner);
        let was = inner.pending;
        inner.pending = false;
        was
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One gate through its lifecycle. A burst of requests coalesces to one pending run,
    /// taken once. A request made between beats lands on the next `begin_wait` as a child
    /// born flipped, so it is not missed. A request during a wait flips the installed child
    /// (only that child, never the loop's own stop). After `end_wait` a request flips no
    /// stale child.
    #[test]
    fn the_run_gate_hands_one_pending_run_to_one_wait() {
        let gate = RunGate::new();
        let stop = StopToken::new();
        gate.request();
        gate.request();
        assert!(gate.take(), "a requested run is pending");
        assert!(!gate.take(), "and only one: the gate is now empty");

        let child = gate.begin_wait(&stop);
        assert!(!child.is_stopped(), "no run yet: the wait blocks");
        gate.request();
        assert!(child.is_stopped(), "the request wakes the installed wait");
        assert!(!stop.is_stopped(), "the loop's own stop is untouched");
        gate.end_wait();
        assert!(gate.take());

        let stale = gate.begin_wait(&stop);
        gate.end_wait();
        gate.request();
        assert!(
            !stale.is_stopped(),
            "the cleared child is no longer flipped"
        );
        let child = gate.begin_wait(&stop);
        assert!(
            child.is_stopped(),
            "the between-beats run lands on the next wait"
        );
        assert!(!stop.is_stopped());
    }
}
