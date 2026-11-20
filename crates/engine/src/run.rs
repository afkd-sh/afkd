//! The no-overlap rule the engine's drive loops keep, and the operator run-now gate they
//! share. Every drive loop is single-threaded and synchronous, so a second run cannot
//! start while one is in flight; whatever arrives mid-run is buffered by the loop's source
//! and collapses into one follow-up.
//!
//! The [`RunGate`] lets the `[t]` key force a run of any idle service by handing each wait
//! a run-scoped child of the loop's stop token. A request flips only that child, so an
//! in-run `sleep`, blocked on the run's own stop, is never shortened by it.
//!
//! The [`InFlight`] latch records whether one arm has a run in flight, so a reload that
//! changes a running service restarts it the moment no run is in flight, never cutting one.

use std::sync::{Arc, Mutex};

use crate::report::ReportHandle;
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

/// Whether one arm of a service has a run in flight, and the restart waiting for it to end.
///
/// A run holds the latch while it runs ([`InFlight::enter`]): the reporting runner for every
/// run, and a claim-bearing beat from the moment it has the lane. A service that is idle, or
/// waiting at a lane's door before it has claimed anything, holds nothing. A
/// [`retire`](InFlight::retire) winds the arm's token at once when nothing holds the latch,
/// and otherwise when the last hold drops, so the run in flight ends on its own recipe with
/// its token untouched. Shared by the retained spec and its runner, so it lives across
/// re-arms and [`arm`](InFlight::arm) resets it.
pub struct InFlight {
    /// The service's report handle, announcing `service_stopping` at a deferred wind.
    report: ReportHandle,
    state: Mutex<FlightState>,
}

impl std::fmt::Debug for InFlight {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = lock(&self.state);
        f.debug_struct("InFlight")
            .field("holds", &state.holds)
            .field("retiring", &state.retiring.is_some())
            .field("wound", &state.wound)
            .finish_non_exhaustive()
    }
}

/// The holds out on one arm and the retire waiting on them.
#[derive(Default)]
struct FlightState {
    /// How many holds are out; a run inside a claim-bearing beat counts twice.
    holds: usize,
    /// The token a retire winds once the last hold drops; `None` with no retire waiting.
    retiring: Option<StopToken>,
    /// A retire has wound the arm's token, so a new run is refused.
    wound: bool,
}

/// What a [`retire`](InFlight::retire) did with the arm's token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Retire {
    /// Nothing was in flight: the token is wound down.
    Now,
    /// A run is in flight: the token is kept, and the last hold to drop winds it.
    AfterRun,
}

impl InFlight {
    /// A latch with nothing in flight, announcing on `report`.
    #[must_use]
    pub fn new(report: ReportHandle) -> Self {
        Self {
            report,
            state: Mutex::new(FlightState::default()),
        }
    }

    /// Resets the latch for a new arm: no retire waits and runs are admitted. The previous
    /// arm's thread has joined, so it holds nothing.
    pub fn arm(&self) {
        let mut state = lock(&self.state);
        state.retiring = None;
        state.wound = false;
    }

    /// Takes a hold for a run, or `None` once a retire has wound the token: the arm is going
    /// and the run must not start. A retire still waiting admits a hold, so a run's nested
    /// hold inside its beat is never refused.
    #[must_use]
    pub fn enter(self: &Arc<Self>) -> Option<InFlightHold> {
        let mut state = lock(&self.state);
        if state.wound {
            return None;
        }
        state.holds += 1;
        Some(InFlightHold {
            latch: Some(Arc::clone(self)),
        })
    }

    /// Retires the arm on `stop`: winds it at once when nothing is in flight, and otherwise
    /// leaves it for the last hold to wind, which also announces `service_stopping`. The
    /// caller announces the [`Retire::Now`] wind itself.
    pub fn retire(&self, stop: &StopToken) -> Retire {
        let mut state = lock(&self.state);
        if state.holds == 0 {
            state.wound = true;
            drop(state);
            stop.wind_down();
            Retire::Now
        } else {
            state.retiring = Some(stop.clone());
            Retire::AfterRun
        }
    }

    /// Winds a retire still waiting on a hold now, for a stop or a quit that will not wait
    /// for the run, and answers whether it did; the caller announces it. The last hold's
    /// drop then winds and announces nothing. `false` with no retire waiting.
    pub fn cut(&self) -> bool {
        let mut state = lock(&self.state);
        let Some(stop) = state.retiring.take() else {
            return false;
        };
        state.wound = true;
        drop(state);
        stop.wind_down();
        true
    }

    /// Drops one hold, winding a waiting retire when it was the last.
    fn release(&self) {
        let mut state = lock(&self.state);
        state.holds = state.holds.saturating_sub(1);
        if state.holds > 0 {
            return;
        }
        let Some(stop) = state.retiring.take() else {
            return;
        };
        state.wound = true;
        drop(state);
        stop.wind_down();
        self.report.service_stopping();
    }
}

/// One run's hold on an [`InFlight`] latch, dropped when the run ends.
#[derive(Debug)]
pub struct InFlightHold {
    /// The latch this hold counts on; `None` for an untracked hold.
    latch: Option<Arc<InFlight>>,
}

