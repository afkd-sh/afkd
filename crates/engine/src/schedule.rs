//! Pure schedule arithmetic for the wall-clock triggers (`daily`/`hourly`/`monthly`)
//! — all engine-side, all fakeable (ADR-0016 §2/§5, ADR-0048).
//!
//! The arithmetic answers one question: given the configured `at`/`days`/`between`/
//! `day` settings and the current [`CivilTime`] (from the [`WallClock`] seam), how long
//! until the next run instant? It returns a [`Duration`] gap the `drive` loop
//! hands to the monotonic [`Clock::wait`], so determinism and stop-responsiveness
//! carry over from the interval trigger unchanged. The arithmetic touches no real
//! time, no zone files, and no OS clock — it is unit-tested with a deterministic
//! fake `WallClock`, exactly as the interval trigger is tested with `FakeClock`.
//!
//! Two design decisions are pinned here (ADR-0016 §9):
//!
//! - **Long-gap drift cap.** A single [`Clock::wait`] is bounded to
//!   [`MAX_WAIT`]; over a multi-hour gap the `drive` loop wakes every minute,
//!   re-reads `civil_now`, and recomputes the remaining gap, so suspend/resume drift
//!   cannot push a run far off its target. Picked at **60s** as a cheap recheck that
//!   keeps run time accurate to within the recheck cadence.
//! - **DST lean.** The arithmetic compares civil minute-of-day against the target
//!   directly. A target skipped by spring-forward simply never matches that minute,
//!   so the day's first *real* minute that is `>=` the target runs once; a target
//!   repeated by fall-back runs on the first occurrence and the edge-triggered loop
//!   (the run advances "now" past it) does not rerun it. This is the documented
//!   "run once, on the first real occurrence" lean.
//!
//! [`WallClock`]: crate::wallclock::WallClock
//! [`Clock::wait`]: crate::clock::Clock::wait

use std::time::Duration;

use crate::wallclock::{CivilTime, Weekday};

/// The bound on a single [`Clock::wait`](crate::clock::Clock::wait) the wall-clock
/// triggers issue: over a longer gap the `drive` loop wakes at this cadence,
/// re-reads `civil_now`, and recomputes the remaining gap, so clock **drift** across a
/// long wait cannot accumulate past one recheck (ADR-0016 §9).
/// A minute is cheap (one extra `civil_now` per minute of idle) yet keeps run time
/// accurate to within the cadence.
///
/// The cap bounds drift only. A target the host *slept across* (suspend/resume: the
/// monotonic wait is frozen, and the recompute after the resume simply answers with
/// tomorrow's instant) is not something the recheck can notice — that is the drive
/// loop's job, via [`target_instant`] and its `pending` target.
pub(crate) const MAX_WAIT: Duration = Duration::from_secs(60);

/// The minutes-of-day span of one day (`24 * 60`), the wrap point the schedule
/// search rolls over at when no target remains today.
const MINUTES_PER_DAY: u32 = 24 * 60;

/// The result of a next-run computation: how long to wait, and whether that wait
/// **reaches the target** or is only a drift-absorbing recheck step (ADR-0016 §5/§9).
///
/// The `drive` loop waits `gap` on the monotonic clock; on a full elapse it runs
/// only when `reached` is true. A long gap yields `reached == false` and a capped
/// [`MAX_WAIT`] step, so the loop re-reads `civil_now` and recomputes without running
/// until the final, target-reaching segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NextRun {
    /// How long to wait before the next clock read (capped at [`MAX_WAIT`]).
    pub gap: Duration,
    /// Whether waiting `gap` lands exactly on a run instant (`true`) or is only a
    /// drift-recheck step toward a still-distant target (`false`).
    pub reached: bool,
}

/// The horizon the schedule search scans before giving up and waiting one capped
/// step: eight days is more than enough to find the next allowed `days` slot (a
/// week plus one for the same-day wrap), so a config that somehow allows no day at
/// all degrades to a bounded re-poll rather than looping forever.
const SEARCH_DAYS: u32 = 8;

/// The horizon the `monthly` search scans before giving up and waiting one capped
/// step (ADR-0048, ADR-0054). Unlike the day-stepping `daily`/`hourly` search, the
/// calendar worst case spans **months**. `MonthlySchedule::next_minutes` walks the
/// offsets `0..SEARCH_MONTHS` from **`now`'s own month**, and `now` routinely sits in a
/// month that has already run — so that month burns offset 0 without yielding a
/// candidate:
///
/// - `day 31` only, `now = Jan 31` just past today's run: Jan (offset 0) is behind and
///   Feb (offset 1) has no 31st, so the run is Mar 31 — offset 2, comfortably inside.
/// - `fifth-<weekday>`: consecutive months holding a fifth given weekday are at most
///   **4** apart, so the same just-run `now` puts the next run at offset 4 — one past
///   this horizon. That is an accepted blind window, not a missed run: the walk finds
///   nothing, so `next_gap` returns the capped non-reaching re-poll and `next_in` returns
///   `None` for the rest of the run month. As soon as `now` rolls into the following
///   month the run sits at offset 3, back in range, and the countdown resumes — the run
///   still happens on time, only its uncapped countdown is briefly absent.
/// - A [`DayTarget::Business`] ordinal (ADR-0078) occurs in **every** month, so its next
///   run is never past offset 1 and the horizon is not even tight for it.
///
/// A degenerate all-overshoot schedule with no `last` that reaches no real day in the
/// horizon degrades to the same capped re-poll, never an infinite loop.
const SEARCH_MONTHS: u32 = 4;

/// A validated `daily` schedule: run at one or more wall-clock times of day, on an
/// allowed set of weekdays, in a named zone (ADR-0016 §3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DailySchedule {
    /// Target times of day, as minutes since midnight (`0..=1439`), sorted and
    /// de-duplicated. Always non-empty (a daily with no `at` is a config fault).
    targets: Vec<u32>,
    /// Allowed weekdays; a target only runs on a day in this set.
    days: Vec<Weekday>,
    /// The IANA zone name passed to `civil_now` (empty ⇒ system-local).
    tz: String,
}

/// A validated `hourly` schedule: run at one or more minutes past each hour,
/// optionally only within an active window, on an allowed set of weekdays
/// (ADR-0016 §3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HourlySchedule {
    /// Target minutes past the hour (`0..=59`), sorted and de-duplicated. Always
    /// non-empty (an hourly with no `at` is a config fault).
    minutes: Vec<u8>,
    /// Optional active window `[start, end)` as minutes since midnight; `None` ⇒
    /// every hour all day. When set, a run only counts if its minute-of-day is in
    /// the window.
    window: Option<(u32, u32)>,
    /// Allowed weekdays.
    days: Vec<Weekday>,
    /// The IANA zone name passed to `civil_now` (empty ⇒ system-local).
    tz: String,
}

