//! The no-overlap, single-slot fire coalescing helper shared by the engine's
//! `drive` loops (ADR-0016 §4; matches `interval`, ADR-0005).
//!
//! A service runs its `on_trigger` body **strictly serially**: a fire that arrives
//! while a previous run is in flight does not start a second concurrent run, it sets
//! a single pending **slot** — a flag, not a count, so a burst of fires during one
//! run coalesces into exactly **one** follow-up. This is engine-side trigger
//! behaviour; no `on_trigger` body or provider reasons about concurrency, and there
//! is no DSL knob.
//!
//! [`FireSlot`] is the pure state machine for that single slot — the **state shape**
//! of "one fire pending," unit-tested in isolation. It is **not** what makes runs
//! serial: every `drive` loop that uses it (`interval`, `daily`/`hourly`, and
//! `watch`) is itself single-threaded and synchronous (wait/read → run → wait/read),
//! so a second run cannot start while one is in flight — the no-overlap guarantee
//! comes from that synchronous loop, not from the slot being a `Copy bool`. The slot
//! is just the shared vocabulary for the coalescing rule: the place a loop records a
//! fire that arrives (or was buffered) mid-run so it collapses a burst into exactly
//! one follow-up. Because each loop owns its slot and never shares it across threads,
//! a plain `Copy` flag is sufficient and correct.
//!
//! ## The [`FireGate`]: an operator `[t]` force-fire riding the same wake path
//!
//! [`FireGate`] is the shared seam that lets the operator's `[t]` key force an
//! immediate run of **any** started, idle service, whatever its trigger kind. Every
//! trigger's drive loop already blocks on a stop-aware wait ([`crate::clock::Clock::wait`],
//! or the watch source); the gate rides that *same* wake by handing each wait a
//! **fire-scoped child** of the loop's [`StopToken`](crate::sync::StopToken). A
//! [`request`](FireGate::request) — routed in from the supervisor's `Fire` dispatch —
//! flips that child so the blocked wait returns at once, and the loop disambiguates a
//! real stop from a fire by reading the parent stop ([`crate::trigger::wait_or_fire`]).
//!
//! The child is deliberately **not** the loop's own stop: flipping a child notifies
//! only the child's condvar, so an in-run `sleep` (blocked on the run's stop) is never
//! shortened by a fire — the force-fire and graceful-stop paths stay isolated. Runs
//! still never overlap: the gate only *wakes* the synchronous drive loop, which takes
//! the pending fire on its next beat, so a forced run is at most one sequential extra
//! run, never a parallel one.

/// A single pending-fire slot: holds **at most one** queued fire behind an
/// in-flight run (ADR-0016 §4).
///
/// The slot is a boolean flag, not a counter: marking it while it is already set is
/// a no-op (the burst coalesces). Taking it clears it and reports whether one fire
/// was pending — exactly one follow-up run, then re-evaluate.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FireSlot {
    pending: bool,
}

impl FireSlot {
    /// An empty slot (no fire pending).
    pub fn new() -> Self {
        Self { pending: false }
    }

    /// Mark a fire pending. Idempotent: a second mark before [`Self::take`] is a
    /// no-op, so a burst of fires during one run collapses to the single slot.
    pub fn mark(&mut self) {
        self.pending = true;
    }

    /// Whether a fire is currently pending. **No production reader**: production drives the
    /// slot through [`mark`](Self::mark) / [`take`](Self::take) alone, and only this
    /// module's tests peek. A change decides whether it gains one or is ripped out.
    pub fn is_pending(self) -> bool {
        self.pending
    }

    /// Take the pending fire: clear the slot and report whether one was queued. A
    /// run completing with the slot set runs exactly **one** more time, then
    /// re-evaluates against a now-empty slot.
    pub fn take(&mut self) -> bool {
        let was = self.pending;
        self.pending = false;
        was
    }
}

use std::sync::Mutex;

use crate::sync::StopToken;

/// The operator force-fire gate for one drive loop (the `[t]` key seam).
///
/// Shared behind a trigger's retained `Arc<dyn Trigger>`, so a fire routed in from the
/// supervisor's `Fire` dispatch reaches the live drive across re-arms. It holds a single
/// pending flag plus the **fire-scoped child** the loop's current wait is blocked on, so
/// a [`request`](Self::request) can wake that wait immediately without perturbing the
/// run's own stop (see the module docs). The gate carries no schedule and no clock — the
/// drive loop owns those; the gate only records "a fire is pending" and wakes the wait.
#[derive(Default)]
pub struct FireGate {
    inner: Mutex<GateInner>,
}

/// The gate's shared state: whether a fire is pending, and the child token the drive
/// loop's current wait is parked on (so a mid-wait `request` can flip it).
#[derive(Default)]
struct GateInner {
    /// A fire is pending: the drive loop runs once on its next beat. A flag, not a
    /// count — a burst of `[t]` presses during one run collapses to one follow-up.
    pending: bool,
    /// The fire-scoped child the loop's current wait is blocked on, installed by
    /// [`FireGate::begin_wait`] and cleared by [`FireGate::end_wait`]. `None` between
    /// beats; flipping it (a `request`) wakes only this wait, never the run's stop.
    wake: Option<StopToken>,
}

