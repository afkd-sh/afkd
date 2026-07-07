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

use std::sync::{Arc, Condvar, Mutex};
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

    /// Deliver an **operator fire signal** to a trigger that fires on demand (the
    /// `manual` kind). The default is a no-op, inherited by every scheduled/vendor
    /// trigger — a fire signal to a service that fires on a schedule is meaningless.
    /// Only [`ManualTrigger`] overrides it, pushing the fire onto its source so the
    /// blocked drive loop runs once. Called by the supervisor's
    /// [`ServiceControl::Fire`](crate::control::ServiceControl::Fire) dispatch, which
    /// reaches it through the retained `Arc<dyn Trigger>` so it composes with stop/drain
    /// and re-arm without new global state.
    fn fire(&self) {}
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

/// How a [`FireSource::next_fire`] call ended (mirrors [`crate::fswatch::WatchOutcome`]
/// for the file-watch source and [`WaitOutcome`] for the monotonic clock): either an
/// operator fire signal was delivered, or the stop was flipped while blocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FireOutcome {
    /// An operator fire signal arrived: run once.
    Fire,
    /// The stop token was flipped before a fire arrived: the trigger drains.
    Interrupted,
}

/// A fakeable source of **operator fire signals** for the [`ManualTrigger`] — the
/// on-demand analogue of the file-watch [`FsWatch`](crate::fswatch::FsWatch) source.
///
/// Defined here (pure engine), satisfied by the production [`ManualGate`], faked in
/// tests. The trigger only asks "block until the next fire (or a stop)"; the supervisor
/// pushes a fire in through [`request`](FireSource::request) when the operator presses
/// `t`. Stop is honoured **at the source** ([`next_fire`](FireSource::next_fire) returns
/// [`FireOutcome::Interrupted`] when the [`StopToken`] is flipped), exactly as `FsWatch`
/// drains a watching service.
pub trait FireSource {
    /// Block until the next operator fire signal, or return [`FireOutcome::Interrupted`]
    /// when `stop` is flipped. Wakes immediately on a [`request`](FireSource::request)
    /// and promptly (within the source's stop-poll window) on a stop.
    fn next_fire(&self, stop: &StopToken) -> FireOutcome;

    /// Record one pending fire and wake a blocked [`next_fire`](FireSource::next_fire) —
    /// the producer half, called from [`ManualTrigger::fire`] via the supervisor.
    fn request(&self);
}

/// The production [`FireSource`] for the `manual` trigger: a pending-fire counter behind
/// a [`Condvar`], so a [`request`](FireSource::request) wakes a blocked
/// [`next_fire`](FireSource::next_fire) **immediately** (condvar notify) and a stop is
/// honoured within [`STOP_POLL`](ManualGate::STOP_POLL) — the exact accepted idiom of
/// `SystemFsWatch::next_events` (a `recv_timeout(STOP_POLL)` poll loop).
///
/// The count coalesces to a bounded pending value, so a burst of `t` presses that lands
/// while a run is in flight collapses honestly — there is no debounce window and the
/// drive loop is synchronous, so runs never overlap. Cloning the retained `Arc<dyn
/// Trigger>` shares the same gate across re-arms, so a fire signalled after a `Stop`/
/// `Start` cycle still lands on the live drive.
pub struct ManualGate {
    /// The pending-fire count and its wake condvar, shared so `request` (producer) and
    /// `next_fire` (consumer) rendezvous on one lock.
    inner: Arc<(Mutex<u64>, Condvar)>,
}

impl ManualGate {
    /// How long a blocked [`next_fire`](FireSource::next_fire) parks between stop checks,
    /// so a flipped [`StopToken`] is honoured promptly without busy-spinning the CPU.
    /// Matches the `SystemFsWatch` precedent (`50ms`); a `request` wakes it sooner via
    /// the condvar notify, so this only bounds the *stop* latency.
    pub const STOP_POLL: Duration = Duration::from_millis(50);

    /// A fresh gate with no pending fires.
    pub fn new() -> Self {
        Self {
            inner: Arc::new((Mutex::new(0), Condvar::new())),
        }
    }
}

impl Default for ManualGate {
    fn default() -> Self {
        Self::new()
    }
}

impl FireSource for ManualGate {
    fn next_fire(&self, stop: &StopToken) -> FireOutcome {
        let (lock, cv) = &*self.inner;
        let mut pending = lock.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            // Honour the stop first, then take a pending fire, then park until the next
            // notify or poll. Stop-first matches the interval/watch convention: a stop
            // **drains without firing** any still-pending work — a shutdown is not a fire.
            if stop.is_stopped() {
                return FireOutcome::Interrupted;
            }
            if *pending > 0 {
                *pending -= 1;
                return FireOutcome::Fire;
            }
            let (guard, _timeout) = cv
                .wait_timeout(pending, Self::STOP_POLL)
                .unwrap_or_else(|p| p.into_inner());
            pending = guard;
        }
    }

    fn request(&self) {
        let (lock, cv) = &*self.inner;
        let mut pending = lock.lock().unwrap_or_else(|p| p.into_inner());
        *pending += 1;
        cv.notify_all();
    }
}