/// A validated wall-clock schedule, one per calendar trigger kind: the one schedule a
/// [`CalendarTrigger`](crate::trigger::CalendarTrigger) runs on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Schedule {
    /// `daily`: times of day on allowed weekdays.
    Daily(DailySchedule),
    /// `hourly`: minutes past each hour, optionally within a window.
    Hourly(HourlySchedule),
    /// `monthly`: times of day on days-of-month.
    Monthly(MonthlySchedule),
}

impl Schedule {
    /// The IANA zone name this schedule reads `civil_now` in.
    pub fn tz(&self) -> &str {
        match self {
            Self::Daily(s) => &s.tz,
            Self::Hourly(s) => &s.tz,
            Self::Monthly(s) => &s.tz,
        }
    }

    /// The gap from `now` to the next run instant.
    ///
    /// Edge-triggered: a target exactly at `now`'s minute is not reran (the loop already
    /// ran it and advanced past it), so every search asks for the next minute strictly
    /// greater than the current one. Returns a capped, non-reaching step when the true
    /// gap exceeds [`MAX_WAIT`] or — defensively — when no slot is found in the horizon
    /// (a degenerate empty-day or all-overshoot set): wait one capped step and
    /// re-evaluate rather than spin or block forever.
    pub(crate) fn next_gap(&self, now: &CivilTime) -> NextRun {
        match self.next_minutes(now) {
            Some(m) => gap_to_minute_boundary(m, now.seconds_into_minute()),
            None => NextRun {
                gap: MAX_WAIT,
                reached: false,
            },
        }
    }

    /// The **uncapped** remaining to the next run instant, or `None` when no slot is
    /// reachable in the horizon. Shares [`Self::next_minutes`] with [`Self::next_gap`],
    /// so the two never disagree about *when* — `next_gap` merely caps the same slot at
    /// [`MAX_WAIT`] for the drive loop's drift-recheck, while this returns the true
    /// 4h-out target the dashboard counts down (ADR-0070 §1).
    pub(crate) fn next_in(&self, now: &CivilTime) -> Option<Duration> {
        self.next_minutes(now)
            .map(|m| whole_minutes_to_duration(m, now.seconds_into_minute()))
    }

    /// The whole-minute gap from `now` to the soonest run instant, or `None` when none is
    /// reachable in the horizon: the day-stepping search for `daily`/`hourly`, the
    /// calendar month-walk for `monthly`.
    fn next_minutes(&self, now: &CivilTime) -> Option<u32> {
        match self {
            Self::Daily(s) => next_minutes_over_days(now, &s.days, SEARCH_DAYS, |m, same_day| {
                s.day_pick(m, same_day)
            }),
            Self::Hourly(s) => next_minutes_over_days(now, &s.days, SEARCH_DAYS, |m, same_day| {
                s.day_pick(m, same_day)
            }),
            Self::Monthly(s) => s.next_minutes(now),
        }
    }
}

impl DailySchedule {
    /// Build a daily schedule from target minutes-of-day, allowed days, and a zone.
    /// `targets` is sorted/de-duplicated here so the search is monotonic; `days`
    /// empty is treated as "every day".
    pub fn new(targets: Vec<u32>, days: Vec<Weekday>, tz: String) -> Self {
        let targets = sorted_unique(targets);
        let days = if days.is_empty() {
            Weekday::ALL.to_vec()
        } else {
            days
        };
        Self { targets, days, tz }
    }

    /// The soonest run minute-of-day on a candidate day: strictly after the current
    /// minute on the same day, any target on a later day. The single predicate
    /// [`Schedule::next_gap`] and [`Schedule::next_in`] share so they cannot drift.
    fn day_pick(&self, day_minutes: u32, same_day: bool) -> Option<u32> {
        self.targets
            .iter()
            .copied()
            .find(|&t| if same_day { t > day_minutes } else { true })
    }
}

impl HourlySchedule {
    /// Build an hourly schedule from target minutes-past-the-hour, an optional
    /// active window, allowed days, and a zone. `minutes` is sorted/de-duplicated;
    /// `days` empty is treated as "every day".
    pub fn new(
        minutes: Vec<u8>,
        window: Option<(u32, u32)>,
        days: Vec<Weekday>,
        tz: String,
    ) -> Self {
        let minutes = sorted_unique(minutes);
        let days = if days.is_empty() {
            Weekday::ALL.to_vec()
        } else {
            days
        };
        Self {
            minutes,
            window,
            days,
            tz,
        }
    }

    /// The soonest run minute-of-day on a candidate day, drawn from the per-hour
    /// minutes expanded across the day and window-filtered: strictly after the current
    /// minute on the same day, any target on a later day.
    fn day_pick(&self, day_minutes: u32, same_day: bool) -> Option<u32> {
        self.day_targets()
            .into_iter()
            .find(|&t| if same_day { t > day_minutes } else { true })
    }

    /// The full set of run minutes-of-day for one day: each `at` minute expanded
    /// across all 24 hours, kept only if inside the window. Sorted ascending.
    fn day_targets(&self) -> Vec<u32> {
        let mut out = Vec::new();
        for hour in 0..24u32 {
            for &m in &self.minutes {
                let mod_minute = hour * 60 + u32::from(m);
                if self.in_window(mod_minute) {
                    out.push(mod_minute);
                }
            }
        }
        out.sort_unstable();
        out
    }

    /// Whether a minute-of-day is inside the active window (always true when no
    /// window is set). The window is half-open `[start, end)`: the start minute
    /// runs, the end minute does not.
    fn in_window(&self, minute_of_day: u32) -> bool {
        match self.window {
            None => true,
            Some((start, end)) => minute_of_day >= start && minute_of_day < end,
        }
    }
}

/// Which occurrence of a weekday within a month an [`OrdinalDay`] selects — the
/// engine-side mirror of the config's `OrdinalToken`, exactly as the engine's
/// [`EventKind`](crate::fswatch::EventKind) mirrors its config token (ADR-0054).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Nth {
    /// The 1st such weekday of the month.
    First,
    /// The 2nd such weekday.
    Second,
    /// The 3rd such weekday.
    Third,
    /// The 4th such weekday.
    Fourth,
    /// The 5th such weekday; does **not** occur in every month — for a *named* weekday.
    /// Over [`DayTarget::Business`] it always does (20 business days fit even a 28-day
    /// month), which is why the config layer exempts it from the overshoot warning.
    Fifth,
    /// The final such weekday, whichever occurrence that is. Always exists.
    Last,
}

/// Which days an [`OrdinalDay`]'s occurrences are counted over: one named weekday
/// (ADR-0054), or the Mon–Fri business-day class (ADR-0078) — the engine-side mirror of
/// the config's `DayTargetToken`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DayTarget {
    /// One weekday: `first-mon` counts Mondays.
    Named(Weekday),
    /// The Mon–Fri class: `first-weekday` counts business days.
    Business,
}