impl FireGate {
    /// A fresh gate with no pending fire and no installed wait.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record an operator fire and wake a blocked drive wait immediately — the producer
    /// half, called from a trigger's [`Trigger::fire`](crate::trigger::Trigger::fire).
    /// Sets the pending flag (honoured even if no wait is currently installed, so a fire
    /// arriving between beats is not lost) and flips the installed wake child, if any.
    pub fn request(&self) {
        let mut inner = self.lock();
        inner.pending = true;
        if let Some(wake) = &inner.wake {
            wake.stop();
        }
    }

    /// Install the fire-scoped child the loop's next wait will block on, returning it.
    /// A child of `stop` (so a real stop cascades in and drains the wait); if a fire is
    /// already pending it is born flipped, so the wait returns at once and never misses
    /// a fire that arrived between beats (or in the UI-gate race).
    pub fn begin_wait(&self, stop: &StopToken) -> StopToken {
        let mut inner = self.lock();
        let child = stop.child();
        if inner.pending {
            child.stop();
        }
        inner.wake = Some(child.clone());
        child
    }

    /// Clear the installed wake child once the loop's wait has returned. A later
    /// `request` before the next [`Self::begin_wait`] still sets the pending flag, so
    /// the fire is honoured on the next beat.
    pub fn end_wait(&self) {
        self.lock().wake = None;
    }

    /// Take the pending fire: clear the flag and report whether one was queued.
    pub fn take(&self) -> bool {
        let mut inner = self.lock();
        let was = inner.pending;
        inner.pending = false;
        was
    }

    /// Lock the inner state, recovering the guard even if a previous holder panicked.
    /// The gate holds a flag plus a token handle; a poisoned lock carries no torn
    /// invariant, so recovering keeps the pure crate free of `unwrap` on a fallible path.
    fn lock(&self) -> std::sync::MutexGuard<'_, GateInner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_slot_is_empty() {
        assert!(!FireSlot::new().is_pending());
    }

    #[test]
    fn mark_sets_pending() {
        let mut slot = FireSlot::new();
        slot.mark();
        assert!(slot.is_pending());
    }

    #[test]
    fn a_burst_of_marks_coalesces_to_one() {
        // Ten fires during one run set the single slot; taking it yields exactly one
        // pending follow-up (a flag, not a count).
        let mut slot = FireSlot::new();
        for _ in 0..10 {
            slot.mark();
        }
        assert!(slot.take(), "one fire is pending after a burst");
        assert!(!slot.take(), "and only one — the slot is now empty");
    }

    #[test]
    fn take_on_empty_slot_is_false() {
        let mut slot = FireSlot::new();
        assert!(!slot.take());
    }

    #[test]
    fn take_clears_the_slot() {
        let mut slot = FireSlot::new();
        slot.mark();
        assert!(slot.take());
        assert!(!slot.is_pending());
    }

    #[test]
    fn re_marking_after_take_queues_again() {
        // After a follow-up run consumes the slot, a fresh fire re-queues one more.
        let mut slot = FireSlot::new();
        slot.mark();
        assert!(slot.take());
        slot.mark();
        assert!(slot.take());
    }

    // --- FireGate (operator force-fire) ------------------------------------

    #[test]
    fn gate_request_sets_a_pending_fire_taken_once() {
        // A `request` (the operator pressed `t`) records one pending fire; `take`
        // reports it exactly once, then the gate is empty again — a burst coalesces to
        // one, mirroring the single slot.
        let gate = FireGate::new();
        gate.request();
        gate.request();
        assert!(gate.take(), "a requested fire is pending");
        assert!(!gate.take(), "and only one — the gate is now empty");
    }

    #[test]
    fn gate_begin_wait_after_a_request_returns_an_already_flipped_child() {
        // A fire that arrived between beats (or in the UI-gate race) must not be missed:
        // the next `begin_wait` returns a child born flipped, so the wait returns at once.
        let gate = FireGate::new();
        let stop = StopToken::new();
        gate.request();
        let child = gate.begin_wait(&stop);
        assert!(
            child.is_stopped(),
            "a pending fire flips the installed child"
        );
        assert!(!stop.is_stopped(), "the loop's own stop is untouched");
    }

    #[test]
    fn gate_request_during_a_wait_flips_the_installed_child() {
        // A fire arriving while the drive is parked wakes it immediately by flipping the
        // installed wake child — and only that child, never the loop's stop.
        let gate = FireGate::new();
        let stop = StopToken::new();
        let child = gate.begin_wait(&stop);
        assert!(!child.is_stopped(), "no fire yet: the wait blocks");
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
        let gate = FireGate::new();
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
            "the between-beats fire lands on the next wait"
        );
    }
}