/// Fires a service **only on operator demand** (the `manual` kind): *block on the source
/// until a fire signal (or a stop) → run once → block again*. No schedule, no clock — a
/// `manual` service performs **zero** automatic runs; its sole firing path is the `t`
/// key routed in as a [`ServiceControl::Fire`](crate::control::ServiceControl::Fire).
///
/// The drive loop mirrors the interval/watch shape: a synchronous "block on a stop-aware
/// source, run once, repeat" loop, so runs never overlap by construction (the run is a
/// blocking call, so the next block cannot start until it returns). The supervisor
/// delivers a fire through [`Trigger::fire`], which forwards to the source's
/// [`request`](FireSource::request).
pub struct ManualTrigger {
    source: Box<dyn FireSource + Send + Sync>,
    base: RunContext,
}

impl ManualTrigger {
    /// A manual trigger over `source` (the production [`ManualGate`], or a scripted fake
    /// in tests), building each run from `base`.
    pub fn new(source: Box<dyn FireSource + Send + Sync>, base: RunContext) -> Self {
        Self { source, base }
    }
}

impl Trigger for ManualTrigger {
    fn drive(&self, runner: &(dyn StepsRunner + Sync), _clock: &dyn Clock, stop: &StopToken) {
        // `manual` never consults the clock: it blocks on the fire source until an
        // operator signal (run once) or a stop (drain). The synchronous loop keeps runs
        // strictly serialized — a second fire that lands mid-run is coalesced by the
        // source and taken on the next iteration.
        loop {
            match self.source.next_fire(stop) {
                // Stop drained the source: end the loop, no further run.
                FireOutcome::Interrupted => return,
                // An operator fired: run exactly once, stamping this loop's stop so the
                // run observes a graceful-shutdown flip (ADR-0009 §8), then block again.
                FireOutcome::Fire => {
                    let _ = runner.run_once(&self.base.clone().with_stop(stop.clone()));
                }
            }
        }
    }

    fn fire(&self) {
        // The operator pressed `t`: push a pending fire onto the source, waking the
        // blocked `drive` loop to run once.
        self.source.request();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::RunToken;
    use crate::schedule::{all_days, MonthlySchedule};
    use crate::sync::StopToken;
    use crate::testutil::{
        CountingRunner, FakeClock, FakeFireSource, FakeWallClock, FireScript, Tick,
    };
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

    // --- manual trigger (fire on operator demand) --------------------------

    /// A manual trigger over a scripted [`FakeFireSource`], with a counting runner and a
    /// fresh stop.
    fn manual_with(script: FireScript) -> (ManualTrigger, CountingRunner, StopToken) {
        let source = Box::new(FakeFireSource::new(script));
        let trigger = ManualTrigger::new(source, base());
        (trigger, CountingRunner::new(), StopToken::new())
    }

    #[test]
    fn manual_never_fires_without_a_signal() {
        // A manual service performs ZERO automatic runs. The trigger ignores the
        // clock entirely, so even a clock full of Elapsed ticks yields no run: with
        // nothing signalled the source drains and `drive` returns having fired nothing.
        let (trigger, runner, stop) = manual_with(FireScript::new().interrupted());
        trigger.drive(
            &runner,
            &FakeClock::new([Tick::Elapsed, Tick::Elapsed, Tick::Elapsed]),
            &stop,
        );
        assert_eq!(runner.runs(), 0, "no signal ⇒ no automatic run");
    }

    #[test]
    fn manual_fires_once_per_signal_then_drains() {
        // One run per fire signal. Two scripted fires → exactly two runs, then the
        // interrupt drains the loop.
        let (trigger, runner, stop) = manual_with(FireScript::new().fire().fire().interrupted());
        trigger.drive(&runner, &FakeClock::new([]), &stop);
        assert_eq!(runner.runs(), 2, "one run per fire signal");
    }

    #[test]
    fn manual_prompt_stop_runs_nothing() {
        // A pre-flipped stop drains at once with no run — the prompt-stop path.
        let (trigger, runner, stop) = manual_with(FireScript::new());
        stop.stop();
        trigger.drive(&runner, &FakeClock::new([]), &stop);
        assert_eq!(runner.runs(), 0);
    }

    #[test]
    fn manual_trigger_fire_routes_a_signal_to_the_source() {
        // `Trigger::fire` forwards to the source's `request`, so a subsequent `next_fire`
        // yields a `Fire`. Driving after a fire runs once, then the exhausted script
        // drains on the flipped stop.
        let source = Box::new(FakeFireSource::new(FireScript::new()));
        let trigger = ManualTrigger::new(source, base());
        let runner = CountingRunner::new();
        let stop = StopToken::new();
        trigger.fire(); // operator pressed `t`
                        // The exhausted script blocks until stop after replaying the one requested fire;
                        // flip the stop up front so the post-run block returns Interrupted at once.
        stop.stop();
        trigger.drive(&runner, &FakeClock::new([]), &stop);
        assert_eq!(runner.runs(), 1, "a fired signal produces exactly one run");
    }

    #[test]
    fn manual_gate_wakes_on_request_and_honours_a_mid_block_stop() {
        // The production gate: a `request` before `next_fire` returns `Fire` at once; a
        // second `next_fire` blocks (nothing pending) until a mid-block `stop` wakes it to
        // `Interrupted` (mirrors the watch source's mid-block-stop test).
        let gate = Arc::new(ManualGate::new());
        let stop = StopToken::new();
        gate.request();
        assert_eq!(gate.next_fire(&stop), FireOutcome::Fire);

        let g = Arc::clone(&gate);
        let s = stop.clone();
        let waiter = std::thread::spawn(move || g.next_fire(&s));
        // Give the waiter time to park on the condvar, then flip the stop.
        std::thread::sleep(Duration::from_millis(20));
        stop.stop();
        assert_eq!(waiter.join().unwrap(), FireOutcome::Interrupted);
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
