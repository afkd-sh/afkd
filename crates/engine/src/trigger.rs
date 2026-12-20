//! The trigger seam the supervisor drives, plus the interval, calendar and manual
//! triggers. A trigger owns when a service runs; the supervisor owns lifecycle and
//! shutdown. The runner is `Sync` because a fan-out trigger shares it across the unit
//! threads it joins before returning.

use std::time::Duration;

use afkd_lang::DurationSpec;

use crate::clock::{Clock, WaitOutcome};
use crate::context::RunContext;
use crate::duejournal::DueTracker;
use crate::report::ReportHandle;
use crate::run::RunGate;
use crate::schedule::Schedule;
use crate::step::StepsRunner;
use crate::sync::StopToken;
use crate::wallclock::WallClock;

/// How a [`Trigger::drive`] loop ended: `Drained` is a clean exit, `Faulted` parks the
/// service `Crashed` by the same terminal edge an `init` fault takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriveOutcome {
    /// The loop drained on its stop: the ordinary return, nothing to announce.
    Drained,
    /// The loop hit an unrecoverable condition and gave up. The `String` reaches the
    /// service sink and the `crashed` alarm verbatim, so it must read on its own.
    Faulted(String),
}

/// Drives one service's loop until stop is signalled.
pub trait Trigger {
    /// Runs this service's loop, running `runner` on the trigger's schedule and waiting via
    /// `clock`, until `stop` is flipped.
    ///
    /// A condition the trigger can never recover from must return
    /// [`DriveOutcome::Faulted`], not `Drained`, or the service looks healthy while doing
    /// nothing.
    fn drive(
        &self,
        runner: &(dyn StepsRunner + Sync),
        clock: &dyn Clock,
        stop: &StopToken,
    ) -> DriveOutcome;

    /// Forces one immediate run (the operator's `[t]`), inserted beside the native schedule
    /// rather than replacing it. Every concrete trigger forwards it onto its
    /// [`RunGate`]; the default is a no-op.
    fn run_now(&self) {}
}

/// How a [`wait_or_run_now`] beat ended: the native wait elapsed, an operator run woke
/// it, or a real stop drained the loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunWait {
    /// The native wait ran its full duration.
    Elapsed,
    /// An operator pressed `[t]`: force one run this beat, without touching the schedule.
    RunNow,
    /// The loop's stop was flipped: drain, discarding any pending run.
    Interrupted,
}

/// [`wait_or_run_now`] without a [`Clock`], for a waiter that is not a drive loop, such
/// as the drive crate's mid-run unit watch. It lives here because [`RunGate::begin_wait`]
/// must be installed and cleared under the gate's own lock.
pub fn wait_or_poke(gate: &RunGate, dur: Duration, stop: &StopToken) -> RunWait {
    gated_wait(gate, stop, |wake| wake.wait_timeout(dur))
}

/// The shared body of [`wait_or_run_now`] and [`wait_or_poke`]: install the gate's
/// run-scoped child, run `wait` on it, then disambiguate what woke it. A stop drains a
/// pending run, since a shutdown is not a run, so a pending run cannot leak across a
/// re-arm.
fn gated_wait(
    gate: &RunGate,
    stop: &StopToken,
    wait: impl FnOnce(&StopToken) -> WaitOutcome,
) -> RunWait {
    let wake = gate.begin_wait(stop);
    let outcome = wait(&wake);
    gate.end_wait();
    match outcome {
        WaitOutcome::Elapsed => RunWait::Elapsed,
        WaitOutcome::Interrupted => {
            if stop.is_stopped() {
                gate.take();
                RunWait::Interrupted
            } else if gate.take() {
                RunWait::RunNow
            } else {
                // A spurious interrupt with no run pending: treat as a drain.
                RunWait::Interrupted
            }
        }
    }
}

/// Waits `dur` on `clock`, waking early on either a real stop or an operator run; every
/// clock-based drive loop waits through this.
///
/// The wait blocks on a run-scoped child of `stop` that a [`RunGate::request`] flips and
/// a real stop cascades into; the parent `stop` disambiguates the two afterwards.
pub fn wait_or_run_now(
    gate: &RunGate,
    clock: &dyn Clock,
    dur: Duration,
    stop: &StopToken,
) -> RunWait {
    gated_wait(gate, stop, |wake| clock.wait(dur, wake))
}

/// Runs `runner` once on a context built from `base` under the loop's `stop`, so a drain
/// interrupts the run. Its signal is dropped: a run's fault is the runner's to report, and it
/// ends that run only, never the trigger's loop.
fn run_from(runner: &(dyn StepsRunner + Sync), base: &RunContext, stop: &StopToken) {
    let _ = runner.run_once(&base.clone().with_stop(stop.clone()));
}

/// Writes a clock trigger's two observer builders, `with_report` and `with_due`, onto a type
/// with a `report: ReportHandle` field and a `due: Option<DueTracker>` field. The attributes it
/// is given are `with_due`'s doc, which says what that trigger's `run_missed` makes up.
macro_rules! observer_builders {
    ($(#[$due_doc:meta])*) => {
        /// Attaches the observer the drive loop reports its next-run countdown to.
        #[must_use]
        pub fn with_report(mut self, report: ReportHandle) -> Self {
            self.report = report;
            self
        }

        $(#[$due_doc])*
        #[must_use]
        pub fn with_due(mut self, due: DueTracker) -> Self {
            self.due = Some(due);
            self
        }
    };
}

/// Runs a service on a fixed interval: wait, run once, wait.
///
/// The interval is the gap between runs, so runs never overlap. A forced `[t]` run is
/// inserted and starts a fresh period, as a native elapse does. With a [`DueTracker`]
/// bound (`run_missed`) the deadline survives a restart, and a period that fell due while
/// afkd was down runs once, at once.
#[derive(Debug)]
pub struct IntervalTrigger {
    /// The interval between runs, re-sampled each cycle so a `2m~3m` range jitters.
    every: DurationSpec,
    base: RunContext,
    /// The operator run-now gate (`[t]`).
    gate: RunGate,
    /// The observer the drive loop reports the next-run countdown to each beat.
    report: ReportHandle,
    /// The durable next-due record (`run_missed`), when the service asked for it.
    due: Option<DueTracker>,
}

impl IntervalTrigger {
    /// The interval [`Self::with_default_interval`] uses.
    pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(1);

    /// An interval trigger running every `every`, building each run from `base`.
    #[must_use]
    pub fn new(every: DurationSpec, base: RunContext) -> Self {
        Self {
            every,
            base,
            gate: RunGate::new(),
            report: ReportHandle::noop(),
            due: None,
        }
    }

    observer_builders! {
        /// Attaches the durable next-due record (`run_missed`), so the countdown survives a
        /// restart and one period missed while afkd was down is made up.
    }

    /// An interval trigger using [`Self::DEFAULT_INTERVAL`].
    #[must_use]
    pub fn with_default_interval(base: RunContext) -> Self {
        Self::new(DurationSpec::Fixed(Self::DEFAULT_INTERVAL), base)
    }
}

impl Trigger for IntervalTrigger {
    fn drive(
        &self,
        runner: &(dyn StepsRunner + Sync),
        clock: &dyn Clock,
        stop: &StopToken,
    ) -> DriveOutcome {
        // An absolute deadline, re-anchored when each run returns, so the reported
        // countdown and the wait come from one instant.
        let mut wait = crate::jitter::sample(&self.every);
        if let Some(due) = &self.due {
            // Restore the recorded remaining, clamped to the fresh `every`, so a backward
            // clock jump, a shortened `every` or a hand-edited file never pushes a run past
            // the configured period.
            if let Some(remaining) = due.due_in() {
                wait = wait.min(remaining);
            }
            due.set_due_in(wait);
        }
        let mut deadline = clock.now() + wait;
        loop {
            let gap = deadline.saturating_duration_since(clock.now());
            // Every run re-anchors `deadline`, so the beat after a forced run reports a fresh
            // in-range draw.
            self.report.next_run(Some(gap));
            match wait_or_run_now(&self.gate, clock, gap, stop) {
                RunWait::Interrupted => return DriveOutcome::Drained,
                // `now()` is read after the synchronous run returns, so the fresh period is
                // measured from the end of the run.
                RunWait::Elapsed | RunWait::RunNow => {
                    run_from(runner, &self.base, stop);
                    let next = crate::jitter::sample(&self.every);
                    // Re-anchored on every run, faulted ones included, so a service that runs
                    // normally never accumulates a phantom backlog.
                    if let Some(due) = &self.due {
                        due.set_due_in(next);
                    }
                    deadline = clock.now() + next;
                }
            }
        }
    }

    fn run_now(&self) {
        self.gate.request();
    }
}

/// Runs a service on a wall-clock schedule (`daily`/`hourly`/`monthly`): compute the gap to
/// the next civil instant, wait (capped), run once, recompute (ADR-0048).
///
/// Edge-triggered with no catch-up: a target that passed unrun is skipped, unless a
/// [`DueTracker`] is bound (`run_missed`), in which case one such instant is made up once.
pub struct CalendarTrigger {
    schedule: Schedule,
    wall: Box<dyn WallClock + Send + Sync>,
    base: RunContext,
    /// The operator run-now gate (`[t]`), which never touches the civil schedule.
    gate: RunGate,
    /// The observer the drive loop reports the uncapped next-run countdown to.
    report: ReportHandle,
    /// The durable next-due record (`run_missed`), read at arm to answer "did we miss one
    /// while afkd was down?".
    due: Option<DueTracker>,
}

impl std::fmt::Debug for CalendarTrigger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CalendarTrigger")
            .field("schedule", &self.schedule)
            .field("base", &self.base)
            .field("gate", &self.gate)
            .field("report", &self.report)
            .field("due", &self.due)
            .finish_non_exhaustive()
    }
}

impl CalendarTrigger {
    /// A calendar trigger running on `schedule`, reading civil time through `wall` and
    /// building each run from `base`.
    #[must_use]
    pub fn new(
        schedule: Schedule,
        wall: Box<dyn WallClock + Send + Sync>,
        base: RunContext,
    ) -> Self {
        Self {
            schedule,
            wall,
            base,
            gate: RunGate::new(),
            report: ReportHandle::noop(),
            due: None,
        }
    }

    observer_builders! {
        /// Attaches the durable next-due record (`run_missed`), so an instant that passed while
        /// afkd was down or the host was asleep is made up once.
    }

    /// One beat's read of the schedule against a fresh `civil_now`, each target placed in real
    /// time by the same wall clock.
    fn beat(&self) -> WallBeat {
        let tz = self.schedule.tz();
        let now = self.wall.civil_now(tz);
        let place = |at| self.wall.first_instant(tz, at);
        let next = self.schedule.next_gap(&now, &place);
        let until = self.schedule.next_in(&now, &place);
        WallBeat {
            run_instant: crate::schedule::run_instant(&now, &next),
            now_serial: crate::schedule::instant_serial(&now),
            target: until.map(|u| crate::schedule::target_instant(&now, u)),
            until,
            next,
        }
    }
}

/// One beat's answer from a calendar trigger's schedule, from one `civil_now` read. A
/// named struct because the three serials share a type and are read at different seams.
struct WallBeat {
    /// The (drift-capped) wait to the next clock read, and whether it reaches a target.
    pub next: crate::schedule::NextRun,
    /// The real minute serial a reaching wait would land on, the ratchet's key; meaningful
    /// only when `next.reached`.
    pub run_instant: i64,
    /// The real minute serial of now, which a `run_missed` make-up seeds the ratchet with.
    pub now_serial: i64,
    /// The real minute serial of the uncapped target, meaningful on every beat, which lets
    /// the loop notice a target the host slept across. `None` on a degenerate schedule.
    pub target: Option<i64>,
    /// The uncapped remaining to the true run instant: the countdown and the recorded value.
    pub until: Option<Duration>,
}

