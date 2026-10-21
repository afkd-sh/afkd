//! The no-overlap rule the engine's `drive` loops keep (ADR-0016 §4; matches
//! `interval`, ADR-0005), and the operator run-now gate they share.
//!
//! A service runs its `on_trigger` body **strictly serially**: a run that arrives
//! while a previous run is in flight does not start a second concurrent run, it sets
//! a single pending **slot** — a flag, not a count, so a burst of runs during one
//! run coalesces into exactly **one** follow-up. This is engine-side trigger
//! behaviour; no `on_trigger` body or provider reasons about concurrency, and there
//! is no DSL knob.
//!
//! Nothing here holds that slot: every `drive` loop (`interval`, the calendar
//! triggers, `watch`, `webhook`) is single-threaded and synchronous (wait/read → run →
//! wait/read), so a second run cannot start while one is in flight, and whatever
//! arrives mid-run is buffered by the loop's source and read on its next beat, where it
//! collapses into exactly one follow-up.
//!
//! ## The [`RunGate`]: an operator `[t]` forced run riding the same wake path
//!
//! [`RunGate`] is the shared seam that lets the operator's `[t]` key force an
//! immediate run of **any** started, idle service, whatever its trigger kind. Every
//! trigger's drive loop already blocks on a stop-aware wait ([`crate::clock::Clock::wait`],
//! or the watch source); the gate rides that *same* wake by handing each wait a
//! **run-scoped child** of the loop's [`StopToken`](crate::sync::StopToken). A
//! [`request`](RunGate::request) — routed in from the supervisor's `Run` dispatch —
//! flips that child so the blocked wait returns at once, and the loop disambiguates a
//! real stop from a run by reading the parent stop ([`crate::trigger::wait_or_run_now`]).
//!
//! The child is deliberately **not** the loop's own stop: flipping a child notifies
//! only the child's condvar, so an in-run `sleep` (blocked on the run's stop) is never
//! shortened by a run request — the forced run and graceful-stop paths stay isolated. Runs
//! still never overlap: the gate only *wakes* the synchronous drive loop, which takes
//! the pending run on its next beat, so a forced run is at most one sequential extra
//! run, never a parallel one.

use std::sync::Mutex;

use crate::sync::{lock, StopToken};

/// The operator run-now gate for one drive loop (the `[t]` key seam).
///
/// Shared behind a trigger's retained `Arc<dyn Trigger>`, so a run routed in from the
/// supervisor's `Run` dispatch reaches the live drive across re-arms. It holds a single
/// pending flag plus the **run-scoped child** the loop's current wait is blocked on, so
/// a [`request`](Self::request) can wake that wait immediately without perturbing the
/// run's own stop (see the module docs). The gate carries no schedule and no clock — the
/// drive loop owns those; the gate only records "a run is pending" and wakes the wait.
#[derive(Default)]
pub struct RunGate {
    inner: Mutex<GateInner>,
}

/// The gate's shared state: whether a run is pending, and the child token the drive
/// loop's current wait is parked on (so a mid-wait `request` can flip it).
#[derive(Default)]
struct GateInner {
    /// A run is pending: the drive loop runs once on its next beat. A flag, not a
    /// count — a burst of `[t]` presses during one run collapses to one follow-up.
    pending: bool,
    /// The run-scoped child the loop's current wait is blocked on, installed by
    /// [`RunGate::begin_wait`] and cleared by [`RunGate::end_wait`]. `None` between
    /// beats; flipping it (a `request`) wakes only this wait, never the run's stop.
    wake: Option<StopToken>,
}

impl RunGate {
    /// A fresh gate with no pending run and no installed wait.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record an operator run and wake a blocked drive wait immediately — the producer
    /// half, called from a trigger's [`Trigger::run_now`](crate::trigger::Trigger::run_now).
    /// Sets the pending flag (honoured even if no wait is currently installed, so a run
    /// arriving between beats is not lost) and flips the installed wake child, if any.
    pub fn request(&self) {
        let mut inner = lock(&self.inner);
        inner.pending = true;
        if let Some(wake) = &inner.wake {
            wake.stop();
        }
    }

    /// Install the run-scoped child the loop's next wait will block on, returning it.
    /// A child of `stop` (so a real stop cascades in and drains the wait); if a run is
    /// already pending it is born flipped, so the wait returns at once and never misses
    /// a run that arrived between beats (or in the UI-gate race).
    pub(crate) fn begin_wait(&self, stop: &StopToken) -> StopToken {
        let mut inner = lock(&self.inner);
        let child = stop.child();
        if inner.pending {
            child.stop();
        }
        inner.wake = Some(child.clone());
        child
    }

    /// Clear the installed wake child once the loop's wait has returned. A later
    /// `request` before the next [`Self::begin_wait`] still sets the pending flag, so
    /// the run is honoured on the next beat.
    pub(crate) fn end_wait(&self) {
        lock(&self.inner).wake = None;
    }

    /// Take the pending run: clear the flag and report whether one was queued.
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

    #[test]
    fn gate_request_sets_a_pending_run_taken_once() {
        // A `request` (the operator pressed `t`) records one pending run; `take`
        // reports it exactly once, then the gate is empty again — a burst coalesces to
        // one.
        let gate = RunGate::new();
        gate.request();
        gate.request();
        assert!(gate.take(), "a requested run is pending");
        assert!(!gate.take(), "and only one — the gate is now empty");
    }

    #[test]
    fn gate_begin_wait_after_a_request_returns_an_already_flipped_child() {
        // A run that arrived between beats (or in the UI-gate race) must not be missed:
        // the next `begin_wait` returns a child born flipped, so the wait returns at once.
        let gate = RunGate::new();
        let stop = StopToken::new();
        gate.request();
        let child = gate.begin_wait(&stop);
        assert!(
            child.is_stopped(),
            "a pending run flips the installed child"
        );
        assert!(!stop.is_stopped(), "the loop's own stop is untouched");
    }

    #[test]
    fn gate_request_during_a_wait_flips_the_installed_child() {
        // A run arriving while the drive is parked wakes it immediately by flipping the
        // installed wake child — and only that child, never the loop's stop.
        let gate = RunGate::new();
        let stop = StopToken::new();
        let child = gate.begin_wait(&stop);
        assert!(!child.is_stopped(), "no run yet: the wait blocks");
        gate.request();
        assert!(child.is_stopped(), "the request wakes the installed wait");
        assert!(
            !stop.is_stopped(),
            "an in-run sleep on the stop is not perturbed"
        );
    }

    #[test]
    fn gate_end_wait_clears_the_installed_child() {
        // Once a wait returns, `end_wait` clears the installed child so a later `request`
        // between beats flips nothing (only sets the flag) — honoured on the next
        // `begin_wait`, which then returns a flipped child.
        let gate = RunGate::new();
        let stop = StopToken::new();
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
    }
}
