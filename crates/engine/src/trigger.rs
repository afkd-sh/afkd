//! The trigger seam the supervisor drives, plus the [`IntervalTrigger`].
//!
//! A trigger owns *when* a service runs; the supervisor owns lifecycle and
//! shutdown. The seam hands the trigger exactly what both kinds need — a
//! [`StepsRunner`], a [`Clock`], and a [`StopToken`] — and nothing more, so
//! a provider trigger slots in behind it.
//!
//! The runner is passed as `&(dyn StepsRunner + Sync)`: the [`IntervalTrigger`]
//! runs it synchronously on its own thread, but a fan-out trigger fans
//! `run_once` out across background unit threads it joins before returning, which
//! needs the shared reference to be `Send` (hence the runner `Sync`).

use std::time::Duration;

use afkd_config::DurationSpec;

use crate::clock::{Clock, WaitOutcome};
use crate::context::RunContext;
use crate::duejournal::DueTracker;
use crate::report::ReportHandle;
use crate::run::{RunGate, RunSlot};
use crate::schedule::{DailySchedule, HourlySchedule, MonthlySchedule};
use crate::step::StepsRunner;
use crate::sync::StopToken;
use crate::wallclock::WallClock;

/// How a [`Trigger::drive`] loop ended.
///
/// The two are not interchangeable: `Drained` is the ordinary shutdown return the
/// supervisor treats as a clean exit, `Faulted` says the trigger hit a condition it can
/// never recover from and asks the supervisor to park the service `Crashed` — the same
/// terminal edge an `init` fault takes (ADR-0024), reason and all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriveOutcome {
    /// The loop drained on its stop: the ordinary return, nothing to announce.
    Drained,
    /// The loop hit an **unrecoverable** condition and gave up. The `String` is the
    /// operator-facing sentence: it reaches the service sink and the `crashed` alarm
    /// verbatim, so it reads as one, on its own, with no context around it.
    Faulted(String),
}

/// Drives one service's loop until stop is signalled.
pub trait Trigger {
    /// Run this service's loop, running `runner` on the trigger's schedule and
    /// waiting via `clock`, until `stop` is flipped — then return
    /// [`DriveOutcome::Drained`] once drained.
    ///
    /// A trigger that hits a condition it can never recover from returns
    /// [`DriveOutcome::Faulted`] instead, which parks its service `Crashed` with that
    /// reason (see [`DriveOutcome`]). It must **not** simply return `Drained` on such a
    /// condition: that leaves the service looking healthy while it does nothing.
    ///
    /// The supervisor's `run_service_lifecycle` is the only production caller — it owns
    /// service lifecycle — and it is what acts on the outcome; every other call site is a
    /// test driving a trigger directly.
    fn drive(
        &self,
        runner: &(dyn StepsRunner + Sync),
        clock: &dyn Clock,
        stop: &StopToken,
    ) -> DriveOutcome;

    /// Deliver an **operator run signal** (the `[t]` key) to force one immediate run
    /// of this service, whatever its trigger kind. Every concrete trigger overrides
    /// this to forward the run onto its [`RunGate`](crate::run::RunGate), which
    /// wakes the blocked drive loop so it runs once on its next beat — inserted
    /// alongside, never replacing, the native schedule (see [`wait_or_run_now`]). The
    /// default is a harmless no-op for any trigger that opts out. Called by the
    /// supervisor's [`ServiceControl::Run`](crate::control::ServiceControl::Run)
    /// dispatch, which reaches it through the retained `Arc<dyn Trigger>` so it composes
    /// with stop/drain and re-arm without new global state.
    fn run_now(&self) {}
}

/// How a [`wait_or_run_now`] beat ended: the native wait elapsed, an operator run woke
/// it, or a real stop drained the loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunWait {
    /// The native wait ran its full duration (the schedule's own tick / poll interval).
    Elapsed,
    /// An operator pressed `[t]`: force one run this beat, without touching the schedule.
    RunNow,
    /// The loop's stop was flipped: drain, no further run (a pending run is discarded).
    Interrupted,
}

/// [`wait_or_run_now`] without a [`Clock`]: wait `dur` on the stop token's own timed
/// wait, waking early on a real stop **or** a [`RunGate::request`].
///
/// Same seam, same disambiguation, for a waiter that is **not** a drive loop and so
/// has no clock to hand — the forge crate's mid-run unit watch
/// (`afkd_forge::watch`), which runs beside a run rather than scheduling one. It
/// exists here rather than there because [`RunGate::begin_wait`] is engine-private:
/// the gate's wake child must be installed and cleared under the gate's own lock, and
/// duplicating that outside the engine is exactly the drift this module prevents.
pub fn wait_or_poke(gate: &RunGate, dur: Duration, stop: &StopToken) -> RunWait {
    gated_wait(gate, stop, |wake| wake.wait_timeout(dur))
}

/// The shared body of [`wait_or_run_now`] and [`wait_or_poke`]: install the gate's
/// run-scoped child, run `wait` on it, then disambiguate what woke it.
///
/// The two public functions differ only in *how* they wait (a [`Clock`], or the token's
/// own timed wait). Everything after — and it is the subtle half: a stop **drains** a
/// pending run, because a shutdown is not a run, so a pending run cannot leak across
/// a re-arm — lives here once. Two copies of that rule is exactly the drift this module
/// exists to prevent.
fn gated_wait(
    gate: &RunGate,
    stop: &StopToken,
    wait: impl FnOnce(&StopToken) -> WaitOutcome,
) -> RunWait {
    let wake = gate.begin_wait(stop);
    let outcome = wait(&wake);
    gate.end_wait();
    match outcome {
        // The native wait ran to completion: a schedule tick / poll interval elapsed.
        WaitOutcome::Elapsed => RunWait::Elapsed,
        WaitOutcome::Interrupted => {
            if stop.is_stopped() {
                // A real shutdown: drain, discarding any still-pending run.
                gate.take();
                RunWait::Interrupted
            } else if gate.take() {
                // The child was flipped by a `request`, not a stop.
                RunWait::RunNow
            } else {
                // A spurious/real interrupt with no run pending: treat as a drain.
                RunWait::Interrupted
            }
        }
    }
}

/// Wait `dur` on `clock`, waking early on either a real stop **or** an operator run —
/// the shared run-now seam every clock-based drive loop routes its wait through.
///
/// The wait blocks on a **run-scoped child** of `stop` ([`RunGate::begin_wait`]): a
/// [`RunGate::request`] flips that child (waking this wait immediately), and a real
/// stop cascades into it (draining the loop). The two are disambiguated after the fact
/// by reading the parent `stop`. With no run pending this is byte-compatible with the
/// bare `clock.wait(dur, stop)` it replaces — `Elapsed` and `Interrupted` map straight
/// through — so every existing schedule test passes unchanged. A stop **drains** a
/// pending run (a shutdown is not a run), so a pending run cannot leak across a re-arm.
pub fn wait_or_run_now(
    gate: &RunGate,
    clock: &dyn Clock,
    dur: Duration,
    stop: &StopToken,
) -> RunWait {
    gated_wait(gate, stop, |wake| clock.wait(dur, wake))
}

/// Runs a service on a fixed interval: *interruptible wait → run once → wait*.
///
/// The interval is the **gap between** runs, not a run rate: the next wait
/// only begins after the current run finishes, so runs are strictly serialized
/// and never overlap. A stop during the wait ends the loop with no further run.
///
/// A forced run is a run: an operator `[t]` forced run *inserts* a run — no scheduled
/// run is dropped — and then starts a **fresh** period, re-sampled and measured from that
/// run, exactly as a native elapse does. The loop is **deadline-based** because the
/// absolute anchor is what the reported countdown and the next wait are both derived
/// from, in one re-read of the clock per beat.
///
/// With a [`DueTracker`] bound (`catch_up`), the deadline **survives a restart**: the
/// arm restores the recorded remaining wait instead of a fresh full period, so an
/// `every 24h` service on a daemon that restarts more often still reaches its run, and
/// a period that fell due while afkd was down runs once, immediately, on the first beat.
pub struct IntervalTrigger {
    /// The interval between runs, re-sampled each cycle so a `2m..3m` range jitters
    /// (a plain `Fixed` samples to the same value every time — the old behaviour).
    every: DurationSpec,
    base: RunContext,
    /// The operator run-now gate (`[t]`): a `request` wakes the wait to run now and
    /// start a fresh period.
    gate: RunGate,
    /// The observer the drive loop reports the next-run countdown to each beat
    /// (ADR-0070). Defaults to the no-op handle, so a bare trigger reports nothing.
    report: ReportHandle,
    /// The durable next-due record (`catch_up`), bound by the factory when the service
    /// asked for it and a journal is installed. `None` — the default — is today's
    /// behaviour byte for byte: nothing read, nothing written.
    due: Option<DueTracker>,
}

impl IntervalTrigger {
    /// The interval [`Self::with_default_interval`] uses.
    pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(1);

    /// An interval trigger running every `every`, building each run from `base`. A
    /// range spec re-samples the gap each cycle (jitter); a `Fixed` is the old
    /// fixed cadence.
    pub fn new(every: DurationSpec, base: RunContext) -> Self {
        Self {
            every,
            base,
            gate: RunGate::new(),
            report: ReportHandle::noop(),
            due: None,
        }
    }