/// An **ordinal weekday** target: "the first Monday", "the last Friday" (ADR-0054), "the
/// first business day" (ADR-0078). Resolved against a concrete month by
/// [`resolve_ordinal`], which answers `None` when that month has no such occurrence (a
/// `Fifth` over a named weekday in a short month; a class target always resolves).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct OrdinalDay {
    /// Which occurrence within the month.
    pub nth: Nth,
    /// The days the occurrence is counted over.
    pub target: DayTarget,
}

/// A validated `monthly` schedule: run at one or more wall-clock times of day, on an
/// allowed set of days-of-month — numeric `1..=31`, an optional `last` (= each month's
/// real last day), and ordinal weekdays, over one named weekday (`first-mon`,
/// `last-fri`) or the Mon–Fri class (`first-weekday`, ADR-0078) — in a named zone
/// (ADR-0048, ADR-0054). The three kinds union into each month's run set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonthlySchedule {
    /// Target times of day, minutes since midnight (`0..=1439`), sorted/de-duplicated.
    /// Always non-empty (a monthly with no `at` is a config fault).
    at: Vec<u32>,
    /// Numeric target days-of-month (`1..=31`), sorted/de-duplicated. May be empty when
    /// only `last`/`ordinals` are configured.
    days: Vec<u8>,
    /// Whether to also run on each month's real last day (`day last`).
    last: bool,
    /// Ordinal-weekday targets, sorted/de-duplicated. Resolved per month.
    ordinals: Vec<OrdinalDay>,
    /// The IANA zone name passed to `civil_now` (empty ⇒ system-local).
    tz: String,
}

impl MonthlySchedule {
    /// Build a monthly schedule from target minutes-of-day, target days-of-month, the
    /// `last` flag, the ordinal-weekday targets, and a zone. `at`, `days`, and
    /// `ordinals` are sorted/de-duplicated here so the search is monotonic.
    pub fn new(
        at: Vec<u32>,
        days: Vec<u8>,
        last: bool,
        ordinals: Vec<OrdinalDay>,
        tz: String,
    ) -> Self {
        let at = sorted_unique(at);
        let days = sorted_unique(days);
        let ordinals = sorted_unique(ordinals);
        Self {
            at,
            days,
            last,
            ordinals,
            tz,
        }
    }

    /// The whole-minute gap from `now` to the soonest run instant, or `None` when no
    /// day is reachable in the [`SEARCH_MONTHS`] horizon.
    ///
    /// Walks forward **month by month**: for each month it resolves that month's real
    /// run days ([`Self::run_days`]), then for each run day (ascending) × each `at`
    /// (ascending) computes the whole-minute gap via a serial day-number and takes the
    /// **first candidate strictly after now** (edge-skipping a target exactly at `now`,
    /// matching daily's `t > day_minutes`). A month lacking a configured day is simply
    /// skipped — no clamp, no shift (ADR-0048).
    fn next_minutes(&self, now: &CivilTime) -> Option<u32> {
        let now_serial = days_from_civil(now.year, now.month, now.day);
        let now_minutes = i64::from(now.minutes_of_day());
        for offset in 0..SEARCH_MONTHS {
            let (year, month) = advance_month(now.year, now.month, offset);
            for day in self.run_days(year, month) {
                let target_serial = days_from_civil(year, month, day);
                for &at in &self.at {
                    // Whole minutes from `now` to this candidate instant. Day loop is
                    // ascending and `at` is ascending, so the first strictly-positive
                    // gap is the soonest run instant.
                    let gap = (target_serial - now_serial) * 1440 + i64::from(at) - now_minutes;
                    if gap > 0 {
                        return Some(gap as u32);
                    }
                }
            }
        }
        None
    }

    /// The **union** of this schedule's run days in `(year, month)`, ascending and
    /// de-duplicated: the numerics that exist this month, the real last day when `last`,
    /// and each ordinal weekday that occurs (ADR-0054). A numeric or ordinal that does
    /// not occur simply contributes nothing — no clamp, no shift — so `day 31` skips
    /// February and `fifth-mon` skips a month with only four Mondays.
    ///
    /// The de-duplication is the union's: `day 1 first-mon` on a month whose 1st *is* a
    /// Monday yields a single `1`, so the schedule runs once, not twice.
    fn run_days(&self, year: i32, month: u8) -> Vec<u8> {
        let dim = days_in_month(year, month);
        let mut run_days: Vec<u8> = self.days.iter().copied().filter(|&d| d <= dim).collect();
        if self.last {
            run_days.push(dim);
        }
        run_days.extend(
            self.ordinals
                .iter()
                .filter_map(|od| resolve_ordinal(year, month, *od)),
        );
        run_days.sort_unstable();
        run_days.dedup();
        run_days
    }
}

/// The Monday-first `0..=6` weekday index of the **1st** of `(year, month)`. The
/// 1970-01-01 epoch [`days_from_civil`] counts from was a **Thursday** (index 3), so the
/// index is `(serial + 3) mod 7`; `rem_euclid` keeps pre-epoch dates correct.
fn weekday_of_first(year: i32, month: u8) -> u8 {
    (days_from_civil(year, month, 1) + 3).rem_euclid(7) as u8
}

/// The day-of-month an [`OrdinalDay`] resolves to in `(year, month)`, or `None` when
/// that month has no such occurrence — the `Nth::Fifth` overshoot over a named weekday
/// (ADR-0054).
///
/// The month's days are walked once, kept when they match the target, and indexed by the
/// ordinal. This **subsumes** the closed form it replaces (ADR-0078): for a named weekday
/// the kept sequence is exactly `first, first+7, first+14, …` with
/// `first = 1 + ((wd - weekday_of_1st) mod 7)`, so every result is unchanged — while a
/// [`DayTarget::Business`] target, whose five residues no single-residue arithmetic can
/// express, falls out of the same walk. `Nth::Last` takes the sequence's final element,
/// so it always resolves; a class target always resolves at every ordinal, since even a
/// 28-day month holds exactly 20 business days.
///
/// The cost is O(31) per ordinal per month rather than O(1), inside a walk that is
/// already O(days × `at` × [`SEARCH_MONTHS`]).
fn resolve_ordinal(year: i32, month: u8, od: OrdinalDay) -> Option<u8> {
    let dim = days_in_month(year, month);
    let first_wd = weekday_of_first(year, month);
    // `first_wd <= 6` and `day <= 31`, so the sum stays well inside `u8`.
    let mut hits = (1..=dim).filter(|&day| {
        let wd = (first_wd + day - 1) % 7;
        match od.target {
            // `Weekday::index()` is Monday-first, which is why the class is `< 5`.
            DayTarget::Named(w) => wd == w.index(),
            DayTarget::Business => wd < 5,
        }
    });
    match od.nth {
        Nth::First => hits.next(),
        Nth::Second => hits.nth(1),
        Nth::Third => hits.nth(2),
        Nth::Fourth => hits.nth(3),
        Nth::Fifth => hits.nth(4),
        // `next_back`, not `last`: the range is double-ended, so the final match is
        // found by walking back from the month's end rather than to it.
        Nth::Last => hits.next_back(),
    }
}