impl Trigger for CalendarTrigger {
    /// The wall-clock drive loop.
    ///
    /// Each beat waits the drift-capped gap and runs only when the gap reached the true
    /// target; the post-run recompute reads a fresh `civil_now`, so a target that passed
    /// during a run is not scheduled again. A loop-local ratchet refuses to run an instant
    /// not strictly after the last one it ran, so a backward wall-clock jump cannot
    /// double-run. The countdown reported each beat is the uncapped remaining, not the
    /// capped gap.
    ///
    /// `run_missed` is the one exception to "no catch-up", in two halves, both a single
    /// `ZERO`-wait make-up so a stop drains it like any other pending run:
    ///
    /// - the record answers "missed while afkd was down": a restored `ZERO` runs once before
    ///   the first beat. It is written at arm and after each run with the uncapped
    ///   [`WallBeat::until`], never the capped gap, which would make every restart look
    ///   overdue;
    /// - the loop-local `pending` target answers "missed while the host slept": a beat that
    ///   finds the wall clock past the previous beat's target with the ratchet saying it
    ///   never ran can only follow a suspend. An instant missed while afkd was awake (a long
    ///   queue wait, an overrunning run) is still not made up.
    ///
    /// A forced `[t]` run touches neither `last_run` nor the ratchet, so the day's real target
    /// still runs on its instant.
    ///
    /// Each beat writes the record before it reports the countdown, so a reported `next_ms`
    /// means the due instant is already journaled, as in [`IntervalTrigger`].
    fn drive(
        &self,
        runner: &(dyn StepsRunner + Sync),
        clock: &dyn Clock,
        stop: &StopToken,
    ) -> DriveOutcome {
        let due = self.due.as_ref();
        // The monotonic last-run ratchet, loop-local so every re-arm starts fresh; it
        // guards against a backward civil-time jump re-selecting an already-run instant.
        let mut last_run: Option<i64> = None;
        // `run_missed`: an instant fell due while afkd was down. Seed the ratchet with now,
        // the make-up's own instant; seeding with the next target would suppress the next
        // real run. The `ZERO` wait goes through `wait_or_run_now` so a drain that began
        // before this first beat drains the make-up rather than starting a run.
        if due.is_some_and(|due| due.due_in() == Some(Duration::ZERO)) {
            match wait_or_run_now(&self.gate, clock, Duration::ZERO, stop) {
                RunWait::Interrupted => return DriveOutcome::Drained,
                // `RunNow` is a `[t]` that raced the arm, coalesced into the same one run.
                RunWait::Elapsed | RunWait::RunNow => {
                    last_run = Some(self.beat().now_serial);
                    run_from(runner, &self.base, stop);
                }
            }
        }
        // The arm write happens on the first beat, where the uncapped remaining is known;
        // never on a non-reaching drift recheck.
        let mut record_next = due.is_some();
        // The target the previous beat was waiting for. `run_instant` is meaningful only on
        // a reaching beat, so nothing else could notice a far target that went by unrun.
        let mut pending: Option<i64> = None;
        loop {
            let WallBeat {
                next,
                run_instant,
                now_serial,
                target,
                until,
            } = self.beat();
            // The record is written before the countdown is reported, so a client that sees
            // the service armed finds its due instant already journaled.
            if record_next {
                // A degenerate schedule has no due instant, so the record is left as it is.
                if let (Some(due), Some(until)) = (due, until) {
                    due.set_due_in(until);
                    record_next = false;
                }
            }
            // The true target, not the capped gap the wait uses.
            self.report.next_run(until);
            // The wall clock is past the instant the previous beat waited for and no beat ran
            // it: the host slept across it while afkd stayed up. The ratchet does double duty:
            // a run that overran its own instant already put it in `last_run`, and a backward
            // jump makes nothing up. Seeding with now, not the target, keeps a rewind window
            // closed.
            if due.is_some() && pending.is_some_and(|t| t <= now_serial && last_run < Some(t)) {
                match wait_or_run_now(&self.gate, clock, Duration::ZERO, stop) {
                    RunWait::Interrupted => return DriveOutcome::Drained,
                    // `RunNow` is a `[t]` racing the resume, coalesced into the same one run.
                    RunWait::Elapsed | RunWait::RunNow => {
                        last_run = Some(now_serial);
                        run_from(runner, &self.base, stop);
                        // Re-anchor on the next beat's target, so the stale record cannot produce a
                        // second make-up at a later restart.
                        record_next = due.is_some();
                        pending = None;
                        continue;
                    }
                }
            }
            pending = target;
            match wait_or_run_now(&self.gate, clock, next.gap, stop) {
                RunWait::Interrupted => return DriveOutcome::Drained,
                // A forced run leaves `last_run` and the ratchet alone, so the day's real
                // target still runs on its instant.
                RunWait::RunNow => {
                    run_from(runner, &self.base, stop);
                    // Awake and busy, so an instant this run overran is not made up.
                    pending = None;
                }
                RunWait::Elapsed => {
                    // Run only when the wait reached a target newer than the last one run; a
                    // capped drift-recheck step just recomputes the remaining gap.
                    if next.reached && last_run < Some(run_instant) {
                        last_run = Some(run_instant);
                        run_from(runner, &self.base, stop);
                        // A faulted run still counts as "it ran".
                        record_next = due.is_some();
                    }
                }
            }
        }
    }

    fn run_now(&self) {
        self.gate.request();
    }
}

/// How one [`drive_poll_loop`] beat ended. A closure cannot `break` its caller's loop,
/// and flipping `stop` would mean a graceful drain, so [`PollBeat::Faulted`] is how a beat
/// ends the loop unrecoverably.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PollBeat {
    /// The beat claimed a unit and ran it to a non-failing finish.
    Worked,
    /// The beat found nothing to do (or gave up on this beat): take the interval.
    Idle,
    /// The beat hit an unrecoverable condition: end the loop and fail the service with
    /// this operator-facing sentence.
    Faulted(String),
}

/// The shared claim-and-run poll loop every provider trigger drives: each beat waits the
/// jittered `interval` through [`wait_or_run_now`], then runs `tick`.
///
/// A working beat re-polls immediately, since work found means more is probably queued;
/// an idle or failed beat waits a fresh interval, so an exhausted board and an
/// immediately re-claimable failure both stay paced. The first beat is also zero: the
/// interval is the gap between checks, so a fresh pool copy claims as soon as its `init`
/// returns. The zero re-poll still goes through the wait, so it can never outrun a
/// pending stop.
pub fn drive_poll_loop(
    gate: &RunGate,
    clock: &dyn Clock,
    stop: &StopToken,
    interval: &DurationSpec,
    report: &ReportHandle,
    mut tick: impl FnMut() -> PollBeat,
) -> DriveOutcome {
    // The wait is the gap between checks, never a delay before the first one.
    let mut next = Duration::ZERO;
    loop {
        // The next check, reported as the bare `Next` countdown.
        report.next_run(Some(next));
        match wait_or_run_now(gate, clock, next, stop) {
            RunWait::Interrupted => return DriveOutcome::Drained,
            RunWait::Elapsed | RunWait::RunNow => {
                // Clear the countdown while the poll runs: an idle badge with a dead countdown
                // is a lie.
                report.next_run(None);
                next = match tick() {
                    PollBeat::Worked => Duration::ZERO,
                    PollBeat::Idle => crate::jitter::sample(interval),
                    PollBeat::Faulted(reason) => return DriveOutcome::Faulted(reason),
                };
            }
        }
    }
}

/// Runs a service only on operator demand (the `manual` kind, ADR-0028): the trigger
/// whose native wait never elapses. Its sole run path is the `[t]` key, through the same
/// [`RunGate`] as every other trigger.
#[derive(Debug)]
pub struct ManualTrigger {
    base: RunContext,
    /// The operator run-now gate (`[t]`), the trigger's only run path.
    gate: RunGate,
}

impl ManualTrigger {
    /// The idle cap the drive loop parks over between runs; a run or a stop wakes it at
    /// once, so this only bounds a spurious re-arm.
    pub(crate) const IDLE_CAP: Duration = Duration::from_secs(3600);

    /// A `manual` trigger building each run from `base`, running only on the operator's `[t]`.
    #[must_use]
    pub fn new(base: RunContext) -> Self {
        Self {
            base,
            gate: RunGate::new(),
        }
    }
}

impl Trigger for ManualTrigger {
    fn drive(
        &self,
        runner: &(dyn StepsRunner + Sync),
        clock: &dyn Clock,
        stop: &StopToken,
    ) -> DriveOutcome {
        // An elapsed cap simply re-arms: a `manual` service never runs on the clock.
        loop {
            match wait_or_run_now(&self.gate, clock, Self::IDLE_CAP, stop) {
                RunWait::Interrupted => return DriveOutcome::Drained,
                RunWait::RunNow => {
                    run_from(runner, &self.base, stop);
                }
                RunWait::Elapsed => {}
            }
        }
    }