    /// Attach the observer the drive loop reports its next-run countdown to (ADR-0070),
    /// mirroring the vendor triggers' `with_report`. Left at the no-op handle otherwise.
    pub fn with_report(mut self, report: ReportHandle) -> Self {
        self.report = report;
        self
    }

    /// Attach the durable next-due record (`catch_up`), so the countdown survives a
    /// restart and one period missed while afkd was down is made up. Unbound (the
    /// default) the drive loop neither reads nor writes it.
    pub fn with_due(mut self, due: DueTracker) -> Self {
        self.due = Some(due);
        self
    }

    /// An interval trigger using [`Self::DEFAULT_INTERVAL`].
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
        // Anchor the next run on an absolute deadline: every run — native or forced —
        // re-anchors it from the moment the run returned (the "gap between runs"
        // contract), and the loop head re-reads `now()` so the reported countdown and the
        // wait come from one instant. Each anchor re-samples `every`, so a `2m..3m` range
        // draws a fresh gap per cycle (jitter).
        let mut wait = crate::jitter::sample(&self.every);
        if let Some(due) = &self.due {
            // `catch_up`: restore the recorded remaining instead of starting the period
            // over, **clamped to the freshly sampled `every`** — so a backward clock jump,
            // an `every` shortened across a reload, or a hand-edited file can never push a
            // run further out than the configured period. A restored `ZERO` (the instant
            // passed while afkd was down) rides the ordinary beat below and runs at once.
            if let Some(remaining) = due.due_in() {
                wait = wait.min(remaining);
            }
            due.set_due_in(wait);
        }
        let mut deadline = clock.now() + wait;
        loop {
            let gap = deadline.saturating_duration_since(clock.now());
            // Report the pending deadline as the next-run countdown (ADR-0070). Every
            // run re-anchors `deadline`, so the beat after a forced run reports a
            // **fresh** in-range draw — an operator watching `Next` sees it jump.
            self.report.next_run(Some(gap));
            match wait_or_run_now(&self.gate, clock, gap, stop) {
                // Stop arrived during the wait: end the loop, no further run.
                RunWait::Interrupted => return DriveOutcome::Drained,
                // The gap elapsed, or the operator pressed `[t]`: run exactly once, then
                // re-anchor the deadline. The call is synchronous, so the next wait cannot
                // overlap this run — and `now()` is read *after* it returns, so the fresh
                // period is measured from the end of the run either way.
                //
                // Stamp this loop's `stop` onto the per-run context (ADR-0009 §8) so the
                // interpreter can observe a graceful-shutdown flip — the same token this
                // trigger already waits on.
                RunWait::Elapsed | RunWait::RunNow => {
                    let _ = runner.run_once(&self.base.clone().with_stop(stop.clone()));
                    let next = crate::jitter::sample(&self.every);
                    // Re-anchor the durable record on every run — ordinary, made-up, and
                    // faulted alike (the run's outcome is not consulted here) — so a
                    // service that runs normally never accumulates a phantom backlog.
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

/// Runs a service on a wall-clock schedule: *compute the gap to the next civil
/// instant → interruptible (capped) wait → run once → recompute*.
///
/// The schedule arithmetic ([`DailySchedule`]) is pure and lives in
/// [`crate::schedule`]; this struct owns the [`WallClock`] seam that answers "what
/// civil time is it" and reuses the monotonic [`Clock`] for the wait, so
/// stop-responsiveness and `FakeClock` determinism carry over from the interval
/// trigger unchanged (ADR-0016 §5). Running is edge-triggered with no catch-up: a
/// target that passed unrun is skipped, not replayed — unless a [`DueTracker`] is bound
/// (`catch_up`), in which case one such instant is made up once, at the next arm if afkd
/// was down or on the first beat after the host wakes if it was suspended.
pub struct DailyTrigger {
    schedule: DailySchedule,
    wall: Box<dyn WallClock + Send + Sync>,
    base: RunContext,
    /// The operator run-now gate (`[t]`): a `request` forces one run without
    /// touching the civil schedule (see [`drive_wall_clock`]).
    gate: RunGate,
    /// The observer the drive loop reports the uncapped next-run countdown to each beat
    /// (ADR-0070). Defaults to the no-op handle.
    report: ReportHandle,
    /// The durable next-due record (`catch_up`), read at arm as the "did we miss one
    /// while afkd was down?" answer — the drive loop separately notices a target the host
    /// slept across, without re-reading it. `None` — the default — is today's behaviour
    /// byte for byte.
    due: Option<DueTracker>,
}

impl DailyTrigger {
    /// A daily trigger running on `schedule`, reading civil time through `wall` and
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
            gate: RunGate::new(),
            report: ReportHandle::noop(),
            due: None,
        }
    }

    /// Attach the observer the drive loop reports its next-run countdown to (ADR-0070).
    pub fn with_report(mut self, report: ReportHandle) -> Self {
        self.report = report;
        self
    }

    /// Attach the durable next-due record (`catch_up`), so an instant that passed while
    /// afkd was not running — or not awake — is made up once: at the next arm if afkd was
    /// down, or on the first beat after the host wakes if it was suspended. Unbound (the
    /// default) the drive loop neither reads nor writes it.
    pub fn with_due(mut self, due: DueTracker) -> Self {
        self.due = Some(due);
        self
    }
}

impl Trigger for DailyTrigger {
    fn drive(
        &self,
        runner: &(dyn StepsRunner + Sync),
        clock: &dyn Clock,
        stop: &StopToken,
    ) -> DriveOutcome {
        drive_wall_clock(
            runner,
            clock,
            stop,
            &self.base,
            &self.gate,
            &self.report,
            self.due.as_ref(),
            || {
                let now = self.wall.civil_now(self.schedule.tz());
                let next = self.schedule.next_gap(&now);
                let until = self.schedule.next_in(&now);
                WallBeat {
                    run_instant: crate::schedule::run_instant(&now, &next),
                    now_serial: crate::schedule::instant_serial(&now),
                    target: until.map(|u| crate::schedule::target_instant(&now, u)),
                    until,
                    next,
                }
            },
        );
        DriveOutcome::Drained
    }

    fn run_now(&self) {
        self.gate.request();
    }
}

/// Runs a service at minute(s) past each hour, optionally within an active window
/// (ADR-0016 §3). Same shape as [`DailyTrigger`]: pure [`HourlySchedule`] arithmetic,
/// an owned [`WallClock`], a wait on the monotonic [`Clock`], edge-triggered.
pub struct HourlyTrigger {
    schedule: HourlySchedule,
    wall: Box<dyn WallClock + Send + Sync>,
    base: RunContext,
    /// The operator run-now gate (`[t]`): forces one run off-schedule.
    gate: RunGate,
    /// The observer the drive loop reports the uncapped next-run countdown to each beat
    /// (ADR-0070). Defaults to the no-op handle.
    report: ReportHandle,
    /// The durable next-due record (`catch_up`), read at arm as the "did we miss one
    /// while afkd was down?" answer — the drive loop separately notices a target the host
    /// slept across, without re-reading it. `None` — the default — is today's behaviour
    /// byte for byte.
    due: Option<DueTracker>,
}

impl HourlyTrigger {
    /// An hourly trigger running on `schedule`, reading civil time through `wall` and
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
            gate: RunGate::new(),
            report: ReportHandle::noop(),
            due: None,
        }
    }

    /// Attach the observer the drive loop reports its next-run countdown to (ADR-0070).
    pub fn with_report(mut self, report: ReportHandle) -> Self {
        self.report = report;
        self
    }

    /// Attach the durable next-due record (`catch_up`), so an instant that passed while
    /// afkd was not running — or not awake — is made up once: at the next arm if afkd was
    /// down, or on the first beat after the host wakes if it was suspended. Unbound (the
    /// default) the drive loop neither reads nor writes it.
    pub fn with_due(mut self, due: DueTracker) -> Self {
        self.due = Some(due);
        self
    }
}

impl Trigger for HourlyTrigger {
    fn drive(
        &self,
        runner: &(dyn StepsRunner + Sync),
        clock: &dyn Clock,
        stop: &StopToken,
    ) -> DriveOutcome {
        drive_wall_clock(
            runner,
            clock,
            stop,
            &self.base,
            &self.gate,
            &self.report,
            self.due.as_ref(),
            || {
                let now = self.wall.civil_now(self.schedule.tz());
                let next = self.schedule.next_gap(&now);
                let until = self.schedule.next_in(&now);
                WallBeat {
                    run_instant: crate::schedule::run_instant(&now, &next),
                    now_serial: crate::schedule::instant_serial(&now),
                    target: until.map(|u| crate::schedule::target_instant(&now, u)),
                    until,
                    next,
                }
            },
        );
        DriveOutcome::Drained
    }

    fn run_now(&self) {
        self.gate.request();
    }
}