/// The `(year, month)` reached by advancing `(year, month)` forward by `offset`
/// months (month is `1..=12`), rolling the year over as needed.
fn advance_month(year: i32, month: u8, offset: u32) -> (i32, u8) {
    let zero_based = u32::from(month - 1) + offset;
    let year = year + (zero_based / 12) as i32;
    let month = (zero_based % 12) as u8 + 1;
    (year, month)
}

/// The number of days in `month` of `year` (`1..=12`), accounting for leap Februaries.
fn days_in_month(year: i32, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 30, // unreachable (month is validated 1..=12); defensive.
    }
}

/// The proleptic-Gregorian leap-year rule: divisible by 4, except centuries not
/// divisible by 400.
fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

/// A serial day number for a proleptic-Gregorian date (Howard Hinnant's
/// `days_from_civil`; standard, no external crate). Days are counted from the
/// 1970-01-01 epoch, but the schedule only ever uses **differences**, so the epoch is
/// immaterial — what matters is that consecutive civil days differ by exactly one.
pub(crate) fn days_from_civil(year: i32, month: u8, day: u8) -> i64 {
    let month = i64::from(month);
    let day = i64::from(day);
    // Shift the year so March is the first month (leap day lands at the year's end).
    let y = i64::from(year) - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400; // year of era, [0, 399]
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // day of era, [0, 146096]
    era * 146097 + doe - 719468
}

/// A globally monotonic **absolute minute-serial** for a civil instant: the serial
/// day-number ([`days_from_civil`]) times [`MINUTES_PER_DAY`] plus the minute-of-day.
///
/// Because consecutive civil minutes differ by exactly one and `days_from_civil`
/// increases by exactly one per civil day (across month and year rollovers), this is
/// a total order on run instants — the key the `drive` loop's last-run ratchet
/// compares to suppress a rerun after a backward wall-clock jump (ADR-0016 §9).
pub(crate) fn instant_serial(t: &CivilTime) -> i64 {
    days_from_civil(t.year, t.month, t.day) * i64::from(MINUTES_PER_DAY)
        + i64::from(t.minutes_of_day())
}

/// The [`instant_serial`] a **reaching** wait lands on, derived from `now` and the
/// [`NextRun`] gap rather than assuming "+1 minute", so it stays correct if the
/// reaching cap ever changes.
///
/// A reaching wait ends on a minute boundary `gap` seconds ahead of `now`; adding the
/// `seconds_into_minute` already elapsed and dividing by 60 recovers the whole minutes
/// from `now`'s minute to that boundary. Meaningful **only** when `next.reached` — the
/// loop consults it solely on a reaching step; on a capped drift step the value is not
/// a real run instant and is ignored.
pub(crate) fn run_instant(now: &CivilTime, next: &NextRun) -> i64 {
    target_instant(now, next.gap)
}

/// The [`instant_serial`] a gap of `until` from `now` lands on.
///
/// The arithmetic [`run_instant`] delegates to, named separately because the drive loop
/// also needs the serial of the **uncapped** target — the instant it is really waiting
/// for, which has no [`NextRun`] to hand. Sharing one derivation is what keeps the
/// capped-and-reaching key and the uncapped one from drifting apart.
pub(crate) fn target_instant(now: &CivilTime, until: Duration) -> i64 {
    let minutes_ahead = (until.as_secs() + u64::from(now.seconds_into_minute())) / 60;
    instant_serial(now) + minutes_ahead as i64
}

/// The whole-minute gap from `now` to the next allowed-day slot the shared day-stepping
/// search finds, or `None` when no slot falls inside `horizon` days.
///
/// `pick(day_minutes, same_day)` returns the soonest run minute-of-day on a candidate
/// day: on the first (same) day it must be strictly after the current minute
/// (`same_day == true`), on later days any target qualifies (`same_day == false`). The
/// walk steps weekday by weekday up to `horizon` days, skipping disallowed weekdays. The
/// returned gap is always
/// `>= 1` whole minute (the same-day pick is strictly after `now`), so a caller's
/// seconds-into-minute subtraction never underflows.
fn next_minutes_over_days(
    now: &CivilTime,
    days: &[Weekday],
    horizon: u32,
    pick: impl Fn(u32, bool) -> Option<u32>,
) -> Option<u32> {
    let now_minutes = now.minutes_of_day();
    let mut weekday = now.weekday;
    for offset in 0..horizon {
        let same_day = offset == 0;
        if days.contains(&weekday) {
            if let Some(target) = pick(now_minutes, same_day) {
                // Minutes from the start of `now`'s day to the target on the
                // candidate day. On a later day, add a full day per offset and
                // measure from midnight; on the same day, target > now_minutes.
                let target_abs = offset * MINUTES_PER_DAY + target;
                let now_abs = now_minutes;
                return Some(target_abs.saturating_sub(now_abs));
            }
        }
        weekday = weekday.succ();
    }
    None
}

/// The **uncapped** remaining [`Duration`] to a run instant `whole_minutes` whole
/// minutes past the start of `now`'s minute, netting out the `seconds_into_minute`
/// already elapsed. Callers pass a `whole_minutes >= 1` (every schedule search skips the
/// current minute), so `whole_minutes * 60 > seconds_into_minute` and the result is at
/// least one second — never zero, never an underflow. This is the dashboard's true target
/// (ADR-0070 §2), the uncapped sibling of [`gap_to_minute_boundary`]'s capped `NextRun`.
fn whole_minutes_to_duration(whole_minutes: u32, seconds_into_minute: u32) -> Duration {
    Duration::from_secs(u64::from(whole_minutes) * 60 - u64::from(seconds_into_minute))
}

