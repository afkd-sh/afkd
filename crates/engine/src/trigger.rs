//! The trigger seam the supervisor drives, plus the [`IntervalTrigger`].
//!
//! A trigger owns *when* a service fires; the supervisor owns lifecycle and
//! shutdown. The seam hands the trigger exactly what both kinds need — a
//! [`StepsRunner`], a [`Clock`], and a [`StopToken`] — and nothing more, so
//! a provider trigger slots in behind it.
//!
//! The runner is passed as `&(dyn StepsRunner + Sync)`: the [`IntervalTrigger`]
//! fires it synchronously on its own thread, but a fan-out trigger fans
//! `run_once` out across background unit threads it joins before returning, which
//! needs the shared reference to be `Send` (hence the runner `Sync`).

use std::time::Duration;

use crate::clock::{Clock, WaitOutcome};
use crate::context::RunContext;
use crate::fire::FireSlot;
use crate::schedule::{DailySchedule, HourlySchedule, MonthlySchedule};
use crate::step::StepsRunner;
use crate::sync::StopToken;
use crate::wallclock::WallClock;

/// Drives one service's loop until stop is signalled.
pub trait Trigger {
    /// Run this service's loop, firing `runner` on the trigger's schedule and
    /// waiting via `clock`, until `stop` is flipped — then return once drained.
    fn drive(&self, runner: &(dyn StepsRunner + Sync), clock: &dyn Clock, stop: &StopToken);
}

/// Fires a service on a fixed interval: *interruptible wait → run once → wait*.
///
/// The interval is the **gap between** runs, not a firing rate: the next wait
/// only begins after the current run finishes, so runs are strictly serialized
/// and never overlap. A stop during the wait ends the loop with no further run.
pub struct IntervalTrigger {
    every: Duration,
    base: RunContext,
}

impl IntervalTrigger {
    /// The default interval used when the configuration names none.
    pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(1);

    /// An interval trigger firing every `every`, building each run from `base`.
    pub fn new(every: Duration, base: RunContext) -> Self {
        Self { every, base }
    }

    /// An interval trigger using [`Self::DEFAULT_INTERVAL`].
    pub fn with_default_interval(base: RunContext) -> Self {
        Self::new(Self::DEFAULT_INTERVAL, base)
    }
}

impl Trigger for IntervalTrigger {
    fn drive(&self, runner: &(dyn StepsRunner + Sync), clock: &dyn Clock, stop: &StopToken) {
        loop {
            match clock.wait(self.every, stop) {
                // Stop arrived during the wait: end the loop, no further run.
                WaitOutcome::Interrupted => return,
                // The gap elapsed: run exactly once, then wait again. The call
                // is synchronous, so the next wait cannot overlap this run.
                //
                // Stamp this loop's `stop` onto the per-run context (ADR-0009
                // §8) so the interpreter can observe a graceful-shutdown flip —
                // the same token this trigger already waits on. Slice-A plumbing:
                // no current step reads it, so the run is otherwise unchanged.
                WaitOutcome::Elapsed => {
                    let _ = runner.run_once(&self.base.clone().with_stop(stop.clone()));
                }
            }
        }
    }
}

/// Fires a service on a wall-clock schedule: *compute the gap to the next civil
/// instant → interruptible (capped) wait → run once → recompute*.
///
/// The schedule arithmetic ([`DailySchedule`]) is pure and lives in
/// [`crate::schedule`]; this struct owns the [`WallClock`] seam that answers "what
/// civil time is it" and reuses the monotonic [`Clock`] for the wait, so
/// stop-responsiveness and `FakeClock` determinism carry over from the interval
/// trigger unchanged (ADR-0016 §5). Firing is edge-triggered with no catch-up: a
/// target the host slept across is skipped, not replayed.
pub struct DailyTrigger {
    schedule: DailySchedule,
    wall: Box<dyn WallClock + Send + Sync>,
    base: RunContext,
}