/// Runs a service on given day(s)-of-month at given time(s) (ADR-0048). Same shape as
/// [`DailyTrigger`]: pure [`MonthlySchedule`] arithmetic (calendar-accurate month
/// walking), an owned [`WallClock`], a wait on the monotonic [`Clock`], edge-triggered.
/// Serial running, DST lean, and the long-gap drift cap are all inherited unchanged from
/// the shared [`drive_wall_clock`] loop.
pub struct MonthlyTrigger {
    schedule: MonthlySchedule,
    wall: Box<dyn WallClock + Send + Sync>,
    base: RunContext,
    /// The operator run-now gate (`[t]`): forces one run off-schedule.
    gate: RunGate,
    /// The observer the drive loop reports the uncapped next-run countdown to each beat
    /// (ADR-0070). Defaults to the no-op handle.
    report: ReportHandle,
    /// The durable next-due record (`catch_up`), read at arm as the "did we miss one
    /// while afkd was down?" answer — the drive loop separately notices a target the host
    /// slept across, without re-reading it. `None` — the default — is today's behaviour
    /// byte for byte.
    due: Option<DueTracker>,
}

impl MonthlyTrigger {
    /// A monthly trigger running on `schedule`, reading civil time through `wall` and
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
            gate: RunGate::new(),
            report: ReportHandle::noop(),
            due: None,
        }
    }

    /// Attach the observer the drive loop reports its next-run countdown to (ADR-0070).
    pub fn with_report(mut self, report: ReportHandle) -> Self {
        self.report = report;
        self
    }

    /// Attach the durable next-due record (`catch_up`), so an instant that passed while
    /// afkd was not running — or not awake — is made up once: at the next arm if afkd was
    /// down, or on the first beat after the host wakes if it was suspended. Unbound (the
    /// default) the drive loop neither reads nor writes it.
    pub fn with_due(mut self, due: DueTracker) -> Self {
        self.due = Some(due);
        self
    }
}

impl Trigger for MonthlyTrigger {
    fn drive(
        &self,
        runner: &(dyn StepsRunner + Sync),
        clock: &dyn Clock,
        stop: &StopToken,
    ) -> DriveOutcome {
        drive_wall_clock(
            runner,
            clock,
            stop,
            &self.base,
            &self.gate,
            &self.report,
            self.due.as_ref(),
            || {
                let now = self.wall.civil_now(self.schedule.tz());
                let next = self.schedule.next_gap(&now);
                let until = self.schedule.next_in(&now);
                WallBeat {
                    run_instant: crate::schedule::run_instant(&now, &next),
                    now_serial: crate::schedule::instant_serial(&now),
                    target: until.map(|u| crate::schedule::target_instant(&now, u)),
                    until,
                    next,
                }
            },
        );
        DriveOutcome::Drained
    }

    fn run_now(&self) {
        self.gate.request();
    }
}

/// One beat's answer from a wall-clock trigger's schedule: everything
/// [`drive_wall_clock`] needs from one `civil_now` read, so the three kinds compute it
/// identically and the loop stays schedule-blind.
///
/// A named struct rather than a tuple because the three serials are the same type and are
/// read at different seams — confusing [`Self::run_instant`] (the ratchet's key) with
/// [`Self::now_serial`] (the make-up's seed) or [`Self::target`] (the slept-across probe)
/// would be silent and wrong.
pub(crate) struct WallBeat {
    /// The (drift-capped) wait to the next clock read, and whether it reaches a target.
    pub next: crate::schedule::NextRun,
    /// The absolute minute-serial a **reaching** wait would land on — the ratchet's key.
    /// Meaningful only when `next.reached`.
    pub run_instant: i64,
    /// The absolute minute-serial of *now* — what a `catch_up` make-up run seeds the
    /// ratchet with, since the run happens now rather than on a scheduled instant.
    pub now_serial: i64,
    /// The absolute minute-serial of the **uncapped** target — the instant this beat is
    /// waiting for, whether or not the (capped) wait reaches it. `None` on a degenerate
    /// schedule. Unlike [`Self::run_instant`] this is meaningful on **every** beat,
    /// which is what lets the loop notice a target the host slept across.
    pub target: Option<i64>,
    /// The **uncapped** remaining to the true run instant (`None` when no slot is
    /// reachable): the dashboard countdown, and the value the durable record stores.
    pub until: Option<Duration>,
}

/// The shared wall-clock drive loop [`DailyTrigger`], [`HourlyTrigger`], and
/// [`MonthlyTrigger`] use.
///
/// Each iteration asks `next_gap` for the (already drift-capped, ADR-0016 §9) gap to
/// the next run instant, waits it on the monotonic `clock`, and — only when the
/// gap **fully elapsed** — runs the runner once, then recomputes. A capped wait that
/// elapses without reaching the true target (`gap < real gap`) recomputes the
/// remaining gap on the next iteration without running, absorbing long-gap drift; an
/// elapsed wait that *did* reach a target (`gap == real sub-cap gap`) runs.
///
/// Running is serial by construction (the run is synchronous, so the next wait cannot
/// overlap it) and edge-triggered: the post-run recompute reads a fresh `civil_now`,
/// so any target that passed *during* the run is simply not scheduled again — no
/// catch-up. The single-slot [`RunSlot`] is the shared coalescing vocabulary
/// (ADR-0016 §4); here, with a synchronous loop, at most one run is ever pending.
///
/// `next_run` returns one [`WallBeat`]: the [`NextRun`], the absolute minute-serial
/// the reaching wait would land on ([`crate::schedule::run_instant`]), the serial of
/// *now*, **and** the uncapped remaining to the true run instant
/// ([`crate::schedule::DailySchedule::next_in`], `None` when no slot is reachable). The
/// loop reports that uncapped remaining to `report` each beat as
/// the dashboard's next-run countdown (ADR-0070) — decoupled from the capped `gap` the
/// wait uses, so the drift-recheck cadence is untouched. A loop-local monotonic
/// ratchet over that serial makes the edge-skip robust to a **backward** wall-clock
/// jump (NTP correction / manual clock set): the loop refuses to run an instant not
/// strictly greater than the last it ran, so a rewind that re-selects an already-
/// run instant is suppressed rather than double-run (the exactly-once audit,
/// `docs/archive/timed-trigger-fire-once-audit.md`). The ratchet is loop-local, so a
/// re-arm (`Stop`/`Start`, reload) starts a fresh `drive` with `last_run == None` —
/// cross-restart de-dup stays on the `next_gap` edge-skip, never a persisted retroactive run.
///
/// **`catch_up` (`due`)** is the one exception to "no catch-up", and it has two halves,
/// both taking the same single `ZERO`-wait make-up so a stop drains one like any other
/// pending run.
///
/// The **record** answers *did we miss one while afkd was down?*: a restored
/// [`Duration::ZERO`] runs **once** on a `ZERO`-wait beat before the first ordinary one,
/// whatever the gap, seeding the ratchet from the make-up's own instant so the make-up and
/// the edge-skip cannot double-run; a restored future value is discarded, since the
/// schedule recomputes the same instant exactly. The record is written at arm and after
/// each run with the **uncapped** [`WallBeat::until`], never the [`MAX_WAIT`]-capped
/// [`NextRun::gap`] — which would record a minute and make every restart look overdue —
/// so writes are one per arm plus one per run, never one per drift-recheck beat.
///
/// The loop-local `pending` target ([`WallBeat::target`]) answers *did we miss one while
/// afkd was suspended?* — a host asleep across the instant with the daemon, its supervisor
/// and this very loop all surviving the suspend, so no arm ever happens and the record is
/// never re-read. Each beat asks, before it waits, whether the civil clock is at or past
/// the target the previous beat was waiting for while the ratchet says no beat ran it;
/// only a host that stopped executing across that instant can produce that state, since an
/// awake afkd either runs the instant or is busy in a run whose own instant is already in
/// `last_run`. An instant missed while afkd **was** awake (a queue wait spanning it, a
/// scheduled or `[t]`-forced run overrunning it) is therefore still not made up.
///
/// An operator `[t]` forced run (`gate`) rides the same wait via [`wait_or_run_now`]: a
/// `RunNow` beat runs once **without** touching `last_run` or the ratchet, so the civil
/// schedule is untouched — the next iteration recomputes `next_run` fresh and the day's
/// real target still runs on its instant.
///
/// [`MAX_WAIT`]: crate::schedule::MAX_WAIT
// One pass-through per collaborator a beat needs; bundling them into a context struct
// would churn all three kinds' `drive` impls for no behavioural gain.
#[allow(clippy::too_many_arguments)]
fn drive_wall_clock(
    runner: &(dyn StepsRunner + Sync),
    clock: &dyn Clock,
    stop: &StopToken,
    base: &RunContext,
    gate: &RunGate,
    report: &ReportHandle,
    due: Option<&DueTracker>,
    next_run: impl Fn() -> WallBeat,
) {
    // A single pending slot (ADR-0016 §4): in this synchronous loop a run is taken
    // immediately, so the slot never holds more than one. No-overlap here comes from
    // the loop being synchronous (the run is a blocking call, so the next wait cannot
    // start until it returns), not from the slot itself; the slot is just the shared
    // coalescing state shape, the same one `watch` (Slice B) uses in its own
    // synchronous loop.
    let mut slot = RunSlot::new();
    // The monotonic last-run ratchet: the absolute minute-serial of the most recent
    // instant this loop ran. `None` until the first run (and after every re-arm, since
    // this is loop-local).
    let mut last_run: Option<i64> = None;
    // `catch_up`: an instant fell due while afkd was down. Make it up **once**, before the
    // first ordinary wait, and seed the ratchet with the serial of *now* — the make-up's
    // own instant. Seeding with the next target instead would suppress the very next real
    // run; seeding with now suppresses only a rewind onto an instant the make-up covered
    // (`next_gap` only ever returns strictly-future minutes).
    //
    // The make-up takes a `ZERO` wait through the loop's own [`wait_or_run_now`] rather than
    // running beside it, so it is under the same stop discipline as every other run: a
    // shutdown that flipped this service's token between `arm_all` spawning the thread and
    // its first beat drains the make-up instead of starting a full run *during* the drain.
    // (`IntervalTrigger`'s restored `ZERO` gets that for free — it is an ordinary beat.)
    if due.is_some_and(|due| due.due_in() == Some(Duration::ZERO)) {
        match wait_or_run_now(gate, clock, Duration::ZERO, stop) {
            RunWait::Interrupted => return,
            // `Elapsed` is the immediate wake this beat exists for; `RunNow` is a `[t]`
            // that raced the arm, coalesced into the same one run.
            RunWait::Elapsed | RunWait::RunNow => {
                last_run = Some(next_run().now_serial);
                let _ = runner.run_once(&base.clone().with_stop(stop.clone()));
            }
        }
    }
    // Take the arm write on the first beat, where the uncapped remaining is computed; each
    // run below re-arms it. Never on a non-reaching drift recheck.
    let mut record_next = due.is_some();
    // `catch_up`, live: the minute-serial of the target the *previous* beat was waiting
    // for. `WallBeat::run_instant` is meaningful only on a reaching beat, so once a
    // target is more than one drift recheck away nothing else in the loop could later say
    // "that instant went by unrun".
    let mut pending: Option<i64> = None;
    loop {
        let WallBeat {
            next,
            run_instant,
            now_serial,
            target,
            until,
        } = next_run();
        // Report the uncapped remaining as the dashboard countdown (ADR-0070) — the true
        // target, not the capped drift-recheck `gap` the wait below uses.
        report.next_run(until);
        if record_next {
            // A degenerate schedule (no reachable slot) has no next due instant to record,
            // so the existing record is left as it is rather than fabricated.
            if let (Some(due), Some(until)) = (due, until) {
                due.set_due_in(until);
                record_next = false;
            }
        }
        // The civil clock is now at or past the instant the previous beat was waiting for,
        // and no beat ever ran it — the host slept across it while afkd itself stayed up
        // (the durable record answers only the *afkd was down* half). Make it up once, on
        // the same `ZERO`-wait discipline as the arm above.
        //
        // `due.is_some()` short-circuits first, so with `catch_up` off the documented
        // edge-skip is kept exactly. `last_run < Some(t)` lets the existing monotonic
        // ratchet do double duty: it is what stops a long run that overran its own instant
        // from being made up (the run already put that instant in `last_run`), and what
        // stops a backward clock jump from making anything up. Seeding `last_run` with
        // *now* rather than the missed target mirrors the arm-side make-up — seeding with
        // the target would leave a rewind window open.
        if due.is_some() && pending.is_some_and(|t| t <= now_serial && last_run < Some(t)) {
            match wait_or_run_now(gate, clock, Duration::ZERO, stop) {
                RunWait::Interrupted => return,
                // `Elapsed` is the immediate wake this beat exists for; `RunNow` is a `[t]`
                // racing the resume, coalesced into the same one run.
                RunWait::Elapsed | RunWait::RunNow => {
                    last_run = Some(now_serial);
                    let _ = runner.run_once(&base.clone().with_stop(stop.clone()));
                    // Re-anchor the journal on the next beat's fresh target, so the now
                    // stale record cannot produce a second make-up at a later restart.
                    record_next = due.is_some();
                    pending = None;
                    continue;
                }
            }
        }
        pending = target;
        match wait_or_run_now(gate, clock, next.gap, stop) {
            // Stop arrived during the wait: end the loop, no further run.
            RunWait::Interrupted => return,
            // The operator pressed `[t]`: force one run without disturbing the civil
            // schedule — `last_run`/the ratchet stay put, so the day's real target
            // still runs on its instant on a later iteration.
            RunWait::RunNow => {
                let _ = runner.run_once(&base.clone().with_stop(stop.clone()));
                // We were awake and busy, so whatever instant this run overran is "missed
                // while afkd was awake" — not made up. (The `Elapsed` run below needs no
                // such line: its own instant is already in `last_run`.)
                pending = None;
            }
            RunWait::Elapsed => {
                // The wait fully elapsed. Run only when it actually **reached** a
                // target (`reached`) AND that instant is strictly newer than the last
                // ran. `reached` gates a capped drift-recheck step (`!reached`), which
                // just recomputes the remaining gap on the next iteration — absorbing
                // long-gap clock drift (ADR-0016 §9); the ratchet gates a wall-clock
                // rewind onto an already-run instant. The post-run recompute reads a
                // fresh `civil_now`, so an instant that passed during the run is not
                // scheduled again (edge-triggered, no catch-up, §5).
                if next.reached && last_run < Some(run_instant) {
                    slot.mark();
                    last_run = Some(run_instant);
                }
                if slot.take() {
                    let _ = runner.run_once(&base.clone().with_stop(stop.clone()));
                    // Re-anchor the durable record on the next beat's uncapped remaining,
                    // whatever the run's outcome (a faulted run still counts as "it ran").
                    record_next = due.is_some();
                }
            }
        }
    }
}