    fn run_now(&self) {
        self.gate.request();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::RunToken;
    use crate::schedule::{DailySchedule, HourlySchedule, MonthlySchedule};
    use crate::signal::Signal;
    use crate::sync::StopToken;
    use crate::testutil::{
        CountingRunner, FakeClock, FakeWallClock, RecordingDueJournal, RecordingReporter,
        ScriptRunner, Tick, ZoneShift,
    };
    use crate::wallclock::{CivilMinute, CivilTime, Weekday};
    use std::sync::Arc;

    fn base() -> RunContext {
        RunContext::new("/work", "/scratch/run1", RunToken::new("run1"))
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
    fn a_range_every_resamples_the_gap_each_cycle() {
        // A `2m~3m` interval re-samples the gap per cycle, so successive waits land
        // in `[2m,3m]` and vary. `FakeClock::now` is constant, so each recorded wait
        // is exactly the sampled `every` (initial anchor + one re-anchor per run).
        let trigger = IntervalTrigger::new(
            DurationSpec::Range {
                lo: Duration::from_secs(120),
                hi: Duration::from_secs(180),
            },
            base(),
        );
        let runner = CountingRunner::new();
        // Enough elapsed ticks that all-equal draws are effectively impossible.
        let mut ticks: Vec<Tick> = std::iter::repeat_n(Tick::Elapsed, 16).collect();
        ticks.push(Tick::Interrupted);
        let clock = FakeClock::new(ticks);
        let stop = StopToken::new();

        trigger.drive(&runner, &clock, &stop);

        let waits = clock.waits();
        let lo = Duration::from_secs(120);
        let hi = Duration::from_secs(180);
        for w in &waits {
            assert!((lo..=hi).contains(w), "sampled gap out of range: {w:?}");
        }
        let distinct = waits.iter().collect::<std::collections::HashSet<_>>().len();
        assert!(distinct > 1, "gap never varied across cycles: {waits:?}");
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
            utc_offset: 0,
        }
    }

    /// A civil time on a **real** June 2026 date — the same month [`civ`] pins, but with
    /// the day carried rather than fixed, so a script that crosses midnight has a
    /// forward-going [`crate::schedule::instant_serial`].
    ///
    /// [`civ`] pins every time to the 24th and varies only the weekday, which is fine for
    /// a same-day fixture but sends the serial *backwards* across a "Mon → Tue" script —
    /// silently making a slept-across make-up never run. `day` and `weekday` must agree:
    /// 2026-06-22 is a Monday, -23 a Tuesday, -24 a Wednesday.
    fn civ_on(day: u8, weekday: Weekday, hour: u8, minute: u8, second: u8) -> CivilTime {
        CivilTime {
            year: 2026,
            month: 6,
            day,
            hour,
            minute,
            second,
            weekday,
            utc_offset: 0,
        }
    }

    /// A wall-clock trigger runs only on a beat whose step reaches its target; a capped
    /// drift step is a recheck, never a run. One row per (kind, zone, civil reads) →
    /// (runs, the zone the wall clock was first asked for): the configured zone is
    /// threaded into `civil_now`. Each script ends on an interrupt.
    #[test]
    fn a_wall_clock_trigger_runs_on_a_reaching_step_only() {
        use Weekday::Mon;
        let daily = |tz: &str| {
            Schedule::Daily(DailySchedule::new(
                vec![780],
                Weekday::ALL.to_vec(),
                tz.into(),
            ))
        };
        let hourly = || {
            Schedule::Hourly(HourlySchedule::new(
                vec![0],
                None,
                Weekday::ALL.to_vec(),
                String::new(),
            ))
        };
        // Day 24 is the `civ` helper's fixed date, so it is the current day-of-month.
        let monthly = |tz: &str| {
            Schedule::Monthly(MonthlySchedule::new(
                vec![780],
                vec![24],
                false,
                Vec::new(),
                tz.into(),
            ))
        };
        let rows = [
            (
                "daily, reaching",
                daily("America/Chicago"),
                vec![civ(Mon, 12, 59, 30)],
                1,
            ),
            ("daily, capped", daily(""), vec![civ(Mon, 10, 0, 0)], 0),
            ("hourly, reaching", hourly(), vec![civ(Mon, 10, 59, 30)], 1),
            (
                "hourly, capped then reaching",
                hourly(),
                vec![civ(Mon, 10, 20, 0), civ(Mon, 10, 59, 30)],
                1,
            ),
            (
                "monthly, reaching",
                monthly("Pacific/Auckland"),
                vec![civ(Mon, 12, 59, 30)],
                1,
            ),
            ("monthly, capped", monthly(""), vec![civ(Mon, 10, 0, 0)], 0),
        ];
        for (label, sched, reads, runs) in rows {
            let tz = sched.tz().to_owned();
            let mut ticks = vec![Tick::Elapsed; reads.len()];
            ticks.push(Tick::Interrupted);
            let wall = Arc::new(FakeWallClock::new(reads));
            let trigger =
                CalendarTrigger::new(sched, Box::new(WallClockProbe(Arc::clone(&wall))), base());
            let runner = CountingRunner::new();
            trigger.drive(&runner, &FakeClock::new(ticks), &StopToken::new());
            assert_eq!(
                (runner.runs(), wall.seen_zones()[0].clone()),
                (runs, tz),
                "{label}"
            );
        }
    }

    // --- exactly-once dedup: a timed trigger runs once per due time

    #[test]
    fn wall_clock_backward_jump_does_not_rerun() {
        // The prime double-run vector: run 13:00, then a capped recheck at
        // 13:00:10 (no run), then the wall clock steps BACK to 12:59:30 (NTP/manual
        // set) and `next_gap` re-selects 13:00 — the ratchet suppresses the rerun.
        // Without the guard this drive would run twice; with it, exactly once.
        let sched = DailySchedule::new(vec![780], Weekday::ALL.to_vec(), String::new());
        let wall = Box::new(FakeWallClock::new([
            civ(Weekday::Mon, 12, 59, 30),
            civ(Weekday::Mon, 13, 0, 10),
            civ(Weekday::Mon, 12, 59, 30),
        ]));
        let trigger = CalendarTrigger::new(Schedule::Daily(sched), wall, base());
        let runner = CountingRunner::new();
        let clock = FakeClock::new([
            Tick::Elapsed,
            Tick::Elapsed,
            Tick::Elapsed,
            Tick::Interrupted,
        ]);
        let stop = StopToken::new();

        trigger.drive(&runner, &clock, &stop);

        assert_eq!(runner.runs(), 1, "a backward clock jump must not rerun");
    }

    #[test]
    fn no_double_run_on_restart() {
        // AC "service restart / `afkd` relaunch". Drive once to a run (12:59:30 →
        // 13:00), then re-drive the retained trigger — the restart's fresh loop resets
        // `last_run`, and the real clock has advanced to 13:00:20, so `next_gap`
        // edge-skips 13:00 to tomorrow. The restart never doubles the run.
        let sched = DailySchedule::new(vec![780], Weekday::ALL.to_vec(), String::new());
        let wall = Box::new(FakeWallClock::new([
            civ(Weekday::Mon, 12, 59, 30),
            civ(Weekday::Mon, 13, 0, 20),
        ]));
        let trigger = CalendarTrigger::new(Schedule::Daily(sched), wall, base());
        let runner = CountingRunner::new();

        // Drive #1: the target is reached, one run.
        trigger.drive(
            &runner,
            &FakeClock::new([Tick::Elapsed, Tick::Interrupted]),
            &StopToken::new(),
        );
        assert_eq!(runner.runs(), 1);

        // Drive #2 (restart / re-arm): fresh loop, `now` already at 13:00:20 → edge-skip.
        trigger.drive(
            &runner,
            &FakeClock::new([Tick::Elapsed, Tick::Interrupted]),
            &StopToken::new(),
        );
        assert_eq!(
            runner.runs(),
            1,
            "a restart at/after the target must not rerun"
        );
    }

    /// A reading on `date` at `time`, taken under `utc_offset` seconds east of UTC.
    fn reading(
        (year, month, day): (i32, u8, u8),
        weekday: Weekday,
        (hour, minute, second): (u8, u8, u8),
        utc_offset: i32,
    ) -> CivilTime {
        CivilTime {
            year,
            month,
            day,
            hour,
            minute,
            second,
            weekday,
            utc_offset,
        }
    }

    fn fall_back() -> ZoneShift {
        ZoneShift {
            at: crate::schedule::days_from_civil(2026, 10, 25) * 86_400 + 3600,
            before: 7200,
            after: 3600,
        }
    }

    fn spring_forward() -> ZoneShift {
        ZoneShift {
            at: crate::schedule::days_from_civil(2027, 3, 28) * 86_400 + 3600,
            before: 3600,
            after: 7200,
        }
    }

    /// Drives a `daily` on `targets` (minutes of day) through `reads` in a zone that shifts
    /// once, one elapsed wait per read and then a stop: the runs, and every wait asked for.
    fn drive_through(
        targets: Vec<u32>,
        shift: ZoneShift,
        reads: Vec<CivilTime>,
    ) -> (usize, Vec<Duration>) {
        let mut ticks = vec![Tick::Elapsed; reads.len()];
        ticks.push(Tick::Interrupted);
        let sched = DailySchedule::new(targets, Weekday::ALL.to_vec(), String::new());
        let wall = Box::new(FakeWallClock::new(reads).with_shift(shift));
        let trigger = CalendarTrigger::new(Schedule::Daily(sched), wall, base());
        let runner = CountingRunner::new();
        let clock = FakeClock::new(ticks);
        trigger.drive(&runner, &clock, &StopToken::new());
        (runner.runs(), clock.waits())
    }

    /// Whole-second waits, as [`drive_through`] reports them.
    fn secs(waits: &[u64]) -> Vec<Duration> {
        waits.iter().copied().map(Duration::from_secs).collect()
    }

    #[test]
    fn a_daily_across_a_change_of_offset_runs_once_at_its_real_instant() {
        let fall_day = (2026, 10, 25);
        let spring_day = (2027, 3, 28);
        // The spring-forward reads: at 01:59:30 CET, then 03:00:10 CEST.
        let spring_reads = || {
            vec![
                reading(spring_day, Weekday::Sun, (1, 59, 30), 3600),
                reading(spring_day, Weekday::Sun, (3, 0, 10), 7200),
            ]
        };
        let rows = [
            (
                // At 02:59:30 CEST the 03:00 target is an hour and 30 s away, since the clock
                // falls back to 02:00 CET first: capped steps through the repeated hour, and
                // the one run is the 30 s wait from 02:59:30 CET.
                "fall back: 03:00 runs once, at 03:00 CET",
                vec![180],
                fall_back(),
                vec![
                    reading(fall_day, Weekday::Sun, (2, 59, 30), 7200),
                    reading(fall_day, Weekday::Sun, (2, 0, 30), 3600),
                    reading(fall_day, Weekday::Sun, (2, 59, 30), 3600),
                    reading(fall_day, Weekday::Sun, (3, 0, 10), 3600),
                ],
                (1, secs(&[60, 60, 30, 60, 60])),
            ),
            (
                // At 01:59:30 CET the clock jumps to 03:00 CEST in 30 s, so 03:00 is a
                // reaching wait.
                "spring forward: 03:00 runs at 03:00 CEST",
                vec![180],
                spring_forward(),
                spring_reads(),
                (1, secs(&[30, 60, 60])),
            ),
            (
                // The clock jumps 01:59→03:00, skipping 02:00..03:00. A 02:30 target runs at
                // the day's first real minute after it, the change.
                "spring forward: a skipped 02:30 runs at the change",
                vec![150],
                spring_forward(),
                spring_reads(),
                (1, secs(&[30, 60, 60])),
            ),
            (
                // With 03:00 beside the skipped 02:30, that one instant runs once.
                "spring forward: a skipped 02:30 beside 03:00 runs once",
                vec![150, 180],
                spring_forward(),
                spring_reads(),
                (1, secs(&[30, 60, 60])),
            ),
            (
                // The clock reads 02:30 twice. The first runs; at the second 02:29:30 the
                // search has already passed today's 02:30 and waits in capped steps for
                // tomorrow's.
                "fall back: a repeated 02:30 runs on its first occurrence only",
                vec![150],
                fall_back(),
                vec![
                    reading(fall_day, Weekday::Sun, (2, 29, 30), 7200),
                    reading(fall_day, Weekday::Sun, (2, 29, 30), 3600),
                ],
                (1, secs(&[30, 60, 60])),
            ),
        ];
        for (label, targets, shift, reads, expected) in rows {
            assert_eq!(drive_through(targets, shift, reads), expected, "{label}");
        }
    }

    // --- operator forced run (`[t]`) on scheduled triggers -----------------

    #[test]
    fn interval_forced_run_inserts_one_run_without_dropping_native_ticks() {
        // A forced run on an interval service INSERTS one run — it neither replaces
        // nor drops a native tick. Pre-`run_now()` sets the pending run; the first beat's
        // `UntilStop` wakes on the gate's flipped child (the forced run), then two native
        // `Elapsed` ticks each run, then a stop drains. Three runs = one forced + two
        // native, proving the forced run rides alongside the schedule.
        let trigger = IntervalTrigger::with_default_interval(base());
        trigger.run_now(); // operator pressed `t` before the loop parks
        let runner = CountingRunner::new();
        let clock = FakeClock::new([
            Tick::UntilStop, // woken by the pending run → forced run
            Tick::Elapsed,   // native tick
            Tick::Elapsed,   // native tick
            Tick::Interrupted,
        ]);
        let stop = StopToken::new();

        trigger.drive(&runner, &clock, &stop);

        assert_eq!(
            runner.runs(),
            3,
            "one forced run is inserted alongside every native tick, none dropped"
        );
    }

    #[test]
    fn wall_clock_forced_run_runs_even_when_not_reaching() {
        // `[t]` forces a run on a wall-clock service even when the schedule is far
        // from reaching, and it leaves the civil schedule untouched. civil_now 10:00 is 3h
        // from the 13:00 target (a capped, non-reaching step that never runs natively);
        // pre-`run_now()` forces one run anyway. A following read at 12:59:30 reaches the
        // target and STILL runs — proof the forced run did not advance `last_run`.
        let sched = DailySchedule::new(vec![780], Weekday::ALL.to_vec(), String::new());
        let wall = Box::new(FakeWallClock::new([
            civ(Weekday::Mon, 10, 0, 0),   // far (capped) → forced run only
            civ(Weekday::Mon, 12, 59, 30), // reaching → native run
        ]));
        let trigger = CalendarTrigger::new(Schedule::Daily(sched), wall, base());
        trigger.run_now(); // operator pressed `t` before the loop parks
        let runner = CountingRunner::new();
        let clock = FakeClock::new([
            Tick::UntilStop, // woken by the pending run → forced run (non-reaching step)
            Tick::Elapsed,   // reaching step → native run
            Tick::Interrupted,
        ]);
        let stop = StopToken::new();

        trigger.drive(&runner, &clock, &stop);

        assert_eq!(
            runner.runs(),
            2,
            "the forced run executes off-schedule and leaves the day's target to run too"
        );
    }

    /// A runner that runs `on_first` re-entrantly during its **first** run — used to
    /// prove a run landing mid-run stays sequential (the second run happens after the
    /// first returns, never in parallel). Local rather than
    /// [`crate::testutil::ScriptRunner`] because it *acts* during its own run: the shared
    /// runner is passive by design, so that it never introduces timing coupling into a
    /// consumer that only wants a scripted signal.
    struct ReentrantRunner {
        runs: std::sync::atomic::AtomicUsize,
        on_first: Box<dyn Fn() + Send + Sync>,
    }
    impl ReentrantRunner {
        fn new(on_first: impl Fn() + Send + Sync + 'static) -> Self {
            Self {
                runs: std::sync::atomic::AtomicUsize::new(0),
                on_first: Box::new(on_first),
            }
        }
        fn runs(&self) -> usize {
            self.runs.load(std::sync::atomic::Ordering::SeqCst)
        }
    }
    impl StepsRunner for ReentrantRunner {
        fn run_once(&self, _base: &RunContext) -> Signal {
            let n = self.runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                (self.on_first)();
            }
            Signal::Proceed
        }
        fn run_body(&self, _base: &RunContext, _body: &crate::step::Body) -> Signal {
            Signal::Proceed
        }
    }