impl DailyTrigger {
    /// A daily trigger firing on `schedule`, reading civil time through `wall` and
    /// building each run from `base`.
    pub fn new(
        schedule: DailySchedule,
        wall: Box<dyn WallClock + Send + Sync>,
        base: RunContext,
    ) -> Self {
        Self {
            schedule,
            wall,
            base,
        }
    }
}

impl Trigger for DailyTrigger {
    fn drive(&self, runner: &(dyn StepsRunner + Sync), clock: &dyn Clock, stop: &StopToken) {
        drive_wall_clock(runner, clock, stop, &self.base, || {
            let now = self.wall.civil_now(self.schedule.tz());
            self.schedule.next_gap(&now)
        });
    }
}

/// Fires a service at minute(s) past each hour, optionally within an active window
/// (ADR-0016 §3). Same shape as [`DailyTrigger`]: pure [`HourlySchedule`] arithmetic,
/// an owned [`WallClock`], a wait on the monotonic [`Clock`], edge-triggered.
pub struct HourlyTrigger {
    schedule: HourlySchedule,
    wall: Box<dyn WallClock + Send + Sync>,
    base: RunContext,
}

impl HourlyTrigger {
    /// An hourly trigger firing on `schedule`, reading civil time through `wall` and
    /// building each run from `base`.
    pub fn new(
        schedule: HourlySchedule,
        wall: Box<dyn WallClock + Send + Sync>,
        base: RunContext,
    ) -> Self {
        Self {
            schedule,
            wall,
            base,
        }
    }
}

impl Trigger for HourlyTrigger {
    fn drive(&self, runner: &(dyn StepsRunner + Sync), clock: &dyn Clock, stop: &StopToken) {
        drive_wall_clock(runner, clock, stop, &self.base, || {
            let now = self.wall.civil_now(self.schedule.tz());
            self.schedule.next_gap(&now)
        });
    }
}

/// Fires a service on given day(s)-of-month at given time(s) (ADR-0048). Same shape as
/// [`DailyTrigger`]: pure [`MonthlySchedule`] arithmetic (calendar-accurate month
/// walking), an owned [`WallClock`], a wait on the monotonic [`Clock`], edge-triggered.
/// Serial firing, DST lean, and the long-gap drift cap are all inherited unchanged from
/// the shared [`drive_wall_clock`] loop.
pub struct MonthlyTrigger {
    schedule: MonthlySchedule,
    wall: Box<dyn WallClock + Send + Sync>,
    base: RunContext,
}

impl MonthlyTrigger {
    /// A monthly trigger firing on `schedule`, reading civil time through `wall` and
    /// building each run from `base`.
    pub fn new(
        schedule: MonthlySchedule,
        wall: Box<dyn WallClock + Send + Sync>,
        base: RunContext,
    ) -> Self {
        Self {
            schedule,
            wall,
            base,
        }
    }
}

impl Trigger for MonthlyTrigger {
    fn drive(&self, runner: &(dyn StepsRunner + Sync), clock: &dyn Clock, stop: &StopToken) {
        drive_wall_clock(runner, clock, stop, &self.base, || {
            let now = self.wall.civil_now(self.schedule.tz());
            self.schedule.next_gap(&now)
        });
    }
}