impl InFlightHold {
    /// A hold on no latch, for a runner that tracks nothing in flight.
    #[must_use]
    pub fn untracked() -> Self {
        Self { latch: None }
    }
}

impl Drop for InFlightHold {
    fn drop(&mut self) {
        if let Some(latch) = self.latch.take() {
            latch.release();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::Reporter;
    use crate::testutil::RecordingReporter;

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

    /// A latch announcing `stopping:svc` on a recorder the test reads back.
    fn recorded_latch() -> (Arc<InFlight>, Arc<RecordingReporter>) {
        let reporter = Arc::new(RecordingReporter::new().recording_stopping());
        let handle = ReportHandle::new(Arc::clone(&reporter) as Arc<dyn Reporter>, "svc");
        (Arc::new(InFlight::new(handle)), reporter)
    }

    #[test]
    fn a_retire_with_nothing_in_flight_winds_at_once() {
        let (latch, reporter) = recorded_latch();
        let stop = StopToken::new();
        assert_eq!(latch.retire(&stop), Retire::Now);
        assert!(stop.is_stopped(), "an idle arm winds at once");
        assert!(!stop.is_cancelled(), "wound down, never cancelled");
        assert!(
            reporter.snapshot().is_empty(),
            "the caller announces an immediate wind, not the latch"
        );
    }

    #[test]
    fn nested_holds_defer_the_wind_to_the_last_drop() {
        let (latch, reporter) = recorded_latch();
        let stop = StopToken::new();
        let beat = latch.enter().expect("an idle latch admits a run");
        let run = latch.enter().expect("and its nested hold");
        assert_eq!(latch.retire(&stop), Retire::AfterRun);
        assert!(!stop.is_stopped(), "the run in flight keeps its token");
        drop(run);
        assert!(!stop.is_stopped(), "one hold is still out");
        assert_eq!(
            reporter.snapshot(),
            Vec::<String>::new(),
            "nothing is announced while a hold is out"
        );
        drop(beat);
        assert!(stop.is_stopped(), "the last drop winds the token");
        assert_eq!(reporter.snapshot(), vec!["stopping:svc".to_owned()]);
    }

    #[test]
    fn an_enter_while_a_retire_waits_is_admitted() {
        let (latch, reporter) = recorded_latch();
        let stop = StopToken::new();
        let beat = latch.enter().expect("an idle latch admits a run");
        assert_eq!(latch.retire(&stop), Retire::AfterRun);
        let run = latch
            .enter()
            .expect("a retire still waiting admits the beat's own run");
        drop(beat);
        assert!(!stop.is_stopped(), "the run inside still holds");
        drop(run);
        assert!(stop.is_stopped());
        assert_eq!(reporter.snapshot(), vec!["stopping:svc".to_owned()]);
    }

    #[test]
    fn an_enter_after_the_wind_is_refused() {
        let (latch, _reporter) = recorded_latch();
        let stop = StopToken::new();
        assert_eq!(latch.retire(&stop), Retire::Now);
        assert!(
            latch.enter().is_none(),
            "an immediate wind refuses the next run"
        );

        let (latch, _reporter) = recorded_latch();
        let stop = StopToken::new();
        let run = latch.enter().expect("an idle latch admits a run");
        assert_eq!(latch.retire(&stop), Retire::AfterRun);
        drop(run);
        assert!(
            latch.enter().is_none(),
            "a deferred wind refuses the next run"
        );
    }

    #[test]
    fn a_cut_winds_a_waiting_retire_and_the_later_drop_announces_nothing() {
        let (latch, reporter) = recorded_latch();
        let stop = StopToken::new();
        assert!(!latch.cut(), "nothing waits: the cut does nothing");
        let run = latch.enter().expect("an idle latch admits a run");
        assert!(!latch.cut(), "a hold with no retire is not cut");
        assert!(!stop.is_stopped());
        assert_eq!(latch.retire(&stop), Retire::AfterRun);
        assert!(latch.cut(), "the waiting retire is cut");
        assert!(stop.is_stopped(), "the cut winds the run now");
        assert!(!stop.is_cancelled(), "wound down, never cancelled");
        assert!(!latch.cut(), "a second cut finds nothing waiting");
        drop(run);
        assert!(
            reporter.snapshot().is_empty(),
            "the caller announced the cut, so the drop stays quiet: {:?}",
            reporter.snapshot()
        );
        assert!(latch.enter().is_none(), "the cut arm admits no new run");
    }

    #[test]
    fn an_arm_resets_the_latch() {
        let (latch, _reporter) = recorded_latch();
        let stop = StopToken::new();
        assert_eq!(latch.retire(&stop), Retire::Now);
        assert!(latch.enter().is_none());
        latch.arm();
        let next = StopToken::new();
        let run = latch.enter().expect("a fresh arm admits runs again");
        assert_eq!(
            latch.retire(&next),
            Retire::AfterRun,
            "the new arm's run defers the retire"
        );
        drop(run);
        assert!(next.is_stopped());

        // A hold that is untracked counts on nothing.
        let (latch, _reporter) = recorded_latch();
        let untracked = InFlightHold::untracked();
        let stop = StopToken::new();
        assert_eq!(latch.retire(&stop), Retire::Now);
        drop(untracked);
    }
}