    #[test]
    fn forced_run_while_busy_stays_sequential() {
        // Overlap-safety: a run that lands WHILE a run is in flight does not start a
        // second concurrent run — the synchronous drive loop only takes the pending run
        // on its next beat, after the current run returns. The runner runs the trigger
        // during its first run; the forced follow-up therefore runs strictly afterward.
        let trigger = Arc::new(IntervalTrigger::with_default_interval(base()));
        let t = Arc::clone(&trigger);
        let runner = ReentrantRunner::new(move || t.run_now());
        // First beat elapses natively (run #1, which runs the trigger mid-run); the
        // second beat is woken by that pending run (run #2); then a stop drains.
        let clock = FakeClock::new([Tick::Elapsed, Tick::UntilStop, Tick::Interrupted]);
        let stop = StopToken::new();

        trigger.drive(&runner, &clock, &stop);

        assert_eq!(
            runner.runs(),
            2,
            "the mid-run request produces exactly one sequential follow-up, never a parallel run"
        );
    }

    // --- `manual` trigger (run only on operator demand) -------------------

    #[test]
    fn manual_runs_once_per_operator_signal_and_never_on_the_clock() {
        // AC "zero automatic runs": a `manual` service never runs on the clock. Even a
        // clock full of `Elapsed` idle-cap ticks yields no run; the stop drains the loop.
        let trigger = ManualTrigger::new(base());
        let runner = CountingRunner::new();
        let clock = FakeClock::new([
            Tick::Elapsed,
            Tick::Elapsed,
            Tick::Elapsed,
            Tick::Interrupted,
        ]);
        trigger.drive(&runner, &clock, &StopToken::new());
        assert_eq!(runner.runs(), 0, "no signal ⇒ no automatic run");

        // AC "runs only via `t`": a pre-`run_now()` forces exactly one run — the parked
        // idle wait wakes on the gate's flipped child — then the stop drains the loop.
        trigger.run_now(); // operator pressed `t`
        let clock = FakeClock::new([Tick::UntilStop, Tick::Interrupted]);
        trigger.drive(&runner, &clock, &StopToken::new());
        assert_eq!(runner.runs(), 1, "one run per operator run signal");
    }

    // --- the shared claim-and-run poll loop (`drive_poll_loop`) ------------

    #[test]
    fn poll_loop_a_working_beat_repolls_now_an_idle_beat_waits_the_interval() {
        // The cadence rule, centralised (AC): a beat that DID work (`tick` → true)
        // re-polls immediately — its next wait is `Duration::ZERO`; an empty/failed beat
        // (`tick` → false) falls back to the full interval. Script `[true, false, true]`
        // over `Elapsed` beats and read the recorded waits back.
        let gate = RunGate::new();
        let clock = FakeClock::new([
            Tick::Elapsed,
            Tick::Elapsed,
            Tick::Elapsed,
            Tick::Interrupted,
        ]);
        let stop = StopToken::new();
        let interval = DurationSpec::Fixed(Duration::from_secs(180));
        let mut did =
            std::collections::VecDeque::from([PollBeat::Worked, PollBeat::Idle, PollBeat::Worked]);

        drive_poll_loop(
            &gate,
            &clock,
            &stop,
            &interval,
            &ReportHandle::noop(),
            || did.pop_front().unwrap_or(PollBeat::Idle),
        );

        // First wait is the arm-time ZERO (the poller checks the moment it arms); then
        // ZERO (worked), interval (idle), ZERO (worked). Positions 3 and 4 are what
        // discriminate an idle beat from a working one.
        assert_eq!(
            clock.waits(),
            vec![
                Duration::ZERO,
                Duration::ZERO,
                Duration::from_secs(180),
                Duration::ZERO,
            ],
        );
    }

    #[test]
    fn poll_loop_immediate_repoll_stays_stop_responsive() {
        // The immediate re-poll routes through `wait_or_run_now`, so a pending stop still
        // ends the loop — an immediate re-poll cannot outrun a shutdown. The working beat
        // flips the stop, so its ZERO re-poll observes it and drains rather than spinning.
        let gate = RunGate::new();
        let clock = FakeClock::new([Tick::Elapsed, Tick::UntilStop]);
        let stop = StopToken::new();
        let interval = DurationSpec::Fixed(Duration::from_secs(180));
        let mut ticks = 0u32;

        drive_poll_loop(
            &gate,
            &clock,
            &stop,
            &interval,
            &ReportHandle::noop(),
            || {
                ticks += 1;
                stop.stop();
                PollBeat::Worked
            },
        );

        // One working beat (the arm-time ZERO), then its ZERO re-poll sees the stop.
        assert_eq!(ticks, 1);
        assert_eq!(clock.waits(), vec![Duration::ZERO, Duration::ZERO]);
    }

    #[test]
    fn poll_loop_checks_at_once_on_arming_then_takes_the_interval() {
        // A poller checks the moment it arms — its first wait is `ZERO`, with no
        // `every` in front of it, so a freshly minted pool copy starts claiming
        // within its `init` time. An *empty* first check falls straight back to a
        // freshly sampled interval, so nothing spins the vendor API at arm.
        let gate = RunGate::new();
        let clock = FakeClock::new([Tick::Elapsed, Tick::Interrupted]);
        let stop = StopToken::new();
        let interval = DurationSpec::Fixed(Duration::from_secs(180));
        let mut ticks = 0u32;

        drive_poll_loop(
            &gate,
            &clock,
            &stop,
            &interval,
            &ReportHandle::noop(),
            || {
                ticks += 1;
                PollBeat::Idle // the board was empty
            },
        );

        assert_eq!(ticks, 1, "the armed poller checked once");
        assert_eq!(
            clock.waits(),
            vec![Duration::ZERO, Duration::from_secs(180)],
            "no interval before the first check, a fresh one after an empty check",
        );
    }

    #[test]
    fn poll_loop_a_run_pending_at_arm_collapses_into_one_check() {
        // A `[t]` pending at arm time is absorbed by the same arm-time beat — the
        // gate's wake child is born flipped, so the zero wait surfaces as `RunNow` and the
        // beat polls once. One check, not two (an arm check plus a forced one).
        let gate = RunGate::new();
        gate.request(); // operator pressed `t` before the loop parks
        let clock = FakeClock::new([Tick::UntilStop, Tick::Interrupted]);
        let stop = StopToken::new();
        let interval = DurationSpec::Fixed(Duration::from_secs(180));
        let mut ticks = 0u32;

        drive_poll_loop(
            &gate,
            &clock,
            &stop,
            &interval,
            &ReportHandle::noop(),
            || {
                ticks += 1;
                PollBeat::Idle
            },
        );

        assert_eq!(ticks, 1, "the pending run folded into the arm-time check");
        assert_eq!(
            clock.waits(),
            vec![Duration::ZERO, Duration::from_secs(180)]
        );
    }

    #[test]
    fn a_faulted_beat_ends_the_poll_loop_carrying_its_reason() {
        // A beat that hits something unrecoverable ends the loop then and there — the
        // remaining ticks are never polled, so the trigger stops pretending to work — and
        // the reason travels out verbatim for the supervisor to crash the service with.
        // The contrast is the point: the same script with an idle beat keeps polling.
        let reason = "label “afkd/claimed” cannot be created on acme/widgets: 403 forbidden";
        let script = || FakeClock::new([Tick::Elapsed, Tick::Elapsed, Tick::Interrupted]);
        let interval = DurationSpec::Fixed(Duration::from_secs(180));

        let mut faulted_beats = 0u32;
        let outcome = drive_poll_loop(
            &RunGate::new(),
            &script(),
            &StopToken::new(),
            &interval,
            &ReportHandle::noop(),
            || {
                faulted_beats += 1;
                PollBeat::Faulted(reason.to_owned())
            },
        );
        assert_eq!(outcome, DriveOutcome::Faulted(reason.to_owned()));
        assert_eq!(faulted_beats, 1, "the fault ended the loop on its own beat");

        // The same script, idling instead: every beat runs and the loop drains on the stop.
        let mut idle_beats = 0u32;
        let outcome = drive_poll_loop(
            &RunGate::new(),
            &script(),
            &StopToken::new(),
            &interval,
            &ReportHandle::noop(),
            || {
                idle_beats += 1;
                PollBeat::Idle
            },
        );
        assert_eq!(outcome, DriveOutcome::Drained);
        assert_eq!(idle_beats, 2, "an idle beat is not a fault");
    }

    // --- the next-run countdown export (ADR-0070) -------------------------

    /// A recorder opted into the next-run countdown, which is off by default (a drive
    /// loop emits it every beat), read back with `next_runs()`.
    fn next_run_recorder() -> Arc<RecordingReporter> {
        Arc::new(RecordingReporter::new().recording_next_run())
    }