/// How one [`drive_poll_loop`] beat ended — the closure's answer to "what next?".
///
/// A closure cannot `break` the loop that calls it, and flipping `stop` would wrongly
/// mean "graceful drain", so [`PollBeat::Faulted`] is how a beat asks its loop to end
/// unrecoverably; it becomes the loop's [`DriveOutcome::Faulted`] verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PollBeat {
    /// The beat **did work**: it claimed a unit and ran it to a *non-failing* finish.
    Worked,
    /// The beat found nothing to do (or gave up on this beat): take the interval.
    Idle,
    /// The beat hit an **unrecoverable** condition: end the loop and fail the service
    /// with this operator-facing sentence.
    Faulted(String),
}

/// The shared claim-and-run poll loop every provider trigger drives.
///
/// Each beat waits the (jittered) `interval` on `clock` through the shared
/// [`wait_or_run_now`] seam — so an operator `[t]` forced run and a real stop are both
/// honoured — then runs `tick`, the per-trigger poll/claim/run closure. `tick` returns
/// how the beat ended ([`PollBeat`]): whether it **did work** — claimed a unit and ran
/// it to a *non-failing* finish — was idle, or hit something unrecoverable.
///
/// A working beat re-polls **immediately** ([`Duration::ZERO`]) instead of sleeping the
/// interval, so draining a backlog of N units no longer costs N × interval in dead time
/// *between* them — work found means work is probably still queued. An empty poll or a
/// failed unit falls back to a fresh jittered interval, so an exhausted board and the
/// immediately-re-claimable failure case (the vendor-API hot-loop vector) both stay
/// paced by `interval`. The re-poll is gated on a beat that *ran a unit* — an agent
/// invocation, minutes of real work — so re-polls are naturally spaced and never spin.
///
/// The **first** beat is zero for the same reason: the interval is the gap *between*
/// checks, never a delay before the first one. A poller therefore checks as soon as it is
/// armed — i.e. as soon as its `init` returns — so a pool copy minted because nothing was
/// idle starts claiming within its `init` time rather than within its poll interval, and a
/// reload-added or hand-started poller gets the same. Only an *empty* first check falls
/// back to a fresh jittered interval, so an exhausted board is still paced by `interval`.
///
/// Routing the zero re-poll back through [`wait_or_run_now`] (rather than a bare `continue`
/// that skips the wait) keeps the single wait/stop/run seam every beat passes through,
/// so an immediate re-poll can never outrun a pending shutdown: a `clock.wait(ZERO)`
/// returns `Interrupted` at once when a stop is pending, else elapses immediately, and a
/// pending run still surfaces as `RunNow`. Running is serial by construction (the run in
/// `tick` is synchronous, so the next wait cannot overlap it). A `RunNow` beat runs `tick`
/// like any other — a forced run that did work re-polls too, consistent with `[t]`
/// meaning "poll now".
///
/// A [`PollBeat::Faulted`] beat ends the loop with that reason as
/// [`DriveOutcome::Faulted`], which parks the service `Crashed`: no further poll, and no
/// pretence that the trigger is still working. Every other exit is
/// [`DriveOutcome::Drained`].
pub fn drive_poll_loop(
    gate: &RunGate,
    clock: &dyn Clock,
    stop: &StopToken,
    interval: &DurationSpec,
    report: &ReportHandle,
    mut tick: impl FnMut() -> PollBeat,
) -> DriveOutcome {
    // A poller checks the moment it arms: the wait is the gap *between* checks, never a
    // delay before the first one. An idle beat re-samples (unchanged jitter); a working
    // beat collapses to zero.
    let mut next = Duration::ZERO;
    loop {
        // Report the next **check** as the dashboard countdown (ADR-0070 §1 pollers): a
        // jittered interval, or the `ZERO` immediate re-poll after a working beat. It is
        // a poll, not a promised run — but the client reports it as the bare `Next`
        // countdown (the poll/run distinction leans on the `Trigger` cell, not a sigil).
        report.next_run(Some(next));
        match wait_or_run_now(gate, clock, next, stop) {
            // Stop arrived during the wait: end the loop, no further poll.
            RunWait::Interrupted => return DriveOutcome::Drained,
            // A native poll tick or an operator `[t]` forced run both poll now.
            RunWait::Elapsed | RunWait::RunNow => {
                // The wait's deadline is consumed: clear the dashboard countdown while the
                // poll/claim runs (seconds-to-tens for a vendor trigger). An Idle badge with
                // a dead countdown is a lie (ADR-0070 §5); the loop head re-arms fresh.
                report.next_run(None);
                next = match tick() {
                    PollBeat::Worked => Duration::ZERO,
                    PollBeat::Idle => crate::jitter::sample(interval),
                    // Unrecoverable: end the loop here, carrying the reason out to the
                    // supervisor, which parks the service `Crashed`.
                    PollBeat::Faulted(reason) => return DriveOutcome::Faulted(reason),
                };
            }
        }
    }
}