/// Turn a whole-minute gap plus the seconds already elapsed into the current minute
/// into a [`NextRun`], capping the wait at [`MAX_WAIT`].
///
/// The target lands on a minute boundary, so the true remaining is
/// `whole_minutes*60 - seconds_into_now_minute`. When that fits inside [`MAX_WAIT`]
/// the wait **reaches** the target (`reached = true`); when it is longer, the wait is
/// a capped, non-reaching drift-recheck step (`reached = false`) and the loop
/// recomputes after waking. A zero true-remaining (we are already on the boundary) is
/// a capped, non-reaching re-poll so the loop never busy-loops nor double-runs.
fn gap_to_minute_boundary(whole_minutes: u32, seconds_into_minute: u32) -> NextRun {
    let total_secs = u64::from(whole_minutes) * 60;
    let elapsed = u64::from(seconds_into_minute);
    let remaining = total_secs.saturating_sub(elapsed);
    let cap = MAX_WAIT.as_secs();
    if remaining == 0 || remaining > cap {
        // Already at/just past the boundary (re-poll, do not run), or still far (take
        // one capped step toward it without running).
        NextRun {
            gap: MAX_WAIT,
            reached: false,
        }
    } else {
        // The target is within one wait: this wait reaches it.
        NextRun {
            gap: Duration::from_secs(remaining),
            reached: true,
        }
    }
}