    #[test]
    fn interval_forced_run_redraws_the_deadline() {
        // An interval service exports its pending deadline as the next-run countdown, and
        // a `[t]` forced run re-draws it: the forced run starts a fresh period, jitter and
        // all, measured from that run. Every beat re-samples the `120s~180s` range, whose
        // sample is millisecond-granular (60 001 distinct values), so the report *before*
        // the forced beat differing from the one *after* it is decisive — an accidental
        // equality is a 1-in-60 001 event, the same argument `jitter.rs` already leans on
        // in the other direction. Pre-`run_now()`; the first `UntilStop` beat is woken by that
        // run (a forced run, deadline re-drawn), then native `Elapsed` beats each
        // re-anchor. `FakeClock::now` is constant, so each reported gap *is* the draw.
        let recorder = next_run_recorder();
        let trigger = IntervalTrigger::new(
            DurationSpec::Range {
                lo: Duration::from_secs(120),
                hi: Duration::from_secs(180),
            },
            base(),
        )
        .with_report(recorder.handle("svc"));
        trigger.run_now(); // operator pressed `t` before the loop parks
        let runner = CountingRunner::new();
        let mut ticks = vec![Tick::UntilStop];
        ticks.extend(std::iter::repeat_n(Tick::Elapsed, 16));
        ticks.push(Tick::Interrupted);
        trigger.drive(&runner, &FakeClock::new(ticks), &StopToken::new());

        assert_eq!(
            runner.runs(),
            17,
            "one forced run plus every native tick, none dropped"
        );
        let reports = recorder.next_runs();
        // The report before the `RunNow` beat (iteration 1) differs from the one after it
        // (iteration 2): the forced run re-anchored the deadline on a fresh draw.
        assert_ne!(
            reports[0], reports[1],
            "a forced run re-draws the reported deadline: {reports:?}"
        );
        // And the beat after the forced run reports a *valid* fresh draw, not the
        // remainder of the pre-run deadline.
        for report in [reports[0], reports[1]] {
            let gap = report.expect("an interval beat always reports a countdown");
            assert!(
                (Duration::from_secs(120)..=Duration::from_secs(180)).contains(&gap),
                "each reported countdown is a fresh in-range sample: {reports:?}"
            );
        }
        // The native `Elapsed` beats re-anchor a fresh `Range` sample each cycle, so the
        // countdown varies across them — the deadline is live, not frozen.
        let distinct = reports
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len();
        assert!(
            distinct > 1,
            "a native tick re-anchors the deadline: {reports:?}"
        );
    }

    #[test]
    fn poll_loop_reports_the_next_check_countdown() {
        // A poller exports its next **check** as the countdown (ADR-0070 §1 pollers): the
        // first beat reports the arm-time `ZERO`, a working beat's immediate re-poll
        // reports `ZERO` too, an idle beat the freshly sampled interval. Each run beat
        // first clears the countdown (`None`) while the
        // poll/claim runs, before the loop head re-reports fresh. Same `[true, false]`
        // script as the cadence test, read back as reported countdowns rather than waits.
        let recorder = next_run_recorder();
        let gate = RunGate::new();
        let clock = FakeClock::new([Tick::Elapsed, Tick::Elapsed, Tick::Interrupted]);
        let stop = StopToken::new();
        let interval = DurationSpec::Fixed(Duration::from_secs(180));
        let mut did = std::collections::VecDeque::from([PollBeat::Worked, PollBeat::Idle]);
        drive_poll_loop(
            &gate,
            &clock,
            &stop,
            &interval,
            &recorder.handle("svc"),
            || did.pop_front().unwrap_or(PollBeat::Idle),
        );
        // ZERO (arm) → (run) None → ZERO (worked) → (run) None → interval (idle, pre-stop).
        assert_eq!(
            recorder.next_runs(),
            vec![
                Some(Duration::ZERO),
                None,
                Some(Duration::ZERO),
                None,
                Some(Duration::from_secs(180)),
            ],
        );
    }

    #[test]
    fn poll_loop_clears_the_countdown_on_a_forced_beat() {
        // Pressing `[t]` on an idle poller blanks its `Next` cell immediately — the
        // moment the wait ends, the loop clears the countdown (`None`) for the duration of
        // the poll/claim, then re-arms fresh at the next loop head. A pre-`request()`ed
        // gate wakes the first `UntilStop` beat as a `RunNow`, the tick polls empty
        // (`false`), and the second beat sees the stop.
        let recorder = next_run_recorder();
        let gate = RunGate::new();
        gate.request(); // operator pressed `t` before the loop parks
        let clock = FakeClock::new([Tick::UntilStop, Tick::Interrupted]);
        let stop = StopToken::new();
        let interval = DurationSpec::Fixed(Duration::from_secs(180));
        drive_poll_loop(
            &gate,
            &clock,
            &stop,
            &interval,
            &recorder.handle("svc"),
            || PollBeat::Idle, // empty poll: the claimed unit did no work
        );
        // Some(ZERO) (arm) → (forced run) None → Some(interval): the `[t]` beat's blank
        // sits between the two loop-head reports, and the empty poll re-arms fresh.
        assert_eq!(
            recorder.next_runs(),
            vec![Some(Duration::ZERO), None, Some(Duration::from_secs(180)),],
        );
    }

    // --- `run_missed`: the durable next-due record --------------------------

    /// The period every `run_missed` interval test uses: `every 24h`, the case the durable
    /// record exists for (a daemon restarted more often than the period would otherwise
    /// never reach its first run).
    const DAY: Duration = Duration::from_hours(24);

    /// The service name every record below is keyed on — packaged, as a real one is.
    const OWNER: &str = "afkd.reports";

    /// An `every 24h` interval trigger bound to `journal`'s record for [`OWNER`].
    fn interval_with_due(journal: &Arc<RecordingDueJournal>) -> IntervalTrigger {
        IntervalTrigger::new(DurationSpec::Fixed(DAY), base()).with_due(DueTracker::new(
            Arc::clone(journal) as Arc<dyn crate::duejournal::DueJournal>,
            OWNER,
        ))
    }

    /// The tracker the wall-clock tests bind, over `journal`'s record for [`OWNER`].
    fn tracker(journal: &Arc<RecordingDueJournal>) -> DueTracker {
        DueTracker::new(
            Arc::clone(journal) as Arc<dyn crate::duejournal::DueJournal>,
            OWNER,
        )
    }

    /// Only the `set:` calls, in order — the write-cadence seam (one per arm, one per
    /// run, never one per drift-recheck beat).
    fn writes(journal: &RecordingDueJournal) -> Vec<String> {
        journal
            .calls()
            .into_iter()
            .filter(|c| c.starts_with("set:"))
            .collect()
    }

    #[test]
    fn a_passed_record_runs_once_at_arm_then_falls_into_a_full_period() {
        // The make-up, and the *at most one* half of it. A record already due (the
        // adapter clamps any past instant — one period back or ten — to `ZERO`) gives a
        // `ZERO` first wait, so the very first beat runs; every wait after it is a full
        // fresh period, so ten missed occurrences still produce exactly one make-up.
        let journal = Arc::new(RecordingDueJournal::seeded(OWNER, Duration::ZERO));
        let trigger = interval_with_due(&journal);
        let runner = CountingRunner::new();
        let clock = FakeClock::new([Tick::Elapsed, Tick::Elapsed, Tick::Interrupted]);

        assert_eq!(
            trigger.drive(&runner, &clock, &StopToken::new()),
            DriveOutcome::Drained
        );

        assert_eq!(
            clock.waits(),
            vec![Duration::ZERO, DAY, DAY],
            "one immediate make-up, then the ordinary cadence",
        );
        assert_eq!(runner.runs(), 2, "the make-up plus one ordinary period");
        assert_eq!(
            writes(&journal),
            vec![
                format!("set:{OWNER}:0s"),
                format!("set:{OWNER}:86400s"),
                format!("set:{OWNER}:86400s"),
            ],
            "the arm write, then a full fresh period recorded after each run",
        );
    }

    #[test]
    fn a_half_spent_period_waits_only_the_remainder() {
        // The restart-reset fix: an `every 24h` service restarted 12h in waits out the
        // remaining 12h instead of starting the day over — then re-anchors a full period.
        let journal = Arc::new(RecordingDueJournal::seeded(OWNER, DAY / 2));
        let trigger = interval_with_due(&journal);
        let runner = CountingRunner::new();
        let clock = FakeClock::new([Tick::Elapsed, Tick::Interrupted]);

        trigger.drive(&runner, &clock, &StopToken::new());

        // `FakeClock::now` is constant, so each recorded wait *is* the deadline gap.
        assert_eq!(clock.waits(), vec![DAY / 2, DAY]);
        assert_eq!(runner.runs(), 1);
    }

    #[test]
    fn a_record_longer_than_the_period_is_clamped_to_it() {
        // A backward clock jump, an `every` shortened across a reload, or a hand-edited
        // file must never push a run further out than the configured period.
        let journal = Arc::new(RecordingDueJournal::seeded(OWNER, 30 * DAY));
        let trigger = interval_with_due(&journal);
        let clock = FakeClock::new([Tick::Interrupted]);

        trigger.drive(&CountingRunner::new(), &clock, &StopToken::new());

        assert_eq!(
            clock.waits(),
            vec![DAY],
            "clamped to the freshly sampled every"
        );
        assert_eq!(
            journal.recorded(OWNER),
            Some(DAY),
            "and the clamped value is what is recorded, so the clamp is not re-derived",
        );
    }

    #[test]
    fn no_record_waits_the_ordinary_first_period_and_records_it() {
        // A first run, a renamed service, or `run_missed` newly switched on: anchor now,
        // wait the full period, plus the arm write that makes
        // the *next* start a restore rather than another fresh anchor.
        let journal = Arc::new(RecordingDueJournal::new());
        let trigger = interval_with_due(&journal);
        let clock = FakeClock::new([Tick::Interrupted]);

        trigger.drive(&CountingRunner::new(), &clock, &StopToken::new());

        assert_eq!(clock.waits(), vec![DAY]);
        assert_eq!(writes(&journal), vec![format!("set:{OWNER}:86400s")]);
    }

    #[test]
    fn a_stop_on_a_make_up_beat_drains_it() {
        // Every make-up rides the ordinary `wait_or_run_now` beat on a `ZERO` wait, so a
        // shutdown that lands first drains it instead of starting a full run in the middle
        // of the graceful stop. Rows: the interval restore; the wall-clock arm make-up,
        // which is reachable (`arm_all` spawns the service thread and `drain_or_force`
        // flips its token in place, so a SIGINT in between finds an overdue `run_missed
        // daily` about to make a run up); and the slept-across make-up on the resume beat
        // (`Tick::Elapsed` ignores the token, so beat 1 still reaches beat 2).
        let daily = |reads: Vec<CivilTime>, journal: &Arc<RecordingDueJournal>| {
            let sched = DailySchedule::new(vec![120], Weekday::ALL.to_vec(), String::new());
            CalendarTrigger::new(
                Schedule::Daily(sched),
                Box::new(FakeWallClock::new(reads)),
                base(),
            )
            .with_due(tracker(journal))
        };
        let restored = Arc::new(RecordingDueJournal::seeded(OWNER, Duration::ZERO));
        let overdue = Arc::new(RecordingDueJournal::seeded(OWNER, Duration::ZERO));
        let resumed = Arc::new(RecordingDueJournal::seeded(OWNER, RESUME_ARM));
        let rows: [(&str, Box<dyn Trigger>, Vec<Tick>); 3] = [
            (
                "interval restore",
                Box::new(interval_with_due(&restored)),
                vec![Tick::Interrupted],
            ),
            (
                "wall-clock arm",
                Box::new(daily(vec![civ(Weekday::Mon, 8, 0, 0)], &overdue)),
                vec![Tick::Interrupted],
            ),
            (
                "resume beat",
                Box::new(daily(resume_script().to_vec(), &resumed)),
                vec![Tick::Elapsed, Tick::Interrupted],
            ),
        ];
        for (label, trigger, ticks) in rows {
            let runner = CountingRunner::new();
            let stop = StopToken::new();
            stop.stop();
            assert_eq!(
                (
                    trigger.drive(&runner, &FakeClock::new(ticks), &stop),
                    runner.runs()
                ),
                (DriveOutcome::Drained, 0),
                "{label}: a drained make-up never runs"
            );
        }
    }