/// The shared wall-clock drive loop [`DailyTrigger`], [`HourlyTrigger`], and
/// [`MonthlyTrigger`] use.
///
/// Each iteration asks `next_gap` for the (already drift-capped, ADR-0016 §9) gap to
/// the next firing instant, waits it on the monotonic `clock`, and — only when the
/// gap **fully elapsed** — fires the runner once, then recomputes. A capped wait that
/// elapses without reaching the true target (`gap < real gap`) recomputes the
/// remaining gap on the next iteration without firing, absorbing long-gap drift; an
/// elapsed wait that *did* reach a target (`gap == real sub-cap gap`) fires.
///
/// Firing is serial by construction (the run is synchronous, so the next wait cannot
/// overlap it) and edge-triggered: the post-run recompute reads a fresh `civil_now`,
/// so any target that passed *during* the run is simply not scheduled again — no
/// catch-up. The single-slot [`FireSlot`] is the shared coalescing vocabulary
/// (ADR-0016 §4); here, with a synchronous loop, at most one fire is ever pending.
fn drive_wall_clock(
    runner: &(dyn StepsRunner + Sync),
    clock: &dyn Clock,
    stop: &StopToken,
    base: &RunContext,
    next_fire: impl Fn() -> crate::schedule::NextFire,
) {
    // A single pending slot (ADR-0016 §4): in this synchronous loop a fire is taken
    // immediately, so the slot never holds more than one. No-overlap here comes from
    // the loop being synchronous (the run is a blocking call, so the next wait cannot
    // start until it returns), not from the slot itself; the slot is just the shared
    // coalescing state shape, the same one `watch` (Slice B) uses in its own
    // synchronous loop.
    let mut slot = FireSlot::new();
    loop {
        let next = next_fire();
        match clock.wait(next.gap, stop) {
            // Stop arrived during the wait: end the loop, no further run.
            WaitOutcome::Interrupted => return,
            WaitOutcome::Elapsed => {
                // The wait fully elapsed. Fire only when it actually **reached** a
                // target (`reached`); a capped drift-recheck step (`!reached`) just
                // recomputes the remaining gap on the next iteration — this is what
                // absorbs long-gap clock drift (ADR-0016 §9). The post-fire recompute
                // reads a fresh `civil_now`, so an instant that passed during the run
                // is not scheduled again (edge-triggered, no catch-up, §5).
                if next.reached {
                    slot.mark();
                }
                if slot.take() {
                    let _ = runner.run_once(&base.clone().with_stop(stop.clone()));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::RunToken;
    use crate::schedule::{all_days, MonthlySchedule};
    use crate::sync::StopToken;
    use crate::testutil::{CountingRunner, FakeClock, FakeWallClock, Tick};
    use crate::wallclock::{CivilTime, Weekday};

    fn base() -> RunContext {
        RunContext::new("/work", "/scratch/run1", RunToken::new("run1"))
    }

    #[test]
    fn default_interval_is_one_second() {
        assert_eq!(IntervalTrigger::DEFAULT_INTERVAL, Duration::from_secs(1));
    }

    #[test]
    fn runs_once_per_elapsed_then_stops_on_interrupt() {
        let trigger = IntervalTrigger::with_default_interval(base());
        let runner = CountingRunner::new();
        // Two gaps elapse (two runs), then a stop ends the loop.
        let clock = FakeClock::new([Tick::Elapsed, Tick::Elapsed, Tick::Interrupted]);
        let stop = StopToken::new();

        trigger.drive(&runner, &clock, &stop);

        assert_eq!(runner.runs(), 2);
    }

    #[test]
    fn immediate_interrupt_runs_nothing() {
        let trigger = IntervalTrigger::with_default_interval(base());
        let runner = CountingRunner::new();
        let clock = FakeClock::new([Tick::Interrupted]);
        let stop = StopToken::new();

        trigger.drive(&runner, &clock, &stop);

        assert_eq!(runner.runs(), 0);
    }

    #[test]
    fn flipped_stop_token_ends_the_loop_via_until_stop() {
        let trigger = IntervalTrigger::with_default_interval(base());
        let runner = CountingRunner::new();
        // UntilStop blocks until the token is flipped; pre-flip so it returns
        // Interrupted at once and the loop ends with no run.
        let clock = FakeClock::new([Tick::UntilStop]);
        let stop = StopToken::new();
        stop.stop();

        trigger.drive(&runner, &clock, &stop);

        assert_eq!(runner.runs(), 0);
    }

    // --- daily / hourly wall-clock triggers --------------------------------

    /// A civil time at a weekday + h:m:s (date fields arbitrary).
    fn civ(weekday: Weekday, hour: u8, minute: u8, second: u8) -> CivilTime {
        CivilTime {
            year: 2026,
            month: 6,
            day: 24,
            hour,
            minute,
            second,
            weekday,
        }
    }

    #[test]
    fn daily_fires_once_when_a_target_is_reached_then_stops() {
        // 13:00 (=780). civil_now says 12:59:30 (30s away → reaching). The first wait
        // Elapsed fires once; the second tick interrupts and ends the loop.
        let sched = DailySchedule::new(vec![780], all_days(), "Europe/Amsterdam".into());
        let wall = Box::new(FakeWallClock::new([civ(Weekday::Mon, 12, 59, 30)]));
        let trigger = DailyTrigger::new(sched, wall, base());
        let runner = CountingRunner::new();
        let clock = FakeClock::new([Tick::Elapsed, Tick::Interrupted]);
        let stop = StopToken::new();

        trigger.drive(&runner, &clock, &stop);

        assert_eq!(runner.runs(), 1);
    }

    #[test]
    fn daily_capped_drift_step_does_not_fire() {
        // 13:00, but civil_now says 10:00 (3h away → capped, not reaching). The
        // Elapsed wait is a drift recheck: NO fire. The next tick interrupts.
        let sched = DailySchedule::new(vec![780], all_days(), String::new());
        let wall = Box::new(FakeWallClock::new([civ(Weekday::Mon, 10, 0, 0)]));
        let trigger = DailyTrigger::new(sched, wall, base());
        let runner = CountingRunner::new();
        let clock = FakeClock::new([Tick::Elapsed, Tick::Interrupted]);
        let stop = StopToken::new();

        trigger.drive(&runner, &clock, &stop);

        assert_eq!(runner.runs(), 0);
    }

    #[test]
    fn daily_threads_the_configured_zone_into_civil_now() {
        let sched = DailySchedule::new(vec![780], all_days(), "Europe/Amsterdam".into());
        let wall = FakeWallClock::new([civ(Weekday::Mon, 12, 59, 30)]);
        // Keep a handle to assert the zone after driving.
        let wall_handle = std::sync::Arc::new(wall);
        let driver = WallClockProbe(std::sync::Arc::clone(&wall_handle));
        let trigger = DailyTrigger::new(sched, Box::new(driver), base());
        let runner = CountingRunner::new();
        let clock = FakeClock::new([Tick::Elapsed, Tick::Interrupted]);
        let stop = StopToken::new();

        trigger.drive(&runner, &clock, &stop);

        assert_eq!(wall_handle.seen_zones()[0], "Europe/Amsterdam");
    }

    #[test]
    fn daily_immediate_interrupt_runs_nothing() {
        let sched = DailySchedule::new(vec![780], all_days(), String::new());
        let wall = Box::new(FakeWallClock::new([civ(Weekday::Mon, 12, 59, 30)]));
        let trigger = DailyTrigger::new(sched, wall, base());
        let runner = CountingRunner::new();
        let clock = FakeClock::new([Tick::Interrupted]);
        let stop = StopToken::new();

        trigger.drive(&runner, &clock, &stop);

        assert_eq!(runner.runs(), 0);
    }

    #[test]
    fn hourly_fires_once_when_a_target_is_reached_then_stops() {
        // :00, civil_now 10:59:30 (30s away → reaching). One fire, then interrupt.
        let sched = HourlySchedule::new(vec![0], None, all_days(), String::new());
        let wall = Box::new(FakeWallClock::new([civ(Weekday::Mon, 10, 59, 30)]));
        let trigger = HourlyTrigger::new(sched, wall, base());
        let runner = CountingRunner::new();
        let clock = FakeClock::new([Tick::Elapsed, Tick::Interrupted]);
        let stop = StopToken::new();

        trigger.drive(&runner, &clock, &stop);

        assert_eq!(runner.runs(), 1);
    }

    #[test]
    fn hourly_capped_step_does_not_fire_then_a_reached_step_does() {
        // First read 10:20 (:00 is 40m away → capped, no fire); second read 10:59:30
        // (:00 is 30s away → reaching, fire). Two Elapsed ticks, then interrupt.
        let sched = HourlySchedule::new(vec![0], None, all_days(), String::new());
        let wall = Box::new(FakeWallClock::new([
            civ(Weekday::Mon, 10, 20, 0),
            civ(Weekday::Mon, 10, 59, 30),
        ]));
        let trigger = HourlyTrigger::new(sched, wall, base());
        let runner = CountingRunner::new();
        let clock = FakeClock::new([Tick::Elapsed, Tick::Elapsed, Tick::Interrupted]);
        let stop = StopToken::new();

        trigger.drive(&runner, &clock, &stop);

        // Only the second (reaching) step fired.
        assert_eq!(runner.runs(), 1);
    }

    #[test]
    fn monthly_fires_once_when_a_target_is_reached_then_stops() {
        // day 24 at 13:00 (=780); civil_now says June 24 12:59:30 (30s away → reaching).
        // The first Elapsed fires once; the second tick interrupts. (The `civ` helper's
        // fixed date is June 24, so day 24 is the current day-of-month.)
        let sched = MonthlySchedule::new(vec![780], vec![24], false, "Europe/Amsterdam".into());
        let wall = Box::new(FakeWallClock::new([civ(Weekday::Mon, 12, 59, 30)]));
        let trigger = MonthlyTrigger::new(sched, wall, base());
        let runner = CountingRunner::new();
        let clock = FakeClock::new([Tick::Elapsed, Tick::Interrupted]);
        let stop = StopToken::new();

        trigger.drive(&runner, &clock, &stop);

        assert_eq!(runner.runs(), 1);
    }

    #[test]
    fn monthly_capped_drift_step_does_not_fire() {
        // day 24 at 13:00, but civil_now says 10:00 (3h away → capped, not reaching): the
        // Elapsed wait is a drift recheck, NO fire. The next tick interrupts.
        let sched = MonthlySchedule::new(vec![780], vec![24], false, String::new());
        let wall = Box::new(FakeWallClock::new([civ(Weekday::Mon, 10, 0, 0)]));
        let trigger = MonthlyTrigger::new(sched, wall, base());
        let runner = CountingRunner::new();
        let clock = FakeClock::new([Tick::Elapsed, Tick::Interrupted]);
        let stop = StopToken::new();

        trigger.drive(&runner, &clock, &stop);

        assert_eq!(runner.runs(), 0);
    }

    #[test]
    fn monthly_threads_the_configured_zone_into_civil_now() {
        let sched = MonthlySchedule::new(vec![780], vec![24], false, "Europe/Amsterdam".into());
        let wall = FakeWallClock::new([civ(Weekday::Mon, 12, 59, 30)]);
        let wall_handle = std::sync::Arc::new(wall);
        let driver = WallClockProbe(std::sync::Arc::clone(&wall_handle));
        let trigger = MonthlyTrigger::new(sched, Box::new(driver), base());
        let runner = CountingRunner::new();
        let clock = FakeClock::new([Tick::Elapsed, Tick::Interrupted]);
        let stop = StopToken::new();

        trigger.drive(&runner, &clock, &stop);

        assert_eq!(wall_handle.seen_zones()[0], "Europe/Amsterdam");
    }

    /// A `WallClock` forwarding to a shared [`FakeWallClock`] so a test can inspect
    /// the recorded zones after the (boxed, moved-in) trigger has driven.
    struct WallClockProbe(std::sync::Arc<FakeWallClock>);
    impl crate::wallclock::WallClock for WallClockProbe {
        fn civil_now(&self, tz: &str) -> CivilTime {
            self.0.civil_now(tz)
        }
    }
}
