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

    /// Whether a fire is currently pending.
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
}