/// Runs a service **only on operator demand** (the `manual` kind, ADR-0028): a service
/// with **no native trigger source** — no schedule, no clock, no poll. It performs
/// **zero** automatic runs; its sole run path is the `[t]` key routed in as a
/// [`ServiceControl::Run`](crate::control::ServiceControl::Run).
///
/// It rides the same [`RunGate`] as every other trigger, so a `manual` service is just
/// "the trigger whose native wait never elapses": the drive loop parks on the gate over a
/// long [`IDLE_CAP`](ManualTrigger::IDLE_CAP) window (a run or a stop wakes it at once, the
/// cap only bounds a spurious re-arm), runs once per run, and never overlaps by
/// construction (the run is synchronous, so the next park cannot start until it returns).
pub struct ManualTrigger {
    base: RunContext,
    /// The operator run-now gate (`[t]`): the trigger's **only** run path.
    gate: RunGate,
}

impl ManualTrigger {
    /// The idle cap the drive loop parks over between runs. A run (or a stop) wakes it
    /// immediately via the gate's child token, so this only bounds a spurious re-arm — it
    /// is not a schedule (a `manual` service never runs on the clock).
    pub(crate) const IDLE_CAP: Duration = Duration::from_secs(3600);

    /// A `manual` trigger building each run from `base`, running only on the operator's `[t]`.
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
        // Park on the gate over the idle cap: a run executes once, a stop drains, an elapsed
        // cap simply re-arms (a `manual` service never runs on the clock).
        loop {
            match wait_or_run_now(&self.gate, clock, Self::IDLE_CAP, stop) {
                // Stop arrived: end the loop, no further run.
                RunWait::Interrupted => return DriveOutcome::Drained,
                // An operator forced a run: run exactly once, stamping this loop's stop so the
                // run observes a graceful-shutdown flip (ADR-0009 §8), then park again.
                RunWait::RunNow => {
                    let _ = runner.run_once(&self.base.clone().with_stop(stop.clone()));
                }
                // The idle cap elapsed with no run: re-arm and park again.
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
    use crate::schedule::{all_days, MonthlySchedule};
    use crate::signal::Signal;
    use crate::sync::StopToken;
    use crate::testutil::{
        CountingRunner, FakeClock, FakeWallClock, RecordingDueJournal, RecordingReporter,
        ScriptRunner, Tick,
    };
    use crate::wallclock::{CivilTime, Weekday};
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
    fn interval_run_carries_no_claim() {
        // A keyless trigger claims no unit, so its run context carries `claim: None`
        // by construction (ADR-0067): the drive path clones the base and stamps only the
        // stop — it never injects a claim. Belt-and-braces the "None by construction"
        // claim the seven claim-bearing triggers are the sole writers of.
        let trigger = IntervalTrigger::with_default_interval(base());
        let runner = ScriptRunner::proceeding();
        let clock = FakeClock::new([Tick::Elapsed, Tick::Interrupted]);
        trigger.drive(&runner, &clock, &StopToken::new());
        let claims: Vec<Option<String>> = runner.seen().iter().map(|c| c.claim.clone()).collect();
        assert_eq!(claims.as_slice(), &[None]);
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

    #[test]
    fn a_range_every_resamples_the_gap_each_cycle() {
        // A `2m..3m` interval re-samples the gap per cycle, so successive waits land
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

    #[test]
    fn a_fixed_every_waits_the_same_gap_every_cycle() {
        // A plain `3m` behaves exactly as before: every recorded wait is 3m.
        let trigger = IntervalTrigger::new(DurationSpec::Fixed(Duration::from_secs(180)), base());
        let runner = CountingRunner::new();
        let clock = FakeClock::new([Tick::Elapsed, Tick::Elapsed, Tick::Interrupted]);
        let stop = StopToken::new();

        trigger.drive(&runner, &clock, &stop);

        for w in clock.waits() {
            assert_eq!(w, Duration::from_secs(180));
        }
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
        }
    }

    #[test]
    fn daily_runs_once_when_a_target_is_reached_then_stops() {
        // 13:00 (=780). civil_now says 12:59:30 (30s away → reaching). The first wait
        // Elapsed runs once; the second tick interrupts and ends the loop.
        let sched = DailySchedule::new(vec![780], all_days(), "America/Chicago".into());
        let wall = Box::new(FakeWallClock::new([civ(Weekday::Mon, 12, 59, 30)]));
        let trigger = DailyTrigger::new(sched, wall, base());
        let runner = CountingRunner::new();
        let clock = FakeClock::new([Tick::Elapsed, Tick::Interrupted]);
        let stop = StopToken::new();

        trigger.drive(&runner, &clock, &stop);

        assert_eq!(runner.runs(), 1);
    }

    #[test]
    fn daily_capped_drift_step_does_not_run() {
        // 13:00, but civil_now says 10:00 (3h away → capped, not reaching). The
        // Elapsed wait is a drift recheck: NO run. The next tick interrupts.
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
        let sched = DailySchedule::new(vec![780], all_days(), "America/Chicago".into());
        let wall = FakeWallClock::new([civ(Weekday::Mon, 12, 59, 30)]);
        // Keep a handle to assert the zone after driving.
        let wall_handle = std::sync::Arc::new(wall);
        let driver = WallClockProbe(std::sync::Arc::clone(&wall_handle));
        let trigger = DailyTrigger::new(sched, Box::new(driver), base());
        let runner = CountingRunner::new();
        let clock = FakeClock::new([Tick::Elapsed, Tick::Interrupted]);
        let stop = StopToken::new();

        trigger.drive(&runner, &clock, &stop);

        assert_eq!(wall_handle.seen_zones()[0], "America/Chicago");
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
    fn hourly_runs_once_when_a_target_is_reached_then_stops() {
        // :00, civil_now 10:59:30 (30s away → reaching). One run, then interrupt.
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
    fn hourly_capped_step_does_not_run_then_a_reached_step_does() {
        // First read 10:20 (:00 is 40m away → capped, no run); second read 10:59:30
        // (:00 is 30s away → reaching, run). Two Elapsed ticks, then interrupt.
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

        // Only the second (reaching) step ran.
        assert_eq!(runner.runs(), 1);
    }

    #[test]
    fn monthly_runs_once_when_a_target_is_reached_then_stops() {
        // day 24 at 13:00 (=780); civil_now says June 24 12:59:30 (30s away → reaching).
        // The first Elapsed runs once; the second tick interrupts. (The `civ` helper's
        // fixed date is June 24, so day 24 is the current day-of-month.)
        let sched = MonthlySchedule::new(
            vec![780],
            vec![24],
            false,
            Vec::new(),
            "Pacific/Auckland".into(),
        );
        let wall = Box::new(FakeWallClock::new([civ(Weekday::Mon, 12, 59, 30)]));
        let trigger = MonthlyTrigger::new(sched, wall, base());
        let runner = CountingRunner::new();
        let clock = FakeClock::new([Tick::Elapsed, Tick::Interrupted]);
        let stop = StopToken::new();

        trigger.drive(&runner, &clock, &stop);

        assert_eq!(runner.runs(), 1);
    }

    #[test]
    fn monthly_capped_drift_step_does_not_run() {
        // day 24 at 13:00, but civil_now says 10:00 (3h away → capped, not reaching): the
        // Elapsed wait is a drift recheck, NO run. The next tick interrupts.
        let sched = MonthlySchedule::new(vec![780], vec![24], false, Vec::new(), String::new());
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
        let sched = MonthlySchedule::new(
            vec![780],
            vec![24],
            false,
            Vec::new(),
            "Pacific/Auckland".into(),
        );
        let wall = FakeWallClock::new([civ(Weekday::Mon, 12, 59, 30)]);
        let wall_handle = std::sync::Arc::new(wall);
        let driver = WallClockProbe(std::sync::Arc::clone(&wall_handle));
        let trigger = MonthlyTrigger::new(sched, Box::new(driver), base());
        let runner = CountingRunner::new();
        let clock = FakeClock::new([Tick::Elapsed, Tick::Interrupted]);
        let stop = StopToken::new();

        trigger.drive(&runner, &clock, &stop);

        assert_eq!(wall_handle.seen_zones()[0], "Pacific/Auckland");
    }

    // --- exactly-once dedup (the run-once audit, docs/archive/timed-trigger-fire-once-audit.md)

    #[test]
    fn wall_clock_backward_jump_does_not_rerun() {
        // Risk #1, the prime double-run vector. Run 13:00, then a capped recheck at
        // 13:00:10 (no run), then the wall clock steps BACK to 12:59:30 (NTP/manual
        // set) and `next_gap` re-selects 13:00 — the ratchet suppresses the rerun.
        // Without the guard this drive would run twice; with it, exactly once.
        let sched = DailySchedule::new(vec![780], all_days(), String::new());
        let wall = Box::new(FakeWallClock::new([
            civ(Weekday::Mon, 12, 59, 30),
            civ(Weekday::Mon, 13, 0, 10),
            civ(Weekday::Mon, 12, 59, 30),
        ]));
        let trigger = DailyTrigger::new(sched, wall, base());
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
        let sched = DailySchedule::new(vec![780], all_days(), String::new());
        let wall = Box::new(FakeWallClock::new([
            civ(Weekday::Mon, 12, 59, 30),
            civ(Weekday::Mon, 13, 0, 20),
        ]));
        let trigger = DailyTrigger::new(sched, wall, base());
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

    #[test]
    fn reload_mid_day_does_not_rerun() {
        // AC "`Ctrl-R` reload". A reload re-drives the retained trigger exactly like a
        // restart (supervisor.rs re-arms the same `Arc<dyn Trigger>`); an unchanged
        // timed service must not rerun the instant already ran earlier today. Run
        // 09:00, then reload at 12:00 → `next_gap` targets tomorrow, no rerun.
        let sched = DailySchedule::new(vec![540], all_days(), String::new());
        let wall = Box::new(FakeWallClock::new([
            civ(Weekday::Mon, 8, 59, 30),
            civ(Weekday::Mon, 12, 0, 0),
        ]));
        let trigger = DailyTrigger::new(sched, wall, base());
        let runner = CountingRunner::new();

        trigger.drive(
            &runner,
            &FakeClock::new([Tick::Elapsed, Tick::Interrupted]),
            &StopToken::new(),
        );
        assert_eq!(runner.runs(), 1);

        // The reload re-drives from a fresh `civil_now` at 12:00 — the 09:00 instant is
        // in the past today, so the search wraps to tomorrow: no rerun.
        trigger.drive(
            &runner,
            &FakeClock::new([Tick::Elapsed, Tick::Interrupted]),
            &StopToken::new(),
        );
        assert_eq!(
            runner.runs(),
            1,
            "a reload must not rerun the day's instant"
        );
    }

    #[test]
    fn offline_through_instant_never_runs_retroactively() {
        // AC "no catch-up". The trigger is armed at 13:05, already past the 13:00 target
        // (afkd was offline through the instant). `next_gap` targets tomorrow's 13:00 —
        // the missed instant is never run retroactively.
        let sched = DailySchedule::new(vec![780], all_days(), String::new());
        let wall = Box::new(FakeWallClock::new([civ(Weekday::Mon, 13, 5, 0)]));
        let trigger = DailyTrigger::new(sched, wall, base());
        let runner = CountingRunner::new();
        let clock = FakeClock::new([Tick::Elapsed, Tick::Interrupted]);
        let stop = StopToken::new();

        trigger.drive(&runner, &clock, &stop);

        assert_eq!(
            runner.runs(),
            0,
            "an instant elapsed while offline is not run retroactively"
        );
    }

    #[test]
    fn restart_between_two_same_day_targets_does_not_rerun_earlier() {
        // Risk #5. Two same-day targets 09:00 & 17:00. Run 09:00, then restart at 12:00
        // (between them): `next_gap` picks 17:00 (the earlier 09:00 is past today), so
        // the restart never reruns the 09:00 instant.
        let sched = DailySchedule::new(vec![540, 1020], all_days(), String::new());
        let wall = Box::new(FakeWallClock::new([
            civ(Weekday::Mon, 8, 59, 30),
            civ(Weekday::Mon, 12, 0, 0),
        ]));
        let trigger = DailyTrigger::new(sched, wall, base());
        let runner = CountingRunner::new();

        trigger.drive(
            &runner,
            &FakeClock::new([Tick::Elapsed, Tick::Interrupted]),
            &StopToken::new(),
        );
        assert_eq!(runner.runs(), 1); // 09:00 ran

        trigger.drive(
            &runner,
            &FakeClock::new([Tick::Elapsed, Tick::Interrupted]),
            &StopToken::new(),
        );
        assert_eq!(
            runner.runs(),
            1,
            "a restart between targets must not rerun the earlier one"
        );
    }

    #[test]
    fn dst_fall_back_repeated_minute_runs_once() {
        // Risk #3, fall-back: the clock replays 02:29→02:30 (the target minute occurs
        // twice). The repeated 02:30 is a backward civil move, so the ratchet suppresses
        // the second occurrence — the target runs exactly once across the transition.
        let sched = DailySchedule::new(vec![150], all_days(), String::new()); // 02:30
        let wall = Box::new(FakeWallClock::new([
            civ(Weekday::Mon, 2, 29, 30),
            civ(Weekday::Mon, 2, 30, 10),
            civ(Weekday::Mon, 2, 29, 30),
        ]));
        let trigger = DailyTrigger::new(sched, wall, base());
        let runner = CountingRunner::new();
        let clock = FakeClock::new([
            Tick::Elapsed,
            Tick::Elapsed,
            Tick::Elapsed,
            Tick::Interrupted,
        ]);
        let stop = StopToken::new();

        trigger.drive(&runner, &clock, &stop);

        assert_eq!(runner.runs(), 1, "a fall-back-repeated minute runs once");
    }

    #[test]
    fn dst_spring_forward_skipped_minute_does_not_run() {
        // Risk #3, spring-forward: the clock jumps 01:59→03:00, skipping 02:00..03:00
        // entirely. The 02:30 target never matches a real minute — the first read is a
        // far capped step, the second is already past — so it does not run that day (the
        // documented lean; no double-count).
        let sched = DailySchedule::new(vec![150], all_days(), String::new()); // 02:30
        let wall = Box::new(FakeWallClock::new([
            civ(Weekday::Mon, 1, 59, 30),
            civ(Weekday::Mon, 3, 0, 10),
        ]));
        let trigger = DailyTrigger::new(sched, wall, base());
        let runner = CountingRunner::new();
        let clock = FakeClock::new([Tick::Elapsed, Tick::Elapsed, Tick::Interrupted]);
        let stop = StopToken::new();

        trigger.drive(&runner, &clock, &stop);

        assert_eq!(
            runner.runs(),
            0,
            "a spring-forward-skipped minute does not run"
        );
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
        let sched = DailySchedule::new(vec![780], all_days(), String::new());
        let wall = Box::new(FakeWallClock::new([
            civ(Weekday::Mon, 10, 0, 0),   // far (capped) → forced run only
            civ(Weekday::Mon, 12, 59, 30), // reaching → native run
        ]));
        let trigger = DailyTrigger::new(sched, wall, base());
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
        fn run_once(&self, _base: &RunContext) -> crate::signal::Signal {
            let n = self.runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                (self.on_first)();
            }
            crate::signal::Signal::Proceed
        }
        fn run_body(
            &self,
            _base: &RunContext,
            _body: &[afkd_config::Step],
        ) -> crate::signal::Signal {
            crate::signal::Signal::Proceed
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
    fn manual_never_runs_without_a_signal() {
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
        let stop = StopToken::new();

        trigger.drive(&runner, &clock, &stop);

        assert_eq!(runner.runs(), 0, "no signal ⇒ no automatic run");
    }

    #[test]
    fn manual_runs_once_per_operator_signal() {
        // AC "runs only via `t`": a pre-`run_now()` forces exactly one run — the parked
        // idle wait wakes on the gate's flipped child — then the stop drains the loop.
        let trigger = ManualTrigger::new(base());
        trigger.run_now(); // operator pressed `t`
        let runner = CountingRunner::new();
        let clock = FakeClock::new([Tick::UntilStop, Tick::Interrupted]);
        let stop = StopToken::new();

        trigger.drive(&runner, &clock, &stop);

        assert_eq!(runner.runs(), 1, "one run per operator run signal");
    }

    #[test]
    fn manual_prompt_stop_runs_nothing() {
        // A pre-flipped stop drains at once with no run — the prompt-stop path.
        let trigger = ManualTrigger::new(base());
        let runner = CountingRunner::new();
        let stop = StopToken::new();
        stop.stop();
        trigger.drive(&runner, &FakeClock::new([Tick::UntilStop]), &stop);
        assert_eq!(runner.runs(), 0);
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
        // `poll_interval` in front of it, so a freshly minted pool copy starts claiming
        // within its `init` time.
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
    fn poll_loop_a_stop_before_the_first_check_polls_nothing() {
        // The arm-time check is stop-responsive. The zero beat still routes through
        // `wait_or_run_now`, so a service stopped before its first check drains without
        // polling — the `none_prompt_stop_runs_nothing` idiom, where `UntilStop` only
        // returns because the wake child is born already flipped.
        let gate = RunGate::new();
        let clock = FakeClock::new([Tick::UntilStop]);
        let stop = StopToken::new();
        stop.stop();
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
                PollBeat::Worked
            },
        );

        assert_eq!(ticks, 0, "a stop before the first check polls nothing");
        assert_eq!(clock.waits(), vec![Duration::ZERO]);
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
                PollBeat::Faulted(reason.to_string())
            },
        );
        assert_eq!(outcome, DriveOutcome::Faulted(reason.to_string()));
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
        // all, measured from that run. Every beat re-samples the `120s..180s` range, whose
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
    fn daily_reports_the_uncapped_next_run_countdown() {
        // The wall-clock drive loop exports the *uncapped* target as the countdown, not
        // the capped drift `gap`. civil_now 22:29 with a 03:00 target → the wait is a
        // capped 60s drift step, but the reported countdown is the true 4h31m (16260s)
        // out (ADR-0070 §1), so `afkd top` shows the real next run, not "60s".
        let recorder = next_run_recorder();
        let sched = DailySchedule::new(vec![180], all_days(), String::new()); // 03:00
        let wall = Box::new(FakeWallClock::new([civ(Weekday::Mon, 22, 29, 0)]));
        let trigger = DailyTrigger::new(sched, wall, base()).with_report(recorder.handle("svc"));
        trigger.drive(
            &CountingRunner::new(),
            &FakeClock::new([Tick::Interrupted]),
            &StopToken::new(),
        );
        assert_eq!(
            recorder.next_runs(),
            vec![Some(Duration::from_secs(16_260))]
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

    // --- `catch_up`: the durable next-due record ----------------------------

    /// The period every `catch_up` interval test uses: `every 24h`, the case the
    /// restart-reset bug actually bites (a daemon restarted more often than the period
    /// never reaches its first run).
    const DAY: Duration = Duration::from_secs(24 * 3600);

    /// The service name every record below is keyed on — namespaced, as a real one is.
    const OWNER: &str = "afkd::reports";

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
        // A first run, a renamed service, or `catch_up` newly switched on: today's
        // behaviour — anchor now, wait the full period — plus the arm write that makes
        // the *next* start a restore rather than another fresh anchor.
        let journal = Arc::new(RecordingDueJournal::new());
        let trigger = interval_with_due(&journal);
        let clock = FakeClock::new([Tick::Interrupted]);

        trigger.drive(&CountingRunner::new(), &clock, &StopToken::new());

        assert_eq!(clock.waits(), vec![DAY]);
        assert_eq!(writes(&journal), vec![format!("set:{OWNER}:86400s")]);
    }

    #[test]
    fn a_stop_during_the_restored_wait_ends_the_loop_with_no_run() {
        // The make-up rides the ordinary `wait_or_run_now` beat, so a shutdown that lands
        // first drains it: a `ZERO` restore is not a run performed outside the loop's
        // stop discipline.
        let journal = Arc::new(RecordingDueJournal::seeded(OWNER, Duration::ZERO));
        let trigger = interval_with_due(&journal);
        let runner = CountingRunner::new();
        let stop = StopToken::new();
        stop.stop();

        assert_eq!(
            trigger.drive(&runner, &FakeClock::new([Tick::Interrupted]), &stop),
            DriveOutcome::Drained
        );
        assert_eq!(runner.runs(), 0, "a drained make-up never runs");
    }

    #[test]
    fn a_stop_during_the_wall_clock_make_up_ends_the_loop_with_no_run() {
        // The wall-clock half of the same discipline, and it is reachable: `arm_all`
        // spawns the service thread, `drain_or_force` flips that service's token in
        // place, so a SIGINT landing in between finds an overdue `catch_up daily` about
        // to make a run up. The make-up rides a `ZERO`-wait beat, so it drains instead of
        // starting a full run in the middle of the graceful shutdown.
        let journal = Arc::new(RecordingDueJournal::seeded(OWNER, Duration::ZERO));
        let sched = DailySchedule::new(vec![120], all_days(), String::new());
        let wall = Box::new(FakeWallClock::new([civ(Weekday::Mon, 8, 0, 0)]));
        let trigger = DailyTrigger::new(sched, wall, base()).with_due(tracker(&journal));
        let runner = CountingRunner::new();
        let stop = StopToken::new();
        stop.stop();

        assert_eq!(
            trigger.drive(&runner, &FakeClock::new([Tick::Interrupted]), &stop),
            DriveOutcome::Drained
        );
        assert_eq!(runner.runs(), 0, "a drained make-up never runs");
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
        // accumulate a phantom backlog that makes up a run on every restart.
        let journal = Arc::new(RecordingDueJournal::seeded(OWNER, Duration::ZERO));
        let trigger = interval_with_due(&journal);
        let runner = ScriptRunner::new([Signal::Fault("the report script exited 1".into())]);
        let clock = FakeClock::new([Tick::Elapsed, Tick::Interrupted]);

        trigger.drive(&runner, &clock, &StopToken::new());

        assert_eq!(runner.seen().len(), 1, "the (faulting) make-up ran");
        assert_eq!(
            journal.recorded(OWNER),
            Some(DAY),
            "a faulted run re-anchors a full fresh period",
        );
    }

    #[test]
    fn a_faulted_wall_clock_run_still_advances_the_record() {
        // The wall-clock half of "a faulted run still counts as it ran": the post-run
        // re-anchor is taken on the beat after the run, whatever the run returned, so a
        // service whose 13:00 body keeps failing is next due tomorrow rather than staying
        // permanently overdue and making a run up on every restart.
        let journal = Arc::new(RecordingDueJournal::new());
        let sched = DailySchedule::new(vec![780], all_days(), String::new());
        let wall = Box::new(FakeWallClock::new([
            civ(Weekday::Mon, 12, 59, 30), // reaching → the (faulting) run
            civ(Weekday::Mon, 13, 0, 10),  // edge-skipped to tomorrow's target
        ]));
        let trigger = DailyTrigger::new(sched, wall, base()).with_due(tracker(&journal));
        let runner = ScriptRunner::new([Signal::Fault("the report script exited 1".into())]);

        trigger.drive(
            &runner,
            &FakeClock::new([Tick::Elapsed, Tick::Elapsed, Tick::Interrupted]),
            &StopToken::new(),
        );

        assert_eq!(runner.seen().len(), 1, "the (faulting) run ran");
        assert_eq!(
            journal.recorded(OWNER),
            Some(Duration::from_secs(24 * 3600 - 10)),
            "a faulted run re-anchors on tomorrow's instant, not on nothing",
        );
    }

    #[test]
    fn an_unbound_loop_neither_reads_nor_writes_the_journal() {
        // `catch_up` absent or off: both drive loops behave exactly as today and nothing
        // is read or written for that service. The journal is *installed* (as it is on
        // every headless run) but the trigger is unbound — the shape a `catch_up no`
        // service really takes.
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
    }

    #[test]
    fn a_wall_clock_miss_is_made_up_once_and_records_the_uncapped_remaining() {
        // The 18h remaining is recorded **uncapped** — recording the `MAX_WAIT`-capped
        // 60s the wait uses would make every restart look overdue and run a make-up each
        // time.
        let journal = Arc::new(RecordingDueJournal::seeded(OWNER, Duration::ZERO));
        let sched = DailySchedule::new(vec![120], all_days(), String::new());
        let wall = Box::new(FakeWallClock::new([civ(Weekday::Mon, 8, 0, 0)]));
        let trigger = DailyTrigger::new(sched, wall, base()).with_due(tracker(&journal));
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
        let sched = DailySchedule::new(vec![120], all_days(), String::new());
        let wall = Box::new(FakeWallClock::new([
            civ(Weekday::Mon, 8, 0, 0),   // the make-up's own read
            civ(Weekday::Mon, 1, 59, 30), // rewound: 02:00 is 30s away → reaching
        ]));
        let trigger = DailyTrigger::new(sched, wall, base()).with_due(tracker(&journal));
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
        let journal = Arc::new(RecordingDueJournal::seeded(
            OWNER,
            Duration::from_secs(4 * 3600),
        ));
        let ticks = || [Tick::Elapsed, Tick::Elapsed, Tick::Interrupted];
        let schedule = || DailySchedule::new(vec![780], all_days(), String::new());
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
        DailyTrigger::new(schedule(), wall(), base())
            .with_due(tracker(&journal))
            .drive(&bound_runner, &bound_clock, &StopToken::new());

        let plain_runner = CountingRunner::new();
        let plain_clock = FakeClock::new(ticks());
        DailyTrigger::new(schedule(), wall(), base()).drive(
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
        // `daily`/`hourly`/`monthly` share `drive_wall_clock`, so `catch_up` must behave
        // identically for all three. Parity over the one 22:30 fixture (read off the
        // shared helper's own output) is what catches a kind whose `with_due` was never
        // wired — a `MonthlyTrigger::with_due` left a no-op breaks this and nothing else.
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

    // --- `catch_up`: a target the host slept across ------------------------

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
    const RESUME_REANCHOR: Duration = Duration::from_secs(20 * 3600);

    /// The remaining a `daily at 02:00` records at arm on the first beat of
    /// [`resume_script`]: Mon 23:00 to Tue 02:00.
    const RESUME_ARM: Duration = Duration::from_secs(3 * 3600);

    #[test]
    fn a_target_the_host_slept_across_is_made_up_on_the_resume_beat() {
        // The case, exactly: `daily at "02:00" catch_up yes`, the laptop suspended
        // at 23:00 and resumed at 06:00, and afkd — daemon, supervisor and this drive loop
        // — alive throughout, so nothing ever re-arms and the durable record is never
        // re-read. The record is seeded in the **future** (3h, pointing at the coming
        // 02:00, as a host that was up at 23:00 really left it), so the arm-side make-up
        // is not what runs here.
        let journal = Arc::new(RecordingDueJournal::seeded(OWNER, RESUME_ARM));
        let sched = DailySchedule::new(vec![120], all_days(), String::new());
        let wall = Box::new(FakeWallClock::new(resume_script()));
        let trigger = DailyTrigger::new(sched, wall, base()).with_due(tracker(&journal));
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
    fn an_unbound_loop_makes_nothing_up_across_a_resume() {
        // `catch_up` off: the documented edge-skip is kept byte for byte across a resume.
        // Asserted as **parity against the bound loop's own waits** over the one fixture —
        // the off path must differ from it in exactly one place, the make-up beat.
        let sched = || DailySchedule::new(vec![120], all_days(), String::new());
        let wall = || Box::new(FakeWallClock::new(resume_script()));
        let ticks = || [Tick::Elapsed, Tick::Elapsed, Tick::Interrupted];

        let runner = CountingRunner::new();
        let clock = FakeClock::new(ticks());
        DailyTrigger::new(sched(), wall(), base()).drive(&runner, &clock, &StopToken::new());

        assert_eq!(runner.runs(), 0, "an unbound loop makes nothing up");
        assert!(
            clock.waits().iter().all(|w| *w == Duration::from_secs(60)),
            "every beat is still the capped drift recheck: {:?}",
            clock.waits(),
        );

        // And the same script *with* the record bound does run — so the assertion above
        // is not passing because the fixture never reaches a resume.
        let bound_journal = Arc::new(RecordingDueJournal::seeded(OWNER, RESUME_ARM));
        let bound_runner = CountingRunner::new();
        DailyTrigger::new(sched(), wall(), base())
            .with_due(tracker(&bound_journal))
            .drive(&bound_runner, &FakeClock::new(ticks()), &StopToken::new());
        assert_eq!(bound_runner.runs(), 1, "the fixture is not a no-op");
    }

    #[test]
    fn an_hourly_that_slept_through_many_instants_makes_up_one() {
        // Six instants gone (00:15 through 05:15) and still exactly one make-up: no
        // backlog, no age window — the same "at most one" rule the restart half has.
        let journal = Arc::new(RecordingDueJournal::seeded(
            OWNER,
            Duration::from_secs(55 * 60),
        ));
        let sched = HourlySchedule::new(vec![15], None, all_days(), String::new());
        let wall = Box::new(FakeWallClock::new([
            civ_on(22, Weekday::Mon, 23, 20, 0),
            civ_on(23, Weekday::Tue, 6, 0, 0),
        ]));
        let trigger = HourlyTrigger::new(sched, wall, base()).with_due(tracker(&journal));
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
            Some(Duration::from_secs(15 * 60)),
            "re-anchored on the coming 06:15, not on a backlog",
        );
    }

    /// The three wall-clock kinds scheduled on the **same** civil instant — Tue
    /// 2026-06-23 at 02:00, the one [`resume_script`] sleeps across — each through its own
    /// kind's vocabulary: `daily` by time-of-day, `hourly` by minute-past-the-hour inside
    /// a one-hour window, `monthly` by day-of-month plus time.
    fn resume_triggers(due: &DueTracker) -> Vec<(&'static str, Box<dyn Trigger>)> {
        let tz = "Asia/Singapore".to_string();
        let wall = || Box::new(FakeWallClock::new(resume_script()));
        let daily = DailyTrigger::new(
            DailySchedule::new(vec![120], all_days(), tz.clone()),
            wall(),
            base(),
        );
        let hourly = HourlyTrigger::new(
            // `:00` inside `[02:00, 03:00)` names exactly 02:00.
            HourlySchedule::new(vec![0], Some((120, 180)), all_days(), tz.clone()),
            wall(),
            base(),
        );
        let monthly = MonthlyTrigger::new(
            MonthlySchedule::new(vec![120], vec![23], false, Vec::new(), tz),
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
        // The three kinds each fill `WallBeat::target` in their own closure, so a kind
        // whose closure was never widened notices nothing and is silent under the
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
        let sched = DailySchedule::new(vec![780], all_days(), String::new());
        let wall = Box::new(FakeWallClock::new([
            civ_on(22, Weekday::Mon, 12, 59, 30), // reaching → the ordinary run
            civ_on(22, Weekday::Mon, 13, 0, 10),  // the beat behind it, past 13:00
        ]));
        let trigger = DailyTrigger::new(sched, wall, base()).with_due(tracker(&journal));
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
        let sched = HourlySchedule::new(vec![15], None, all_days(), String::new());
        let wall = Box::new(FakeWallClock::new([
            civ_on(22, Weekday::Mon, 3, 14, 30), // reaching → the 03:15 run
            civ_on(22, Weekday::Mon, 4, 30, 0),  // the run overran 04:15
        ]));
        let trigger = HourlyTrigger::new(sched, wall, base()).with_due(tracker(&journal));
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
        let sched = HourlySchedule::new(vec![15], None, all_days(), String::new());
        let wall = Box::new(FakeWallClock::new([
            civ_on(22, Weekday::Mon, 3, 0, 0), // 03:15 is 15m out → a capped drift step
            civ_on(22, Weekday::Mon, 4, 30, 0), // the forced run overran 03:15
        ]));
        let trigger = HourlyTrigger::new(sched, wall, base()).with_due(tracker(&journal));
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
        let sched = DailySchedule::new(vec![120], all_days(), String::new());
        let wall = Box::new(FakeWallClock::new([
            civ_on(23, Weekday::Tue, 1, 0, 0),  // 02:00 is an hour out
            civ_on(22, Weekday::Mon, 23, 0, 0), // rewound a full day back
        ]));
        let trigger = DailyTrigger::new(sched, wall, base()).with_due(tracker(&journal));
        let runner = CountingRunner::new();

        trigger.drive(
            &runner,
            &FakeClock::new([Tick::Elapsed, Tick::Elapsed, Tick::Interrupted]),
            &StopToken::new(),
        );

        assert_eq!(runner.runs(), 0, "a rewind makes nothing up");
    }

    #[test]
    fn a_stop_on_the_resume_beat_drains_the_make_up() {
        // The slept-across make-up rides `wait_or_run_now` on a `ZERO` wait for the same
        // reason the arm-side one does: a shutdown landing on the resume beat drains it
        // instead of starting a full run in the middle of the graceful stop. Mirrors
        // `a_stop_during_the_wall_clock_make_up_ends_the_loop_with_no_run` for the live
        // half. (`Tick::Elapsed` ignores the token, so beat 1 still reaches beat 2.)
        let journal = Arc::new(RecordingDueJournal::seeded(OWNER, RESUME_ARM));
        let sched = DailySchedule::new(vec![120], all_days(), String::new());
        let wall = Box::new(FakeWallClock::new(resume_script()));
        let trigger = DailyTrigger::new(sched, wall, base()).with_due(tracker(&journal));
        let runner = CountingRunner::new();
        let stop = StopToken::new();
        stop.stop();

        assert_eq!(
            trigger.drive(
                &runner,
                &FakeClock::new([Tick::Elapsed, Tick::Interrupted]),
                &stop,
            ),
            DriveOutcome::Drained
        );
        assert_eq!(runner.runs(), 0, "a drained make-up never runs");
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
        let tz = "Europe/Lisbon".to_string();
        let wall = || Box::new(FakeWallClock::new([PARITY_NOW()]));
        let daily = DailyTrigger::new(
            DailySchedule::new(vec![1350], all_days(), tz.clone()),
            wall(),
            base(),
        )
        .with_report(report.clone());
        let hourly = HourlyTrigger::new(
            // `:30` inside `[22:00, 23:00)` names exactly 22:30.
            HourlySchedule::new(vec![30], Some((1320, 1380)), all_days(), tz.clone()),
            wall(),
            base(),
        )
        .with_report(report.clone());
        let monthly = MonthlyTrigger::new(
            MonthlySchedule::new(vec![1350], vec![24], false, Vec::new(), tz),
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
        // `daily`/`hourly`/`monthly` are one surface behind three schedules — they share
        // `drive_wall_clock` — so `run_now()` and `with_report` must behave identically for
        // all three. Asserting that as *parity over one fixture* (rather than three
        // hand-written expectations) is what catches a kind whose `run_now`/`with_report`
        // was never wired: `MonthlyTrigger::run_now` made a no-op, or `HourlyTrigger::
        // with_report` made a no-op, breaks this and nothing else.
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
                .map(|(kind, trigger)| (kind.to_string(), trigger)),
        );
        // …and every timed kind again with an **already-overdue** `catch_up` record: the
        // make-up is a pending run like any other, so a stop that arrived first drains
        // it. A run started here would run in the middle of the shutdown that flipped
        // the token, and the graceful drain would then block on it.
        let journal = Arc::new(RecordingDueJournal::seeded(OWNER, Duration::ZERO));
        let due = tracker(&journal);
        kinds.push((
            "interval + overdue catch_up".into(),
            Box::new(IntervalTrigger::with_default_interval(base()).with_due(due.clone())),
        ));
        kinds.extend(
            wall_clock_triggers(&ReportHandle::noop(), Some(&due))
                .into_iter()
                .map(|(kind, trigger)| (format!("{kind} + overdue catch_up"), trigger)),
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
    struct WallClockProbe(std::sync::Arc<FakeWallClock>);
    impl crate::wallclock::WallClock for WallClockProbe {
        fn civil_now(&self, tz: &str) -> CivilTime {
            self.0.civil_now(tz)
        }
    }
}