/// Sort and de-duplicate a target list, keeping the schedule search monotonic.
fn sorted_unique<T: Ord>(mut v: Vec<T>) -> Vec<T> {
    v.sort_unstable();
    v.dedup();
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wallclock::Weekday;

    /// Build a `CivilTime` for tests at a given weekday + h:m:s (date fields are
    /// arbitrary; the arithmetic reads only minute-of-day, seconds, and weekday).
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

    /// A `CivilTime` at a given calendar date + h:m:s. The weekday is arbitrary (the
    /// monthly arithmetic reads only the date and time-of-day, never the weekday).
    fn civ_on(year: i32, month: u8, day: u8, hour: u8, minute: u8, second: u8) -> CivilTime {
        CivilTime {
            year,
            month,
            day,
            hour,
            minute,
            second,
            weekday: Weekday::Mon,
        }
    }

    /// A capped, non-reaching drift step (the far-target / no-slot result).
    fn capped() -> NextRun {
        NextRun {
            gap: MAX_WAIT,
            reached: false,
        }
    }

    /// A reaching wait of exactly `secs`.
    fn reaching(secs: u64) -> NextRun {
        NextRun {
            gap: Duration::from_secs(secs),
            reached: true,
        }
    }

    fn daily(targets: &[u32], days: &[Weekday]) -> Schedule {
        Schedule::Daily(DailySchedule::new(
            targets.to_vec(),
            days.to_vec(),
            String::new(),
        ))
    }

    fn hourly(minutes: &[u8], window: Option<(u32, u32)>, days: &[Weekday]) -> Schedule {
        Schedule::Hourly(HourlySchedule::new(
            minutes.to_vec(),
            window,
            days.to_vec(),
            String::new(),
        ))
    }

    fn monthly(at: &[u32], days: &[u8], last: bool, ordinals: &[OrdinalDay]) -> Schedule {
        Schedule::Monthly(MonthlySchedule::new(
            at.to_vec(),
            days.to_vec(),
            last,
            ordinals.to_vec(),
            String::new(),
        ))
    }

    /// Shorthand for an ordinal-weekday target over one named weekday.
    fn od(nth: Nth, weekday: Weekday) -> OrdinalDay {
        OrdinalDay {
            nth,
            target: DayTarget::Named(weekday),
        }
    }

    /// Shorthand for an ordinal target over the Mon–Fri class (`first-weekday`).
    fn od_class(nth: Nth) -> OrdinalDay {
        OrdinalDay {
            nth,
            target: DayTarget::Business,
        }
    }

    /// One schedule read at one instant: the label, the schedule, now, the capped
    /// `next_gap` the drive loop waits, and the uncapped `next_in` (in seconds) the
    /// `Next` column shows (ADR-0070). `next_in` is what pins *which* target the search
    /// picked: a capped step alone cannot tell a target 2h out from one a week out.
    type Row = (&'static str, Schedule, CivilTime, NextRun, Option<u64>);

    #[track_caller]
    fn assert_rows(rows: Vec<Row>) {
        for (label, sched, now, gap, next_in) in rows {
            assert_eq!(
                (sched.next_gap(&now), sched.next_in(&now)),
                (gap, next_in.map(Duration::from_secs)),
                "{label}"
            );
        }
    }

    /// A target under the 60s cap is a reaching wait with the seconds into the minute
    /// subtracted; anything further is a capped drift step. A target at exactly now's
    /// minute is edge-skipped. The search wraps to the next allowed day, an empty day
    /// set means every day, and the targets are sorted, so the nearest one wins.
    #[test]
    fn daily_next_gap() {
        use Weekday::{Mon, Tue};
        let all = Weekday::ALL;
        assert_rows(vec![
            (
                "later today",
                daily(&[540, 810, 1020], &all),
                civ(Mon, 10, 0, 0),
                capped(),
                Some(3 * 3600 + 1800),
            ),
            (
                "imminent",
                daily(&[780], &all),
                civ(Mon, 12, 59, 30),
                reaching(30),
                Some(30),
            ),
            (
                "seconds subtracted, over the cap",
                daily(&[780], &all),
                civ(Mon, 12, 58, 15),
                capped(),
                Some(105),
            ),
            (
                "seconds subtracted, under the cap",
                daily(&[780], &all),
                civ(Mon, 12, 59, 15),
                reaching(45),
                Some(45),
            ),
            (
                "wraps to the next allowed day",
                daily(&[1], &[Tue]),
                civ(Mon, 23, 59, 30),
                capped(),
                Some(90),
            ),
            (
                "nothing left today",
                daily(&[540], &all),
                civ(Mon, 10, 0, 0),
                capped(),
                Some(23 * 3600),
            ),
            (
                "the target at now is edge-skipped",
                daily(&[540, 1020], &all),
                civ(Mon, 9, 0, 0),
                capped(),
                Some(8 * 3600),
            ),
            (
                "edge-skipped with none later today",
                daily(&[540], &all),
                civ(Mon, 9, 0, 0),
                capped(),
                Some(24 * 3600),
            ),
            (
                "no days is every day",
                daily(&[780], &[]),
                civ(Tue, 12, 59, 30),
                reaching(30),
                Some(30),
            ),
            (
                "targets sorted",
                daily(&[780, 540, 780, 540], &all),
                civ(Mon, 8, 59, 30),
                reaching(30),
                Some(30),
            ),
            // The card's decisive case: `daily 03:00` at 22:29 is a 60s drift step to the
            // loop and 4h31m to the column.
            (
                "far target",
                daily(&[180], &all),
                civ(Mon, 22, 29, 0),
                capped(),
                Some(16_260),
            ),
        ]);
        let tz = DailySchedule::new(vec![540], all.to_vec(), "America/Chicago".into());
        assert_eq!(Schedule::Daily(tz).tz(), "America/Chicago");
    }

    /// Each listed minute of every hour in the window `[start, end)` on an allowed day,
    /// with the same cap, edge-skip and sorting as daily.
    #[test]
    fn hourly_next_gap() {
        use Weekday::{Mon, Tue};
        let all = Weekday::ALL;
        assert_rows(vec![
            (
                "this hour",
                hourly(&[15, 45], None, &all),
                civ(Mon, 10, 10, 30),
                capped(),
                Some(270),
            ),
            (
                "rolls to the next hour",
                hourly(&[15], None, &all),
                civ(Mon, 10, 20, 0),
                capped(),
                Some(55 * 60),
            ),
            (
                "outside the window",
                hourly(&[15], Some((480, 1200)), &all),
                civ(Mon, 20, 10, 0),
                capped(),
                Some(3 * 3600 + 50 * 60 + 8 * 3600 + 15 * 60),
            ),
            (
                "the window start is inclusive",
                hourly(&[0], Some((480, 540)), &all),
                civ(Mon, 7, 59, 30),
                reaching(30),
                Some(30),
            ),
            (
                "the window end is exclusive",
                hourly(&[0], Some((480, 540)), &all),
                civ(Mon, 8, 0, 0),
                capped(),
                Some(24 * 3600),
            ),
            (
                "imminent",
                hourly(&[0], None, &all),
                civ(Mon, 10, 59, 30),
                reaching(30),
                Some(30),
            ),
            (
                "edge-skipped",
                hourly(&[0], None, &all),
                civ(Mon, 10, 0, 0),
                capped(),
                Some(3600),
            ),
            (
                "a disallowed weekday",
                hourly(&[15], None, &[Tue]),
                civ(Mon, 10, 0, 0),
                capped(),
                Some(14 * 3600 + 15 * 60),
            ),
            (
                "minutes sorted",
                hourly(&[45, 15, 45], None, &all),
                civ(Mon, 10, 14, 30),
                reaching(30),
                Some(30),
            ),
            (
                "no window is every hour",
                hourly(&[30], None, &all),
                civ(Mon, 23, 29, 30),
                reaching(30),
                Some(30),
            ),
        ]);
        let tz = HourlySchedule::new(vec![15], None, all.to_vec(), "UTC".into());
        assert_eq!(Schedule::Hourly(tz).tz(), "UTC");
    }

    /// The union of the numeric days, `last` and the ordinals (ADR-0054, ADR-0078), each
    /// at every `at` time, crossing month and year boundaries through the serial
    /// day-number arithmetic. A day the month lacks (the 31st, a fifth Monday) is skipped,
    /// never clamped; `last` is each month's real last day. A degenerate empty day set
    /// finds nothing and degrades to a capped re-poll with no countdown.
    #[test]
    fn monthly_next_gap() {
        use Nth::{Fifth, First, Fourth, Last};
        use Weekday::{Fri, Mon, Sun, Thu, Wed};
        const DAY: u64 = 86_400;
        let union = || monthly(&[540], &[1], true, &[od(First, Mon), od(Last, Fri)]);
        assert_rows(vec![
            (
                "a configured day",
                monthly(&[540], &[1, 15], false, &[]),
                civ_on(2026, 1, 15, 8, 59, 30),
                reaching(30),
                Some(30),
            ),
            (
                "edge-skipped",
                monthly(&[540], &[15], false, &[]),
                civ_on(2026, 1, 15, 9, 0, 0),
                capped(),
                Some(31 * DAY),
            ),
            (
                "the next at the same day",
                monthly(&[540, 1020], &[15], false, &[]),
                civ_on(2026, 1, 15, 16, 59, 30),
                reaching(30),
                Some(30),
            ),
            (
                "rolls into the next month",
                monthly(&[0], &[1], false, &[]),
                civ_on(2026, 1, 31, 23, 59, 30),
                reaching(30),
                Some(30),
            ),
            (
                "rolls into the next year",
                monthly(&[0], &[1], false, &[]),
                civ_on(2026, 12, 31, 23, 59, 30),
                reaching(30),
                Some(30),
            ),
            (
                "day 31 in a 31-day month",
                monthly(&[540], &[31], false, &[]),
                civ_on(2026, 1, 31, 8, 59, 30),
                reaching(30),
                Some(30),
            ),
            (
                "day 31 skips February",
                monthly(&[540], &[31], false, &[]),
                civ_on(2026, 2, 28, 8, 59, 30),
                capped(),
                Some(31 * DAY + 30),
            ),
            (
                "last, a non-leap February",
                monthly(&[540], &[], true, &[]),
                civ_on(2026, 2, 28, 8, 59, 30),
                reaching(30),
                Some(30),
            ),
            (
                "last, a leap February",
                monthly(&[540], &[], true, &[]),
                civ_on(2024, 2, 29, 8, 59, 30),
                reaching(30),
                Some(30),
            ),
            (
                "last, April",
                monthly(&[540], &[], true, &[]),
                civ_on(2026, 4, 30, 8, 59, 30),
                reaching(30),
                Some(30),
            ),
            (
                "no reachable day",
                monthly(&[540], &[], false, &[]),
                civ_on(2026, 1, 15, 10, 0, 0),
                capped(),
                None,
            ),
            (
                "at and days sorted",
                monthly(&[540, 120, 540], &[15, 1, 15], false, &[]),
                civ_on(2026, 1, 1, 1, 59, 30),
                reaching(30),
                Some(30),
            ),
            (
                "the union: day 1 and first-mon",
                union(),
                civ_on(2026, 6, 1, 8, 59, 30),
                reaching(30),
                Some(30),
            ),
            (
                "the union: last-fri",
                union(),
                civ_on(2026, 6, 26, 8, 59, 30),
                reaching(30),
                Some(30),
            ),
            (
                "the union: last",
                union(),
                civ_on(2026, 6, 30, 8, 59, 30),
                reaching(30),
                Some(30),
            ),
            (
                "outside the union",
                union(),
                civ_on(2026, 6, 2, 8, 59, 30),
                capped(),
                Some(24 * DAY + 30),
            ),
            // April 2026 begins on a Wednesday: its Mondays are 6/13/20/27.
            (
                "fourth-mon",
                monthly(&[540], &[], false, &[od(Fourth, Mon)]),
                civ_on(2026, 4, 27, 8, 59, 30),
                reaching(30),
                Some(30),
            ),
            (
                "last-mon",
                monthly(&[540], &[], false, &[od(Last, Mon)]),
                civ_on(2026, 4, 27, 8, 59, 30),
                reaching(30),
                Some(30),
            ),
            (
                "no fifth-mon in April",
                monthly(&[540], &[], false, &[od(Fifth, Mon)]),
                civ_on(2026, 4, 27, 8, 59, 30),
                capped(),
                Some(63 * DAY + 30),
            ),
            // A non-leap February starting on a Monday: `last-mon == fourth-mon`.
            (
                "last-mon is fourth-mon",
                monthly(&[540], &[], false, &[od(Last, Mon)]),
                civ_on(2027, 2, 22, 8, 59, 30),
                reaching(30),
                Some(30),
            ),
            (
                "no fifth-mon in February",
                monthly(&[540], &[], false, &[od(Fifth, Mon)]),
                civ_on(2027, 2, 22, 8, 59, 30),
                capped(),
                Some(35 * DAY + 30),
            ),
            (
                "fifth-thu in a leap February",
                monthly(&[540], &[], false, &[od(Fifth, Thu)]),
                civ_on(2024, 2, 29, 8, 59, 30),
                reaching(30),
                Some(30),
            ),
            (
                "fifth-sun in a 31-day May",
                monthly(&[540], &[], false, &[od(Fifth, Sun)]),
                civ_on(2026, 5, 31, 8, 59, 30),
                reaching(30),
                Some(30),
            ),
            // The `SEARCH_MONTHS` blind window, pinned as documented behaviour: fifth
            // Fridays run 2026-01-30 → 2026-05-29, and the run month burns offset 0, so the
            // rest of January has no countdown. The run is not lost: from February the
            // target sits at offset 3.
            (
                "fifth-fri, just past the run",
                monthly(&[540], &[], false, &[od(Fifth, Fri)]),
                civ_on(2026, 1, 30, 9, 0, 30),
                capped(),
                None,
            ),
            (
                "fifth-fri, late in the run month",
                monthly(&[540], &[], false, &[od(Fifth, Fri)]),
                civ_on(2026, 1, 31, 23, 59, 0),
                capped(),
                None,
            ),
            (
                "fifth-fri, back in range",
                monthly(&[540], &[], false, &[od(Fifth, Fri)]),
                civ_on(2026, 2, 1, 0, 0, 0),
                capped(),
                Some(117 * DAY + 9 * 3600),
            ),
            // Jul 1 2026 is a Wednesday; Jan 1 2027 is a Friday.
            (
                "an ordinal rolls into the next month",
                monthly(&[0], &[], false, &[od(First, Wed)]),
                civ_on(2026, 6, 30, 23, 59, 30),
                reaching(30),
                Some(30),
            ),
            (
                "an ordinal rolls into the next year",
                monthly(&[0], &[], false, &[od(First, Fri)]),
                civ_on(2026, 12, 31, 23, 59, 30),
                reaching(30),
                Some(30),
            ),
            // Aug 2026 opens on a Saturday: `first-weekday` is the 3rd, not the 1st.
            (
                "first-weekday",
                monthly(&[540], &[], false, &[od_class(First)]),
                civ_on(2026, 8, 3, 8, 59, 30),
                reaching(30),
                Some(30),
            ),
            (
                "first-weekday skips a Saturday 1st",
                monthly(&[540], &[], false, &[od_class(First)]),
                civ_on(2026, 8, 1, 8, 59, 30),
                capped(),
                Some(2 * DAY + 30),
            ),
            // May 2026 ends on a Sunday, June 2026 on a Tuesday.
            (
                "last-weekday, May",
                monthly(&[540], &[], false, &[od_class(Last)]),
                civ_on(2026, 5, 29, 8, 59, 30),
                reaching(30),
                Some(30),
            ),
            (
                "last-weekday, June",
                monthly(&[540], &[], false, &[od_class(Last)]),
                civ_on(2026, 6, 30, 8, 59, 30),
                reaching(30),
                Some(30),
            ),
            (
                "last-weekday skips a Sunday 31st",
                monthly(&[540], &[], false, &[od_class(Last)]),
                civ_on(2026, 5, 31, 8, 59, 30),
                capped(),
                Some(30 * DAY + 30),
            ),
        ]);
        let tz = MonthlySchedule::new(
            vec![540],
            vec![1],
            false,
            Vec::new(),
            "Pacific/Auckland".into(),
        );
        assert_eq!(Schedule::Monthly(tz).tz(), "Pacific/Auckland");
    }

    /// Ordinals resolved against real months, one row per (year, month, ordinal) → day.
    /// 2026 starts a month on each weekday, so `first-<weekday>` resolves to the 1st for
    /// every residue (and before the epoch: 1969-01-01 was a Wednesday). A fifth exists
    /// only where the month holds one, and `last` is then the fifth. The Mon–Fri class
    /// walks the business days, whichever weekday the 1st falls on, and **never**
    /// overshoots (ADR-0078 §5.3): the shortest month is exactly 20 business days, so
    /// every class ordinal resolves in every month, swept over four years. A month's run
    /// days are the sorted union of its tokens, a day named three ways appearing once.
    #[test]
    fn resolve_ordinal_and_run_days() {
        use Nth::{Fifth, First, Fourth, Last, Second, Third};
        use Weekday::{Fri, Mon, Sat, Sun, Thu, Tue, Wed};
        let rows: &[(i32, u8, OrdinalDay, Option<u8>)] = &[
            (2026, 6, od(First, Mon), Some(1)),
            (2026, 9, od(First, Tue), Some(1)),
            (2026, 4, od(First, Wed), Some(1)),
            (2026, 1, od(First, Thu), Some(1)),
            (2026, 5, od(First, Fri), Some(1)),
            (2026, 8, od(First, Sat), Some(1)),
            (2026, 2, od(First, Sun), Some(1)),
            (1969, 1, od(First, Wed), Some(1)),
            (2026, 6, od(Second, Mon), Some(8)),
            (2026, 6, od(Third, Mon), Some(15)),
            (2026, 6, od(Fourth, Mon), Some(22)),
            (2026, 6, od(Fifth, Mon), Some(29)),
            (2026, 6, od(Last, Mon), Some(29)),
            (2027, 2, od(Fourth, Mon), Some(22)),
            (2027, 2, od(Last, Mon), Some(22)),
            (2027, 2, od(Fifth, Mon), None),
            (2024, 2, od(Fifth, Thu), Some(29)),
            (2024, 2, od(Last, Thu), Some(29)),
            (2024, 2, od(Fifth, Fri), None),
            (2026, 5, od(Fifth, Sun), Some(31)),
            (2026, 5, od(Last, Sun), Some(31)),
            (2026, 5, od(Last, Fri), Some(29)),
            (2026, 6, od(Last, Fri), Some(26)),
            (2026, 8, od_class(First), Some(3)),
            (2026, 11, od_class(First), Some(2)),
            (2026, 6, od_class(First), Some(1)),
            (2026, 8, od_class(Second), Some(4)),
            (2026, 8, od_class(Third), Some(5)),
            (2026, 8, od_class(Fourth), Some(6)),
            (2026, 8, od_class(Fifth), Some(7)),
            (2026, 8, od_class(Last), Some(31)),
            (2026, 6, od_class(Fifth), Some(5)),
            (2026, 5, od_class(Last), Some(29)),
            (2026, 6, od_class(Last), Some(30)),
            (2027, 2, od_class(Fifth), Some(5)),
            (2027, 2, od_class(Last), Some(26)),
        ];
        for &(year, month, ordinal, expected) in rows {
            assert_eq!(
                resolve_ordinal(year, month, ordinal),
                expected,
                "{ordinal:?} of {year}-{month:02}"
            );
        }

        for year in 2024..=2027 {
            for month in 1..=12u8 {
                for nth in [First, Second, Third, Fourth, Fifth, Last] {
                    let day = resolve_ordinal(year, month, od_class(nth))
                        .unwrap_or_else(|| panic!("{nth:?}-weekday of {year}-{month:02}"));
                    assert!(
                        day <= days_in_month(year, month),
                        "{nth:?}-weekday of {year}-{month:02} is {day}"
                    );
                }
                // At worst the month opens on a Saturday and its business days start on
                // the 3rd, so the fifth is never later than the 7th.
                assert!(resolve_ordinal(year, month, od_class(Fifth)) <= Some(7));
            }
        }

        let run_days = |days: &[u8], last, ordinals: &[OrdinalDay], month| {
            MonthlySchedule::new(
                vec![540],
                days.to_vec(),
                last,
                ordinals.to_vec(),
                String::new(),
            )
            .run_days(2026, month)
        };
        assert_eq!(
            run_days(&[1], true, &[od(First, Mon), od(Last, Fri)], 6),
            [1, 26, 30]
        );
        assert_eq!(run_days(&[], false, &[od_class(First)], 8), [3]);
        assert_eq!(
            run_days(&[1], false, &[od(First, Mon), od_class(First)], 6),
            [1]
        );
    }

    #[test]
    fn target_instant_agrees_with_run_instant_and_names_an_uncapped_target() {
        // `run_instant` delegates to `target_instant`, so on a **reaching** gap the two
        // must be the same serial — asserted as parity off the shared derivation rather
        // than two hand-written expectations. The uncapped half is what the drive loop
        // actually needs: on a far target `next_gap` answers a 60s drift step, and only
        // `next_in`'s uncapped remaining names the instant the loop is really waiting for.

        // Reaching: the ratchet's key is the true run instant (ADR-0016 §9), not an
        // off-by-a-day approximation, across a day and a month rollover.
        let reaching_rows = [
            (
                daily(&[780], &Weekday::ALL),
                civ(Weekday::Mon, 12, 59, 30),
                civ(Weekday::Mon, 13, 0, 0),
            ),
            (
                daily(&[0], &Weekday::ALL),
                civ_on(2026, 6, 24, 23, 59, 30),
                civ_on(2026, 6, 25, 0, 0, 0),
            ),
            (
                monthly(&[0], &[1], false, &[]),
                civ_on(2026, 1, 31, 23, 59, 30),
                civ_on(2026, 2, 1, 0, 0, 0),
            ),
        ];
        for (sched, now, target) in reaching_rows {
            let next = sched.next_gap(&now);
            assert!(next.reached, "{now:?}");
            assert_eq!(run_instant(&now, &next), instant_serial(&target), "{now:?}");
            assert_eq!(target_instant(&now, next.gap), run_instant(&now, &next));
        }

        // Capped and cross-midnight: Mon 23:00 with a 02:00 target. The gap is a 60s
        // drift step, so `run_instant` names a minute that is not a run instant at
        // all; the uncapped `next_in` lands on tomorrow's 02:00.
        let overnight = daily(&[120], &Weekday::ALL);
        let now = civ_on(2026, 6, 22, 23, 0, 0);
        let next = overnight.next_gap(&now);
        assert!(!next.reached, "the 3h target is a capped drift step");
        let until = overnight.next_in(&now).expect("a reachable slot");
        assert_eq!(
            target_instant(&now, until),
            instant_serial(&civ_on(2026, 6, 23, 2, 0, 0)),
        );
        assert_ne!(
            target_instant(&now, until),
            run_instant(&now, &next),
            "the capped step's serial is not the true target — the reason both exist",
        );

        // Cross-month, capped: Jan 31 23:00 with a 02:00 target on the 1st.
        let now = civ_on(2026, 1, 31, 23, 0, 0);
        let until = monthly(&[120], &[1], false, &[])
            .next_in(&now)
            .expect("a reachable slot");
        assert_eq!(
            target_instant(&now, until),
            instant_serial(&civ_on(2026, 2, 1, 2, 0, 0)),
        );

        // A partial minute already elapsed still lands on the target minute boundary.
        let now = civ_on(2026, 6, 22, 23, 0, 47);
        let until = overnight.next_in(&now).expect("a reachable slot");
        assert_eq!(
            target_instant(&now, until),
            instant_serial(&civ_on(2026, 6, 23, 2, 0, 0)),
        );
    }

    #[test]
    fn instant_serial_is_strictly_monotonic_across_day_and_month() {
        // Consecutive minutes increase by one.
        assert_eq!(
            instant_serial(&civ(Weekday::Mon, 10, 1, 0))
                - instant_serial(&civ(Weekday::Mon, 10, 0, 0)),
            1
        );
        // The last minute of a day is exactly one before midnight of the next day.
        assert_eq!(
            instant_serial(&civ_on(2026, 6, 25, 0, 0, 0))
                - instant_serial(&civ_on(2026, 6, 24, 23, 59, 0)),
            1
        );
        // Month rollover (Jan 31 → Feb 1) and year rollover (Dec 31 → Jan 1) stay
        // strictly increasing, so the ratchet orders instants across every boundary.
        assert!(
            instant_serial(&civ_on(2026, 2, 1, 0, 0, 0))
                > instant_serial(&civ_on(2026, 1, 31, 23, 59, 0))
        );
        assert!(
            instant_serial(&civ_on(2027, 1, 1, 0, 0, 0))
                > instant_serial(&civ_on(2026, 12, 31, 23, 59, 0))
        );
    }

    /// The boundary cases of the cap: a target on the current boundary re-polls (not
    /// reaching) rather than busy-loop, and exactly `MAX_WAIT` (one whole minute, 0s in)
    /// reaches, the case that tells a true target from a drift step. A search with no
    /// allowed day (which the constructors never build, but which must terminate) finds
    /// no slot: a capped re-poll and no target, never a fabricated `0` (ADR-0070 §4).
    #[test]
    fn next_in_is_the_uncapped_target_next_gap_caps() {
        assert_eq!(gap_to_minute_boundary(0, 0), capped());
        assert_eq!(gap_to_minute_boundary(1, 0), reaching(60));
        assert_eq!(
            next_minutes_over_days(&civ(Weekday::Mon, 10, 0, 0), &[], SEARCH_DAYS, |_, _| {
                Some(0)
            }),
            None
        );
    }
}