    #[test]
    fn a_forced_run_re_anchors_the_recorded_instant() {
        // The durable record is part of the cadence, and a forced run re-anchors it like
        // any other: a daemon restarted right after an operator poke waits out *that*
        // fresh period rather than resuming the pre-run instant. `FakeClock::now` is
        // constant, so each recorded wait is the gap that was written.
        let journal = Arc::new(RecordingDueJournal::seeded(OWNER, DAY / 2));
        let trigger = interval_with_due(&journal);
        trigger.run_now(); // the operator pressed `t` before the loop parks
        let runner = CountingRunner::new();
        let clock = FakeClock::new([Tick::UntilStop, Tick::Interrupted]);

        trigger.drive(&runner, &clock, &StopToken::new());

        assert_eq!(runner.runs(), 1, "the forced run happened");
        assert_eq!(
            writes(&journal),
            vec![format!("set:{OWNER}:43200s"), format!("set:{OWNER}:86400s")],
            "the arm write of the restored remainder, then the forced run's fresh period",
        );
        assert_eq!(
            clock.waits(),
            vec![DAY / 2, DAY],
            "the restored remainder waited, then a whole fresh period after the forced run",
        );
    }

    #[test]
    fn a_faulted_run_still_advances_the_record() {
        // "A faulted run still counts as it ran": the record advances on every run,
        // ordinary and faulted alike, so a service whose body keeps failing does not
        // accumulate a phantom backlog that makes up a run on every restart. The interval
        // re-anchors a full fresh period; the wall clock re-anchors on the beat after the
        // run, whatever the run returned, so a service whose 13:00 body keeps failing is
        // next due tomorrow rather than staying permanently overdue.
        type Row<'a> = (
            &'static str,
            Box<dyn Trigger>,
            &'a Arc<RecordingDueJournal>,
            Vec<Tick>,
            Duration,
        );
        let interval_journal = Arc::new(RecordingDueJournal::seeded(OWNER, Duration::ZERO));
        let daily_journal = Arc::new(RecordingDueJournal::new());
        let daily = CalendarTrigger::new(
            Schedule::Daily(DailySchedule::new(
                vec![780],
                Weekday::ALL.to_vec(),
                String::new(),
            )),
            Box::new(FakeWallClock::new([
                civ(Weekday::Mon, 12, 59, 30), // reaching → the (faulting) run
                civ(Weekday::Mon, 13, 0, 10),  // edge-skipped to tomorrow's target
            ])),
            base(),
        )
        .with_due(tracker(&daily_journal));
        let rows: [Row<'_>; 2] = [
            (
                "interval",
                Box::new(interval_with_due(&interval_journal)),
                &interval_journal,
                vec![Tick::Elapsed, Tick::Interrupted],
                DAY,
            ),
            (
                "daily",
                Box::new(daily),
                &daily_journal,
                vec![Tick::Elapsed, Tick::Elapsed, Tick::Interrupted],
                Duration::from_secs(24 * 3600 - 10),
            ),
        ];
        for (label, trigger, journal, ticks, recorded) in rows {
            let runner = ScriptRunner::new([Signal::Fault("the report script exited 1".into())]);
            trigger.drive(&runner, &FakeClock::new(ticks), &StopToken::new());
            assert_eq!(
                (runner.seen().len(), journal.recorded(OWNER)),
                (1, Some(recorded)),
                "{label}"
            );
        }
    }

    #[test]
    fn an_unbound_loop_neither_reads_nor_writes_the_journal() {
        // `run_missed` absent or off: both drive loops behave as with no journal and nothing is
        // read or written for that service. The journal is *installed* (as it is on every
        // headless run) but the trigger is unbound — the shape a `run_missed false` service
        // really takes.
        let journal = Arc::new(RecordingDueJournal::seeded(OWNER, Duration::ZERO));

        let interval = IntervalTrigger::new(DurationSpec::Fixed(DAY), base());
        let runner = CountingRunner::new();
        let clock = FakeClock::new([Tick::Elapsed, Tick::Interrupted]);
        interval.drive(&runner, &clock, &StopToken::new());
        assert_eq!(
            clock.waits(),
            vec![DAY, DAY],
            "the untouched interval cadence"
        );
        assert_eq!(runner.runs(), 1, "no make-up without a bound record");

        for (kind, trigger) in wall_clock_triggers(&ReportHandle::noop(), None) {
            let runner = CountingRunner::new();
            trigger.drive(
                &runner,
                &FakeClock::new([Tick::Elapsed, Tick::Interrupted]),
                &StopToken::new(),
            );
            assert_eq!(runner.runs(), 0, "{kind} made nothing up");
        }

        assert!(
            journal.calls().is_empty(),
            "an unbound loop never touches the journal; saw {:?}",
            journal.calls(),
        );

        // Across a resume the documented edge-skip is kept byte for byte: every beat is
        // still the capped drift recheck, where the bound loop over the same script makes
        // the slept-across 02:00 up
        // (`a_target_the_host_slept_across_is_made_up_on_the_resume_beat`).
        let runner = CountingRunner::new();
        let clock = FakeClock::new([Tick::Elapsed, Tick::Elapsed, Tick::Interrupted]);
        CalendarTrigger::new(
            Schedule::Daily(DailySchedule::new(
                vec![120],
                Weekday::ALL.to_vec(),
                String::new(),
            )),
            Box::new(FakeWallClock::new(resume_script())),
            base(),
        )
        .drive(&runner, &clock, &StopToken::new());
        assert_eq!(runner.runs(), 0, "an unbound loop makes nothing up");
        assert_eq!(clock.waits(), vec![Duration::from_secs(60); 3]);
    }

    #[test]
    fn a_wall_clock_miss_is_made_up_once_and_records_the_uncapped_remaining() {
        // The headline case: `daily at "02:00"` on a host asleep from midnight to 08:00 runs once
        // at 08:00, then waits for 02:00 tomorrow. The 18h remaining is recorded **uncapped** —
        // recording the `MAX_WAIT`-capped 60s the wait uses would make every restart look overdue
        // and run a make-up each time.
        let journal = Arc::new(RecordingDueJournal::seeded(OWNER, Duration::ZERO));
        let sched = DailySchedule::new(vec![120], Weekday::ALL.to_vec(), String::new());
        let wall = Box::new(FakeWallClock::new([civ(Weekday::Mon, 8, 0, 0)]));
        let trigger =
            CalendarTrigger::new(Schedule::Daily(sched), wall, base()).with_due(tracker(&journal));
        let runner = CountingRunner::new();
        // The make-up's own `ZERO` beat, then three non-reaching drift rechecks: the
        // 02:00 target is 18h out, so every beat after it is a capped step and none of
        // them may run — or write.
        let clock = FakeClock::new([
            Tick::Elapsed,
            Tick::Elapsed,
            Tick::Elapsed,
            Tick::Elapsed,
            Tick::Interrupted,
        ]);

        trigger.drive(&runner, &clock, &StopToken::new());

        assert_eq!(runner.runs(), 1, "exactly one make-up, whatever the gap");
        assert_eq!(
            writes(&journal),
            vec![format!("set:{OWNER}:{}s", 18 * 3600)],
            "one arm write of the uncapped remaining, and nothing per recheck beat",
        );
        let waits = clock.waits();
        let (make_up, rechecks) = waits.split_first().expect("the loop waited at least once");
        assert_eq!(
            *make_up,
            Duration::ZERO,
            "the make-up is a beat of its own, so a stop can drain it",
        );
        assert!(
            rechecks.iter().all(|w| *w == Duration::from_secs(60)),
            "the waits after it are still the capped drift recheck: {waits:?}",
        );
    }

    #[test]
    fn a_make_up_seeds_the_ratchet_so_a_rewound_target_does_not_double_run() {
        // The make-up runs at 08:00 for an instant that passed while afkd was down; an
        // NTP correction then rewinds the civil clock to 01:59:30, where `next_gap`
        // re-selects today's 02:00 as a *reaching* step. Seeding the ratchet with the
        // make-up's own instant is what suppresses it — without the seed this drive runs
        // twice for one missed occurrence.
        let journal = Arc::new(RecordingDueJournal::seeded(OWNER, Duration::ZERO));
        let sched = DailySchedule::new(vec![120], Weekday::ALL.to_vec(), String::new());
        let wall = Box::new(FakeWallClock::new([
            civ(Weekday::Mon, 8, 0, 0),   // the make-up's own read
            civ(Weekday::Mon, 1, 59, 30), // rewound: 02:00 is 30s away → reaching
        ]));
        let trigger =
            CalendarTrigger::new(Schedule::Daily(sched), wall, base()).with_due(tracker(&journal));
        let runner = CountingRunner::new();

        // The make-up's `ZERO` beat, then the rewound beat that *reaches* 02:00 — the one
        // the ratchet has to suppress — then the drain.
        trigger.drive(
            &runner,
            &FakeClock::new([Tick::Elapsed, Tick::Elapsed, Tick::Interrupted]),
            &StopToken::new(),
        );

        assert_eq!(
            runner.runs(),
            1,
            "a rewind onto an instant the make-up covered must not rerun",
        );
    }

    #[test]
    fn a_future_wall_clock_record_is_discarded_and_the_loop_runs_as_if_unbound() {
        // The wall-clock kinds recompute the same civil instant every beat, so a record
        // still in the future tells them nothing: it must be discarded, not waited on.
        // Asserted as **parity against the unbound loop** over one fixture — the same
        // trigger, same schedule, same ticks — rather than a hand-written expectation.
        let journal = Arc::new(RecordingDueJournal::seeded(OWNER, Duration::from_hours(4)));
        let ticks = || [Tick::Elapsed, Tick::Elapsed, Tick::Interrupted];
        let schedule = || DailySchedule::new(vec![780], Weekday::ALL.to_vec(), String::new());
        // 12:59:30 → the 13:00 target is reaching, so the fixture really does run; the
        // post-run read at 13:00:10 has edge-skipped to tomorrow's target.
        let wall = || {
            Box::new(FakeWallClock::new([
                civ(Weekday::Mon, 12, 59, 30),
                civ(Weekday::Mon, 13, 0, 10),
            ]))
        };

        let bound_runner = CountingRunner::new();
        let bound_clock = FakeClock::new(ticks());
        CalendarTrigger::new(Schedule::Daily(schedule()), wall(), base())
            .with_due(tracker(&journal))
            .drive(&bound_runner, &bound_clock, &StopToken::new());

        let plain_runner = CountingRunner::new();
        let plain_clock = FakeClock::new(ticks());
        CalendarTrigger::new(Schedule::Daily(schedule()), wall(), base()).drive(
            &plain_runner,
            &plain_clock,
            &StopToken::new(),
        );

        assert_eq!(
            (bound_runner.runs(), bound_clock.waits()),
            (plain_runner.runs(), plain_clock.waits()),
            "a future record changes neither the runs nor the waits",
        );
        assert_eq!(plain_runner.runs(), 1, "and the fixture is not a no-op");
        assert_eq!(
            writes(&journal),
            vec![
                format!("set:{OWNER}:30s"),
                format!("set:{OWNER}:{}s", 24 * 3600 - 10),
            ],
            "one arm write, then one per run — the post-run re-anchor is tomorrow's",
        );
    }

    #[test]
    fn every_wall_clock_kind_makes_up_the_same_one_run_and_records_the_same_instant() {
        // `daily`/`hourly`/`monthly` are one `CalendarTrigger` over three schedules, so
        // `run_missed` must behave identically for all three. Parity over the one 22:30
        // fixture (read off the shared helper's own output) is what catches a schedule
        // kind that answers the make-up's instant differently.
        let observed: Vec<(&str, usize, Vec<String>, Option<Duration>)> = {
            let mut rows = Vec::new();
            for kind in ["daily", "hourly", "monthly"] {
                let journal = Arc::new(RecordingDueJournal::seeded(OWNER, Duration::ZERO));
                let due = tracker(&journal);
                let trigger = wall_clock_triggers(&ReportHandle::noop(), Some(&due))
                    .into_iter()
                    .find(|(k, _)| *k == kind)
                    .map(|(_, t)| t)
                    .expect("the fixture yields every kind");
                let runner = CountingRunner::new();
                // The make-up's `ZERO` beat, one non-reaching recheck (22:30 is 2h30m
                // out, so it must not run again), then the drain.
                trigger.drive(
                    &runner,
                    &FakeClock::new([Tick::Elapsed, Tick::Elapsed, Tick::Interrupted]),
                    &StopToken::new(),
                );
                rows.push((
                    kind,
                    runner.runs(),
                    writes(&journal),
                    journal.recorded(OWNER),
                ));
            }
            rows
        };

        let (_, runs, written, recorded) = &observed[0];
        for (kind, other_runs, other_written, other_recorded) in &observed[1..] {
            assert_eq!(
                other_runs, runs,
                "{kind} made up a different number of runs"
            );
            assert_eq!(other_written, written, "{kind} wrote a different record");
            assert_eq!(
                other_recorded, recorded,
                "{kind} is next due at a different instant"
            );
        }
        // Then the value they agree on, so parity cannot be satisfied by three no-ops.
        assert_eq!(*runs, 1, "one make-up per kind, whatever the gap");
        assert_eq!(
            *recorded,
            Some(Duration::from_secs(PARITY_REMAINING)),
            "each kind records the same uncapped remaining to 22:30",
        );
    }

    // --- `run_missed`: a target the host slept across ----------------------

    /// The suspend/resume script every slept-across test below drives: the last beat
    /// before the host suspends (Mon 2026-06-22 23:00) and the first one after it wakes
    /// (Tue 2026-06-23 06:00). Seven hours of civil time between two *consecutive* beats
    /// is exactly what a suspend looks like to this loop — the monotonic wait is frozen
    /// while the host sleeps, so the 60s drift recheck wakes only after the resume.
    fn resume_script() -> [CivilTime; 2] {
        [
            civ_on(22, Weekday::Mon, 23, 0, 0),
            civ_on(23, Weekday::Tue, 6, 0, 0),
        ]
    }

    /// The uncapped remaining recorded after the make-up in [`resume_script`]: Tue 06:00
    /// to Wed 02:00, for the kinds whose next instant is the following day.
    const RESUME_REANCHOR: Duration = Duration::from_hours(20);

    /// The remaining a `daily at 02:00` records at arm on the first beat of
    /// [`resume_script`]: Mon 23:00 to Tue 02:00.
    const RESUME_ARM: Duration = Duration::from_hours(3);

    #[test]
    fn a_target_the_host_slept_across_is_made_up_on_the_resume_beat() {
        // A laptop's suspend: `daily at "02:00" run_missed true`, the host suspended
        // at 23:00 and resumed at 06:00, and afkd — daemon, supervisor and this drive loop
        // — alive throughout, so nothing ever re-arms and the durable record is never
        // re-read. The record is seeded in the **future** (3h, pointing at the coming
        // 02:00, as a host that was up at 23:00 really left it), so the arm-side make-up
        // is not what runs here.
        let journal = Arc::new(RecordingDueJournal::seeded(OWNER, RESUME_ARM));
        let sched = DailySchedule::new(vec![120], Weekday::ALL.to_vec(), String::new());
        let wall = Box::new(FakeWallClock::new(resume_script()));
        let trigger =
            CalendarTrigger::new(Schedule::Daily(sched), wall, base()).with_due(tracker(&journal));
        let runner = CountingRunner::new();
        // Beat 1 is the pre-suspend drift recheck; beat 2 is the resume, which takes the
        // make-up on a `ZERO` wait of its own; beat 3 re-anchors and drains.
        let clock = FakeClock::new([Tick::Elapsed, Tick::Elapsed, Tick::Interrupted]);

        trigger.drive(&runner, &clock, &StopToken::new());

        assert_eq!(runner.runs(), 1, "the slept-across 02:00 is made up once");
        assert_eq!(
            clock.waits(),
            vec![
                Duration::from_secs(60),
                Duration::ZERO,
                Duration::from_secs(60)
            ],
            "the make-up is a beat of its own, so a stop can drain it",
        );
        assert_eq!(
            writes(&journal),
            vec![
                format!("set:{OWNER}:{}s", RESUME_ARM.as_secs()),
                format!("set:{OWNER}:{}s", RESUME_REANCHOR.as_secs()),
            ],
            "the arm write, then one re-anchor after the make-up",
        );
        assert_eq!(
            journal.recorded(OWNER),
            Some(RESUME_REANCHOR),
            "re-anchored on Wed 02:00, so a restart later today makes nothing up again",
        );
    }

    #[test]
    fn an_hourly_that_slept_through_many_instants_makes_up_one() {
        // Six instants gone (00:15 through 05:15) and still exactly one make-up: no
        // backlog, no age window — the same "at most one" rule the restart half has.
        let journal = Arc::new(RecordingDueJournal::seeded(OWNER, Duration::from_mins(55)));
        let sched = HourlySchedule::new(vec![15], None, Weekday::ALL.to_vec(), String::new());
        let wall = Box::new(FakeWallClock::new([
            civ_on(22, Weekday::Mon, 23, 20, 0),
            civ_on(23, Weekday::Tue, 6, 0, 0),
        ]));
        let trigger =
            CalendarTrigger::new(Schedule::Hourly(sched), wall, base()).with_due(tracker(&journal));
        let runner = CountingRunner::new();
        let clock = FakeClock::new([Tick::Elapsed, Tick::Elapsed, Tick::Interrupted]);

        trigger.drive(&runner, &clock, &StopToken::new());

        assert_eq!(runner.runs(), 1, "six missed instants, one make-up");
        assert_eq!(
            clock.waits()[1],
            Duration::ZERO,
            "and it is the resume beat's own `ZERO` wait: {:?}",
            clock.waits(),
        );
        assert_eq!(
            journal.recorded(OWNER),
            Some(Duration::from_mins(15)),
            "re-anchored on the coming 06:15, not on a backlog",
        );
    }

    /// The three wall-clock kinds scheduled on the **same** civil instant — Tue
    /// 2026-06-23 at 02:00, the one [`resume_script`] sleeps across — each through its own
    /// kind's vocabulary: `daily` by time-of-day, `hourly` by minute-past-the-hour inside
    /// a one-hour window, `monthly` by day-of-month plus time.
    fn resume_triggers(due: &DueTracker) -> Vec<(&'static str, Box<dyn Trigger>)> {
        let tz = "Asia/Singapore".to_owned();
        let wall = || Box::new(FakeWallClock::new(resume_script()));
        let daily = CalendarTrigger::new(
            Schedule::Daily(DailySchedule::new(
                vec![120],
                Weekday::ALL.to_vec(),
                tz.clone(),
            )),
            wall(),
            base(),
        );
        let hourly = CalendarTrigger::new(
            // `:00` inside `[02:00, 03:00)` names exactly 02:00.
            Schedule::Hourly(HourlySchedule::new(
                vec![0],
                Some((120, 180)),
                Weekday::ALL.to_vec(),
                tz.clone(),
            )),
            wall(),
            base(),
        );
        let monthly = CalendarTrigger::new(
            Schedule::Monthly(MonthlySchedule::new(
                vec![120],
                vec![23],
                false,
                Vec::new(),
                tz,
            )),
            wall(),
            base(),
        );
        vec![
            ("daily", Box::new(daily.with_due(due.clone()))),
            ("hourly", Box::new(hourly.with_due(due.clone()))),
            ("monthly", Box::new(monthly.with_due(due.clone()))),
        ]
    }

    #[test]
    fn every_wall_clock_kind_makes_up_one_run_across_a_resume() {
        // The loop reads `WallBeat::target` off each schedule kind's own search, so a kind
        // whose search answered differently would notice nothing and be silent under the
        // `daily`-only tests above. Parity over one fixture — read off the helper's own
        // output rather than three hand-written expectations — is what reds that.
        let observed: Vec<(&str, usize, Vec<Duration>, usize)> = {
            let mut rows = Vec::new();
            for kind in ["daily", "hourly", "monthly"] {
                let journal = Arc::new(RecordingDueJournal::seeded(OWNER, RESUME_ARM));
                let due = tracker(&journal);
                let trigger = resume_triggers(&due)
                    .into_iter()
                    .find(|(k, _)| *k == kind)
                    .map(|(_, t)| t)
                    .expect("the fixture yields every kind");
                let runner = CountingRunner::new();
                let clock = FakeClock::new([Tick::Elapsed, Tick::Elapsed, Tick::Interrupted]);
                trigger.drive(&runner, &clock, &StopToken::new());
                rows.push((kind, runner.runs(), clock.waits(), writes(&journal).len()));
            }
            rows
        };

        let (_, runs, waits, written) = &observed[0];
        for (kind, other_runs, other_waits, other_written) in &observed[1..] {
            assert_eq!(
                other_runs, runs,
                "{kind} made up a different number of runs"
            );
            assert_eq!(other_waits, waits, "{kind} took a different beat cadence");
            // The recorded *values* legitimately differ — `monthly` re-anchors on July 23
            // — so parity is over the write cadence: one arm write, one re-anchor.
            assert_eq!(other_written, written, "{kind} wrote a different cadence");
        }
        // Then the values they agree on, so parity cannot be satisfied by three no-ops.
        assert_eq!(*runs, 1, "one make-up per kind across the resume");
        assert_eq!(
            *waits,
            vec![
                Duration::from_secs(60),
                Duration::ZERO,
                Duration::from_secs(60)
            ],
            "and each takes it on the resume beat's own `ZERO` wait",
        );
        assert_eq!(*written, 2, "an arm write and one post-make-up re-anchor");
    }

    #[test]
    fn an_ordinary_run_is_not_followed_by_a_phantom_make_up() {
        // The beat *behind* a real run re-reads a civil "now" at or past the instant it
        // just ran, so without the ratchet clause every ordinary run would be trailed
        // by a phantom make-up. `last_run` already holds that instant — drop
        // `last_run < Some(t)` and this reads 2.
        let journal = Arc::new(RecordingDueJournal::new());
        let sched = DailySchedule::new(vec![780], Weekday::ALL.to_vec(), String::new());
        let wall = Box::new(FakeWallClock::new([
            civ_on(22, Weekday::Mon, 12, 59, 30), // reaching → the ordinary run
            civ_on(22, Weekday::Mon, 13, 0, 10),  // the beat behind it, past 13:00
        ]));
        let trigger =
            CalendarTrigger::new(Schedule::Daily(sched), wall, base()).with_due(tracker(&journal));
        let runner = CountingRunner::new();

        trigger.drive(
            &runner,
            &FakeClock::new([
                Tick::Elapsed,
                Tick::Elapsed,
                Tick::Elapsed,
                Tick::Interrupted,
            ]),
            &StopToken::new(),
        );

        assert_eq!(runner.runs(), 1, "one run, and nothing made up behind it");
    }

    #[test]
    fn an_instant_a_run_overran_is_not_made_up() {
        // "Missed while afkd was **awake**" stays uncovered: the 03:15 run is still going
        // when 04:15 comes round, and the beat after it must not make anything up — afkd
        // was executing throughout, which is not the slept-across shape.
        let journal = Arc::new(RecordingDueJournal::new());
        let sched = HourlySchedule::new(vec![15], None, Weekday::ALL.to_vec(), String::new());
        let wall = Box::new(FakeWallClock::new([
            civ_on(22, Weekday::Mon, 3, 14, 30), // reaching → the 03:15 run
            civ_on(22, Weekday::Mon, 4, 30, 0),  // the run overran 04:15
        ]));
        let trigger =
            CalendarTrigger::new(Schedule::Hourly(sched), wall, base()).with_due(tracker(&journal));
        let runner = CountingRunner::new();

        trigger.drive(
            &runner,
            &FakeClock::new([Tick::Elapsed, Tick::Elapsed, Tick::Interrupted]),
            &StopToken::new(),
        );

        assert_eq!(runner.runs(), 1, "the overrun instant is not made up");
    }

    #[test]
    fn an_instant_a_forced_run_overran_is_not_made_up() {
        // The `[t]` half of the same rule, and the one that pins clearing `pending` on a
        // `RunNow` beat: the operator forces a run at 03:00 that overruns 03:15, so the
        // beat at 04:30 finds a target that went by — but afkd was awake and busy for it.
        // Drop `pending = None` from the `RunNow` arm and this reads 2.
        //
        // Three ticks deliberately: with only two, the trailing `Interrupted` would drain
        // the spurious make-up and the test would pass vacuously.
        let journal = Arc::new(RecordingDueJournal::new());
        let sched = HourlySchedule::new(vec![15], None, Weekday::ALL.to_vec(), String::new());
        let wall = Box::new(FakeWallClock::new([
            civ_on(22, Weekday::Mon, 3, 0, 0), // 03:15 is 15m out → a capped drift step
            civ_on(22, Weekday::Mon, 4, 30, 0), // the forced run overran 03:15
        ]));
        let trigger =
            CalendarTrigger::new(Schedule::Hourly(sched), wall, base()).with_due(tracker(&journal));
        trigger.run_now(); // the operator pressed `t` before the loop parks
        let runner = CountingRunner::new();

        trigger.drive(
            &runner,
            &FakeClock::new([Tick::Interrupted, Tick::Elapsed, Tick::Interrupted]),
            &StopToken::new(),
        );

        assert_eq!(
            runner.runs(),
            1,
            "only the forced run — nothing made up after it"
        );
    }

    #[test]
    fn a_backward_wall_clock_jump_makes_nothing_up() {
        // An NTP correction (or a hand-set clock) rewinds civil time past the target the
        // previous beat was waiting for. That is the opposite of a slept-across instant —
        // the instant has not happened yet — so the `t <= now_serial` clause must decline;
        // drop it and the rewound beat makes Tue 02:00 up before it has arrived.
        let journal = Arc::new(RecordingDueJournal::new());
        let sched = DailySchedule::new(vec![120], Weekday::ALL.to_vec(), String::new());
        let wall = Box::new(FakeWallClock::new([
            civ_on(23, Weekday::Tue, 1, 0, 0),  // 02:00 is an hour out
            civ_on(22, Weekday::Mon, 23, 0, 0), // rewound a full day back
        ]));
        let trigger =
            CalendarTrigger::new(Schedule::Daily(sched), wall, base()).with_due(tracker(&journal));
        let runner = CountingRunner::new();

        trigger.drive(
            &runner,
            &FakeClock::new([Tick::Elapsed, Tick::Elapsed, Tick::Interrupted]),
            &StopToken::new(),
        );

        assert_eq!(runner.runs(), 0, "a rewind makes nothing up");
    }

    // --- daily / hourly / monthly parity (one fixture, three triggers) -----

    /// The civil instant every wall-clock parity row reads: Wed 2026-06-24 at 20:00:00,
    /// two and a half hours before a 22:30 target. Far enough that `next_gap` is a
    /// capped drift step (so no native run can be mistaken for the forced one), close
    /// enough that the uncapped countdown is a concrete 9000s.
    const PARITY_NOW: fn() -> CivilTime = || civ(Weekday::Wed, 20, 0, 0);

    /// The uncapped remaining from [`PARITY_NOW`] to the 22:30 target, in seconds.
    const PARITY_REMAINING: u64 = 2 * 3600 + 30 * 60;

    /// The three wall-clock triggers, each scheduled on the **same** civil instant
    /// (22:30 on the fixture's own day) through its own kind's vocabulary: `daily` by
    /// time-of-day, `hourly` by minute-past-the-hour inside a one-hour window, `monthly`
    /// by day-of-month plus time. Each carries `report`, so the observer under test is
    /// attached the way production attaches it.
    fn wall_clock_triggers(
        report: &ReportHandle,
        due: Option<&DueTracker>,
    ) -> Vec<(&'static str, Box<dyn Trigger>)> {
        let tz = "Europe/Lisbon".to_owned();
        let wall = || Box::new(FakeWallClock::new([PARITY_NOW()]));
        let daily = CalendarTrigger::new(
            Schedule::Daily(DailySchedule::new(
                vec![1350],
                Weekday::ALL.to_vec(),
                tz.clone(),
            )),
            wall(),
            base(),
        )
        .with_report(report.clone());
        let hourly = CalendarTrigger::new(
            // `:30` inside `[22:00, 23:00)` names exactly 22:30.
            Schedule::Hourly(HourlySchedule::new(
                vec![30],
                Some((1320, 1380)),
                Weekday::ALL.to_vec(),
                tz.clone(),
            )),
            wall(),
            base(),
        )
        .with_report(report.clone());
        let monthly = CalendarTrigger::new(
            Schedule::Monthly(MonthlySchedule::new(
                vec![1350],
                vec![24],
                false,
                Vec::new(),
                tz,
            )),
            wall(),
            base(),
        )
        .with_report(report.clone());
        match due {
            None => vec![
                ("daily", Box::new(daily)),
                ("hourly", Box::new(hourly)),
                ("monthly", Box::new(monthly)),
            ],
            Some(due) => vec![
                ("daily", Box::new(daily.with_due(due.clone()))),
                ("hourly", Box::new(hourly.with_due(due.clone()))),
                ("monthly", Box::new(monthly.with_due(due.clone()))),
            ],
        }
    }

    #[test]
    fn every_wall_clock_trigger_forces_one_run_and_reports_the_same_countdown() {
        // `daily`/`hourly`/`monthly` are one `CalendarTrigger` behind three schedules, so
        // `run_now()` and `with_report` must behave identically for all three. Asserting
        // that as *parity over one fixture* (rather than three hand-written expectations)
        // is what catches a schedule kind whose countdown the loop reports differently.
        //
        // Per row: a pre-`run_now()` makes the first beat a forced run even though the
        // schedule is 2h30m from reaching, then the second beat drains. So exactly one
        // run, and the countdown reported each loop head is the uncapped remaining —
        // never the capped 60s drift `gap` the wait actually uses.
        //
        // The beats are scripted `Interrupted` rather than `UntilStop` **deliberately**:
        // an `UntilStop` beat relies on the gate having flipped the wake child, so a
        // `run_now()` that reached no gate would leave this parked forever and the break
        // would surface as a hung suite instead of a failing assertion. On an
        // `Interrupted` beat `wait_or_run_now` asks the gate directly, so the same break
        // reds the run count. (The wake-child half is covered for `daily` by
        // `wall_clock_forced_run_runs_even_when_not_reaching`.)
        let observed: Vec<(&str, usize, Vec<Option<Duration>>)> = {
            let mut rows = Vec::new();
            for (kind, _) in wall_clock_triggers(&ReportHandle::noop(), None) {
                let recorder = next_run_recorder();
                let trigger = wall_clock_triggers(&recorder.handle("svc"), None)
                    .into_iter()
                    .find(|(k, _)| *k == kind)
                    .map(|(_, t)| t)
                    .expect("the fixture yields every kind");
                trigger.run_now(); // the operator pressed `t` before the loop parks
                let runner = CountingRunner::new();
                trigger.drive(
                    &runner,
                    &FakeClock::new([Tick::Interrupted, Tick::Interrupted]),
                    &StopToken::new(),
                );
                rows.push((kind, runner.runs(), recorder.next_runs()));
            }
            rows
        };

        // Parity first: the three kinds agree, read off the shared helper's own output.
        let (_, runs, reports) = &observed[0];
        for (kind, other_runs, other_reports) in &observed[1..] {
            assert_eq!(other_runs, runs, "{kind} ran a different number of times");
            assert_eq!(
                other_reports, reports,
                "{kind} reported a different countdown"
            );
        }
        // Then the value they agree on, so parity cannot be satisfied by three no-ops.
        assert_eq!(*runs, 1, "`[t]` forces exactly one run off-schedule");
        assert_eq!(
            *reports,
            vec![
                Some(Duration::from_secs(PARITY_REMAINING)),
                Some(Duration::from_secs(PARITY_REMAINING)),
            ],
            "each beat reports the uncapped remaining, and the forced run does not move it",
        );
    }

    #[test]
    fn every_engine_trigger_drains_without_faulting() {
        // The fault return is *opt-in*: none of the engine's own triggers ever takes it,
        // so a stop drains each of the five kinds to `Drained` exactly as before. The
        // guard is the one that would catch a copy-paste `Faulted` on a shutdown path —
        // which would park a healthy service `Crashed` on every graceful quit.
        let mut kinds: Vec<(String, Box<dyn Trigger>)> = vec![
            (
                "interval".into(),
                Box::new(IntervalTrigger::with_default_interval(base())),
            ),
            ("manual".into(), Box::new(ManualTrigger::new(base()))),
        ];
        kinds.extend(
            wall_clock_triggers(&ReportHandle::noop(), None)
                .into_iter()
                .map(|(kind, trigger)| (kind.to_owned(), trigger)),
        );
        // …and every timed kind again with an **already-overdue** `run_missed` record: the
        // make-up is a pending run like any other, so a stop that arrived first drains
        // it. A run started here would run in the middle of the shutdown that flipped
        // the token, and the graceful drain would then block on it.
        let journal = Arc::new(RecordingDueJournal::seeded(OWNER, Duration::ZERO));
        let due = tracker(&journal);
        kinds.push((
            "interval + overdue run_missed".into(),
            Box::new(IntervalTrigger::with_default_interval(base()).with_due(due.clone())),
        ));
        kinds.extend(
            wall_clock_triggers(&ReportHandle::noop(), Some(&due))
                .into_iter()
                .map(|(kind, trigger)| (format!("{kind} + overdue run_missed"), trigger)),
        );

        for (kind, trigger) in kinds {
            // A stop already flipped: the first beat drains, whatever the schedule says.
            let stop = StopToken::new();
            stop.stop();
            let runner = CountingRunner::new();
            assert_eq!(
                trigger.drive(&runner, &FakeClock::new([Tick::Interrupted]), &stop),
                DriveOutcome::Drained,
                "{kind} must drain, not fault",
            );
            assert_eq!(runner.runs(), 0, "{kind} must not run during a drain");
        }
    }

    /// A `WallClock` forwarding to a shared [`FakeWallClock`] so a test can inspect
    /// the recorded zones after the (boxed, moved-in) trigger has driven.
    struct WallClockProbe(Arc<FakeWallClock>);
    impl WallClock for WallClockProbe {
        fn civil_now(&self, tz: &str) -> CivilTime {
            self.0.civil_now(tz)
        }

        fn first_instant(&self, tz: &str, at: CivilMinute) -> i64 {
            self.0.first_instant(tz, at)
        }
    }
}
