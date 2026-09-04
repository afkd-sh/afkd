//! Pure schedule arithmetic for the wall-clock triggers (`daily`/`hourly`/`monthly`)
//! and the shared no-overlap fire helper — all engine-side, all fakeable (ADR-0016
//! §2/§4/§5, ADR-0048).
//!
//! The arithmetic answers one question: given the configured `at`/`days`/`between`/
//! `day` settings and the current [`CivilTime`] (from the [`WallClock`] seam), how long
//! until the next firing instant? It returns a [`Duration`] gap the `drive` loop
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
//!   cannot push a fire far off its target. Picked at **60s** as a cheap recheck that
//!   keeps fire time accurate to within the recheck cadence.
//! - **DST lean.** The arithmetic compares civil minute-of-day against the target
//!   directly. A target skipped by spring-forward simply never matches that minute,
//!   so the day's first *real* minute that is `>=` the target fires once; a target
//!   repeated by fall-back fires on the first occurrence and the edge-triggered loop
//!   (the fire advances "now" past it) does not refire it. This is the documented
//!   "fire once, on the first real occurrence" lean.
//!
//! [`WallClock`]: crate::wallclock::WallClock
//! [`Clock::wait`]: crate::clock::Clock::wait

use std::time::Duration;

use crate::wallclock::{CivilTime, Weekday};

/// The bound on a single [`Clock::wait`](crate::clock::Clock::wait) the wall-clock
/// triggers issue: over a longer gap the `drive` loop wakes at this cadence,
/// re-reads `civil_now`, and recomputes the remaining gap, so clock **drift** across a
/// long wait cannot accumulate past one recheck (ADR-0016 §9).
/// A minute is cheap (one extra `civil_now` per minute of idle) yet keeps fire time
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

/// The result of a next-fire computation: how long to wait, and whether that wait
/// **reaches the target** or is only a drift-absorbing recheck step (ADR-0016 §5/§9).
///
/// The `drive` loop waits `gap` on the monotonic clock; on a full elapse it fires
/// only when `reached` is true. A long gap yields `reached == false` and a capped
/// [`MAX_WAIT`] step, so the loop re-reads `civil_now` and recomputes without firing
/// until the final, target-reaching segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NextFire {
    /// How long to wait before the next clock read (capped at [`MAX_WAIT`]).
    pub gap: Duration,
    /// Whether waiting `gap` lands exactly on a firing instant (`true`) or is only a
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
/// month that has already fired — so that month burns offset 0 without yielding a
/// candidate:
///
/// - `day 31` only, `now = Jan 31` just past today's fire: Jan (offset 0) is behind and
///   Feb (offset 1) has no 31st, so the fire is Mar 31 — offset 2, comfortably inside.
/// - `fifth-<weekday>`: consecutive months holding a fifth given weekday are at most
///   **4** apart, so the same just-fired `now` puts the next fire at offset 4 — one past
///   this horizon. That is an accepted blind window, not a missed fire: the walk finds
///   nothing, so `next_gap` returns the capped non-reaching re-poll and `next_in` returns
///   `None` for the rest of the fire month. As soon as `now` rolls into the following
///   month the fire sits at offset 3, back in range, and the countdown resumes — the fire
///   still happens on time, only its uncapped countdown is briefly absent.
/// - A [`DayTarget::Business`] ordinal (ADR-0078) occurs in **every** month, so its next
///   fire is never past offset 1 and the horizon is not even tight for it.
///
/// A degenerate all-overshoot schedule with no `last` that reaches no real day in the
/// horizon degrades to the same capped re-poll, never an infinite loop.
const SEARCH_MONTHS: u32 = 4;

/// A validated `daily` schedule: fire at one or more wall-clock times of day, on an
/// allowed set of weekdays, in a named zone (ADR-0016 §3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DailySchedule {
    /// Target times of day, as minutes since midnight (`0..=1439`), sorted and
    /// de-duplicated. Always non-empty (a daily with no `at` is a config fault).
    targets: Vec<u32>,
    /// Allowed weekdays; a target only fires on a day in this set.
    days: Vec<Weekday>,
    /// The IANA zone name passed to `civil_now` (empty ⇒ system-local).
    tz: String,
}

/// A validated `hourly` schedule: fire at one or more minutes past each hour,
/// optionally only within an active window, on an allowed set of weekdays
/// (ADR-0016 §3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HourlySchedule {
    /// Target minutes past the hour (`0..=59`), sorted and de-duplicated. Always
    /// non-empty (an hourly with no `at` is a config fault).
    minutes: Vec<u8>,
    /// Optional active window `[start, end)` as minutes since midnight; `None` ⇒
    /// every hour all day. When set, a fire only counts if its minute-of-day is in
    /// the window.
    window: Option<(u32, u32)>,
    /// Allowed weekdays.
    days: Vec<Weekday>,
    /// The IANA zone name passed to `civil_now` (empty ⇒ system-local).
    tz: String,
}

/// Every weekday, Mon→Sun — the default `days` set when the config names none.
pub fn all_days() -> Vec<Weekday> {
    vec![
        Weekday::Mon,
        Weekday::Tue,
        Weekday::Wed,
        Weekday::Thu,
        Weekday::Fri,
        Weekday::Sat,
        Weekday::Sun,
    ]
}

impl DailySchedule {
    /// Build a daily schedule from target minutes-of-day, allowed days, and a zone.
    /// `targets` is sorted/de-duplicated here so the search is monotonic; `days`
    /// empty is treated as "every day".
    pub fn new(targets: Vec<u32>, days: Vec<Weekday>, tz: String) -> Self {
        let targets = sorted_unique_u32(targets);
        let days = if days.is_empty() { all_days() } else { days };
        Self { targets, days, tz }
    }

    /// The IANA zone name this schedule reads `civil_now` in.
    pub fn tz(&self) -> &str {
        &self.tz
    }

    /// The gap from `now` to the next firing instant.
    ///
    /// Searches forward from `now`: the soonest target *strictly after* now today
    /// on an allowed day, else the first target on the next allowed day, capped at a
    /// week-plus horizon. Edge-triggered: a target exactly at `now`'s minute is not
    /// re-fired (the loop already fired it and advanced past it), so the search asks
    /// for the next minute strictly greater than the current minute-of-day. Returns
    /// a capped, non-reaching step when the true gap exceeds [`MAX_WAIT`] or —
    /// defensively — when no slot is found in the horizon.
    pub(crate) fn next_gap(&self, now: &CivilTime) -> NextFire {
        next_gap_over_days(now, &self.days, SEARCH_DAYS, |day_minutes, same_day| {
            self.day_pick(day_minutes, same_day)
        })
    }

    /// The **uncapped** remaining to the next firing instant, or `None` when no slot is
    /// reachable in the horizon (a degenerate empty-day set). Shares the same forward
    /// search and `day_pick` predicate as [`Self::next_gap`], so the two never disagree
    /// about *when* — `next_gap` merely caps the same slot at [`MAX_WAIT`] for the drive
    /// loop's drift-recheck, while this returns the true 4h-out target the dashboard
    /// counts down (ADR-0070 §1).
    pub(crate) fn next_in(&self, now: &CivilTime) -> Option<Duration> {
        next_minutes_over_days(now, &self.days, SEARCH_DAYS, |day_minutes, same_day| {
            self.day_pick(day_minutes, same_day)
        })
        .map(|m| whole_minutes_to_duration(m, now.seconds_into_minute()))
    }

    /// The soonest firing minute-of-day on a candidate day: strictly after the current
    /// minute on the same day, any target on a later day. The single predicate
    /// [`Self::next_gap`] and [`Self::next_in`] share so they cannot drift.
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
        let minutes = sorted_unique_u8(minutes);
        let days = if days.is_empty() { all_days() } else { days };
        Self {
            minutes,
            window,
            days,
            tz,
        }
    }

    /// The IANA zone name this schedule reads `civil_now` in.
    pub fn tz(&self) -> &str {
        &self.tz
    }

    /// The gap from `now` to the next firing instant.
    ///
    /// Like [`DailySchedule::next_gap`], but the targets are the per-hour minutes
    /// expanded across every hour of the day, each kept only if it falls inside the
    /// active `between` window (when one is set). Edge-triggered: a fire exactly at
    /// `now` is skipped; the search asks for the next minute-of-day strictly greater
    /// than the current one.
    pub(crate) fn next_gap(&self, now: &CivilTime) -> NextFire {
        next_gap_over_days(now, &self.days, SEARCH_DAYS, |day_minutes, same_day| {
            self.day_pick(day_minutes, same_day)
        })
    }

    /// The **uncapped** remaining to the next firing instant, or `None` when no slot is
    /// reachable in the horizon. Shares the same search and `day_pick` predicate as
    /// [`Self::next_gap`] (see [`DailySchedule::next_in`]).
    pub(crate) fn next_in(&self, now: &CivilTime) -> Option<Duration> {
        next_minutes_over_days(now, &self.days, SEARCH_DAYS, |day_minutes, same_day| {
            self.day_pick(day_minutes, same_day)
        })
        .map(|m| whole_minutes_to_duration(m, now.seconds_into_minute()))
    }

    /// The soonest firing minute-of-day on a candidate day, drawn from the per-hour
    /// minutes expanded across the day and window-filtered: strictly after the current
    /// minute on the same day, any target on a later day. The single predicate
    /// [`Self::next_gap`] and [`Self::next_in`] share so they cannot drift.
    fn day_pick(&self, day_minutes: u32, same_day: bool) -> Option<u32> {
        self.day_targets()
            .into_iter()
            .find(|&t| if same_day { t > day_minutes } else { true })
    }

    /// The full set of firing minutes-of-day for one day: each `at` minute expanded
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
    /// fires, the end minute does not.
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

/// A validated `monthly` schedule: fire at one or more wall-clock times of day, on an
/// allowed set of days-of-month — numeric `1..=31`, an optional `last` (= each month's
/// real last day), and ordinal weekdays, over one named weekday (`first-mon`,
/// `last-fri`) or the Mon–Fri class (`first-weekday`, ADR-0078) — in a named zone
/// (ADR-0048, ADR-0054). The three kinds union into each month's firing set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonthlySchedule {
    /// Target times of day, minutes since midnight (`0..=1439`), sorted/de-duplicated.
    /// Always non-empty (a monthly with no `at` is a config fault).
    at: Vec<u32>,
    /// Numeric target days-of-month (`1..=31`), sorted/de-duplicated. May be empty when
    /// only `last`/`ordinals` are configured.
    days: Vec<u8>,
    /// Whether to also fire on each month's real last day (`day last`).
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
        let at = sorted_unique_u32(at);
        let days = sorted_unique_u8(days);
        let mut ordinals = ordinals;
        ordinals.sort_unstable();
        ordinals.dedup();
        Self {
            at,
            days,
            last,
            ordinals,
            tz,
        }
    }

    /// The IANA zone name this schedule reads `civil_now` in.
    pub fn tz(&self) -> &str {
        &self.tz
    }

    /// The gap from `now` to the next firing instant.
    ///
    /// Walks forward **month by month** over a bounded [`SEARCH_MONTHS`] horizon: for
    /// each month it resolves that month's real firing days ([`Self::fire_days`]), then
    /// for each firing day (ascending) × each `at` (ascending) computes the whole-minute
    /// gap via a serial day-number and takes the **first candidate strictly after now**
    /// (edge-skipping a target exactly at `now`, matching daily's `t > day_minutes`).
    /// A month lacking a configured day is simply skipped — no clamp, no shift
    /// (ADR-0048). Returns a capped, non-reaching step when the true gap exceeds
    /// [`MAX_WAIT`] or — defensively — when no day is reachable in the horizon.
    pub(crate) fn next_gap(&self, now: &CivilTime) -> NextFire {
        match self.next_minutes(now) {
            Some(m) => gap_to_minute_boundary(m, now.seconds_into_minute()),
            // No reachable day inside the horizon (a degenerate all-overshoot set with no
            // `last`): wait one capped step and re-evaluate rather than loop forever.
            None => NextFire {
                gap: MAX_WAIT,
                reached: false,
            },
        }
    }

    /// The **uncapped** remaining to the next firing instant, or `None` when no day is
    /// reachable in the [`SEARCH_MONTHS`] horizon. Shares the calendar month-walk of
    /// [`Self::next_gap`] via [`Self::next_minutes`], so the capped drive wait and this
    /// uncapped target agree on the same instant (ADR-0070 §1).
    pub(crate) fn next_in(&self, now: &CivilTime) -> Option<Duration> {
        self.next_minutes(now)
            .map(|m| whole_minutes_to_duration(m, now.seconds_into_minute()))
    }

    /// The whole-minute gap from `now` to the soonest firing instant, or `None` when no
    /// day is reachable in the horizon. The shared calendar walk both [`Self::next_gap`]
    /// (which caps it) and [`Self::next_in`] (which converts it uncapped) call, so the
    /// two cannot disagree about *when*.
    fn next_minutes(&self, now: &CivilTime) -> Option<u32> {
        let now_serial = days_from_civil(now.year, now.month, now.day);
        let now_minutes = i64::from(now.minutes_of_day());
        for offset in 0..SEARCH_MONTHS {
            let (year, month) = advance_month(now.year, now.month, offset);
            for day in self.fire_days(year, month) {
                let target_serial = days_from_civil(year, month, day);
                for &at in &self.at {
                    // Whole minutes from `now` to this candidate instant. Day loop is
                    // ascending and `at` is ascending, so the first strictly-positive
                    // gap is the soonest firing instant.
                    let gap = (target_serial - now_serial) * 1440 + i64::from(at) - now_minutes;
                    if gap > 0 {
                        return Some(gap as u32);
                    }
                }
            }
        }
        None
    }

    /// The **union** of this schedule's firing days in `(year, month)`, ascending and
    /// de-duplicated: the numerics that exist this month, the real last day when `last`,
    /// and each ordinal weekday that occurs (ADR-0054). A numeric or ordinal that does
    /// not occur simply contributes nothing — no clamp, no shift — so `day 31` skips
    /// February and `fifth-mon` skips a month with only four Mondays.
    ///
    /// The de-duplication is the union's: `day 1 first-mon` on a month whose 1st *is* a
    /// Monday yields a single `1`, so the schedule fires once, not twice.
    fn fire_days(&self, year: i32, month: u8) -> Vec<u8> {
        let dim = days_in_month(year, month);
        let mut fire_days: Vec<u8> = self.days.iter().copied().filter(|&d| d <= dim).collect();
        if self.last {
            fire_days.push(dim);
        }
        fire_days.extend(
            self.ordinals
                .iter()
                .filter_map(|od| resolve_ordinal(year, month, *od)),
        );
        fire_days.sort_unstable();
        fire_days.dedup();
        fire_days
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
fn days_from_civil(year: i32, month: u8, day: u8) -> i64 {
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
/// a total order on firing instants — the key the `drive` loop's last-fired ratchet
/// compares to suppress a re-fire after a backward wall-clock jump (ADR-0016 §9).
pub(crate) fn instant_serial(t: &CivilTime) -> i64 {
    days_from_civil(t.year, t.month, t.day) * i64::from(MINUTES_PER_DAY)
        + i64::from(t.minutes_of_day())
}

/// The [`instant_serial`] a **reaching** wait lands on, derived from `now` and the
/// [`NextFire`] gap rather than assuming "+1 minute", so it stays correct if the
/// reaching cap ever changes.
///
/// A reaching wait ends on a minute boundary `gap` seconds ahead of `now`; adding the
/// `seconds_into_minute` already elapsed and dividing by 60 recovers the whole minutes
/// from `now`'s minute to that boundary. Meaningful **only** when `next.reached` — the
/// loop consults it solely on a reaching step; on a capped drift step the value is not
/// a real firing instant and is ignored.
pub(crate) fn fire_instant(now: &CivilTime, next: &NextFire) -> i64 {
    target_instant(now, next.gap)
}

/// The [`instant_serial`] a gap of `until` from `now` lands on.
///
/// The arithmetic [`fire_instant`] delegates to, named separately because the drive loop
/// also needs the serial of the **uncapped** target — the instant it is really waiting
/// for, which has no [`NextFire`] to hand. Sharing one derivation is what keeps the
/// capped-and-reaching key and the uncapped one from drifting apart.
pub(crate) fn target_instant(now: &CivilTime, until: Duration) -> i64 {
    let minutes_ahead = (until.as_secs() + u64::from(now.seconds_into_minute())) / 60;
    instant_serial(now) + minutes_ahead as i64
}

/// The shared forward search both schedules use: starting at `now`, find the next
/// allowed-day slot whose `pick` yields a firing minute-of-day, and return the gap
/// from `now` to it (capped at [`MAX_WAIT`]).
///
/// `pick(day_minutes, same_day)` returns the soonest firing minute-of-day on a
/// candidate day: on the first (same) day it must be strictly after the current
/// minute (`same_day == true`), on later days any target qualifies
/// (`same_day == false`). The walk steps weekday by weekday up to `horizon` days,
/// skipping disallowed weekdays, and accounts for the seconds already elapsed into
/// the current minute so the gap lands on the target minute boundary.
fn next_gap_over_days(
    now: &CivilTime,
    days: &[Weekday],
    horizon: u32,
    pick: impl Fn(u32, bool) -> Option<u32>,
) -> NextFire {
    match next_minutes_over_days(now, days, horizon, pick) {
        Some(whole_minutes) => gap_to_minute_boundary(whole_minutes, now.seconds_into_minute()),
        // No slot inside the horizon (e.g. a degenerate empty-day set): wait one capped
        // step and re-evaluate rather than spin or block forever — never reaching.
        None => NextFire {
            gap: MAX_WAIT,
            reached: false,
        },
    }
}

/// The whole-minute gap from `now` to the next allowed-day slot the shared day-stepping
/// search finds, or `None` when no slot falls inside `horizon` days. The uncapped core
/// [`next_gap_over_days`] (which caps it into a [`NextFire`]) and the schedules'
/// `next_in` (which converts it to an uncapped [`Duration`]) both call, so the drive
/// loop's capped wait and the dashboard's uncapped target derive *when* from one place.
///
/// `pick(day_minutes, same_day)` yields the soonest firing minute-of-day on a candidate
/// day; see [`next_gap_over_days`] for the same_day semantics. The returned gap is always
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

/// The **uncapped** remaining [`Duration`] to a firing instant `whole_minutes` whole
/// minutes past the start of `now`'s minute, netting out the `seconds_into_minute`
/// already elapsed. Callers pass a `whole_minutes >= 1` (every schedule search skips the
/// current minute), so `whole_minutes * 60 > seconds_into_minute` and the result is at
/// least one second — never zero, never an underflow. This is the dashboard's true target
/// (ADR-0070 §2), the uncapped sibling of [`gap_to_minute_boundary`]'s capped `NextFire`.
fn whole_minutes_to_duration(whole_minutes: u32, seconds_into_minute: u32) -> Duration {
    Duration::from_secs(u64::from(whole_minutes) * 60 - u64::from(seconds_into_minute))
}

/// Turn a whole-minute gap plus the seconds already elapsed into the current minute
/// into a [`NextFire`], capping the wait at [`MAX_WAIT`].
///
/// The target lands on a minute boundary, so the true remaining is
/// `whole_minutes*60 - seconds_into_now_minute`. When that fits inside [`MAX_WAIT`]
/// the wait **reaches** the target (`reached = true`); when it is longer, the wait is
/// a capped, non-reaching drift-recheck step (`reached = false`) and the loop
/// recomputes after waking. A zero true-remaining (we are already on the boundary) is
/// a capped, non-reaching re-poll so the loop never busy-loops nor double-fires.
fn gap_to_minute_boundary(whole_minutes: u32, seconds_into_minute: u32) -> NextFire {
    let total_secs = u64::from(whole_minutes) * 60;
    let elapsed = u64::from(seconds_into_minute);
    let remaining = total_secs.saturating_sub(elapsed);
    let cap = MAX_WAIT.as_secs();
    if remaining == 0 {
        // Already at/just past the boundary: re-poll, do not fire.
        NextFire {
            gap: MAX_WAIT,
            reached: false,
        }
    } else if remaining <= cap {
        // The target is within one wait: this wait reaches it.
        NextFire {
            gap: Duration::from_secs(remaining),
            reached: true,
        }
    } else {
        // Still far: take one capped step toward it without firing.
        NextFire {
            gap: MAX_WAIT,
            reached: false,
        }
    }
}

/// Sort and de-duplicate a `u32` target list, keeping the schedule search monotonic.
fn sorted_unique_u32(mut v: Vec<u32>) -> Vec<u32> {
    v.sort_unstable();
    v.dedup();
    v
}

/// Sort and de-duplicate a `u8` minute list.
fn sorted_unique_u8(mut v: Vec<u8>) -> Vec<u8> {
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

    /// A capped, non-reaching drift step (the far-target / no-slot result).
    fn capped() -> NextFire {
        NextFire {
            gap: MAX_WAIT,
            reached: false,
        }
    }

    /// A reaching wait of exactly `secs`.
    fn reaching(secs: u64) -> NextFire {
        NextFire {
            gap: Duration::from_secs(secs),
            reached: true,
        }
    }

    // --- daily -------------------------------------------------------------

    #[test]
    fn daily_next_target_later_today() {
        // 09:00 13:30 17:00, now Mon 10:00:00 → next is 13:30 = 3h30m, capped & not
        // reaching (the loop will re-poll toward it). `next_in` pins *which* target the
        // search picked: capped() alone cannot tell 13:30 from 17:00 or tomorrow.
        let sched = DailySchedule::new(vec![540, 810, 1020], all_days(), String::new());
        let now = civ(Weekday::Mon, 10, 0, 0);
        assert_eq!(sched.next_gap(&now), capped());
        assert_eq!(
            sched.next_in(&now),
            Some(Duration::from_secs(3 * 3600 + 1800))
        );
    }

    #[test]
    fn daily_imminent_target_returns_exact_sub_cap_gap() {
        // now Mon 12:59:30, target 13:00 (=780): 30s away, under the cap → reaching.
        let sched = DailySchedule::new(vec![780], all_days(), String::new());
        assert_eq!(sched.next_gap(&civ(Weekday::Mon, 12, 59, 30)), reaching(30));
    }

    #[test]
    fn daily_seconds_into_minute_are_subtracted() {
        // now 12:58:15, target 13:00: 1m45s = 105s — over the 60s cap → not reaching.
        let sched = DailySchedule::new(vec![780], all_days(), String::new());
        assert_eq!(sched.next_gap(&civ(Weekday::Mon, 12, 58, 15)), capped());
    }

    #[test]
    fn daily_sub_cap_with_seconds_subtracted_reaches() {
        // now 12:59:15, target 13:00: 45s — under the cap, seconds subtracted.
        let sched = DailySchedule::new(vec![780], all_days(), String::new());
        assert_eq!(sched.next_gap(&civ(Weekday::Mon, 12, 59, 15)), reaching(45));
    }

    #[test]
    fn daily_wraps_to_next_allowed_day() {
        // Only Tue allowed; now Mon 23:59:30, target 00:01 (=1). The next allowed day is
        // Tue (offset 1), so the true remaining is 90s — over the cap, hence capped & not
        // reaching. `next_in` is what proves it wrapped to *Tuesday's* 00:01 rather than
        // to some later day the capped step could not distinguish.
        let sched = DailySchedule::new(vec![1], vec![Weekday::Tue], String::new());
        let now = civ(Weekday::Mon, 23, 59, 30);
        assert_eq!(sched.next_gap(&now), capped());
        assert_eq!(sched.next_in(&now), Some(Duration::from_secs(90)));
    }

    #[test]
    fn daily_no_target_left_today_uses_tomorrow() {
        // 09:00 only; now Mon 10:00 → no target left today, wraps to Tue 09:00. The
        // uncapped remaining (23h) is the assertion that makes "tomorrow" a fact: the
        // capped step is identical for a target a week out.
        let sched = DailySchedule::new(vec![540], all_days(), String::new());
        let now = civ(Weekday::Mon, 10, 0, 0);
        assert_eq!(sched.next_gap(&now), capped());
        assert_eq!(sched.next_in(&now), Some(Duration::from_secs(23 * 3600)));
    }

    #[test]
    fn daily_target_at_exactly_now_is_edge_skipped() {
        // now Mon 09:00:00, target 09:00 (=540) and 17:00 (=1020). The 09:00 target
        // equals now's minute — edge-triggered, it is skipped; next is 17:00 (8h).
        let sched = DailySchedule::new(vec![540, 1020], all_days(), String::new());
        assert_eq!(sched.next_gap(&civ(Weekday::Mon, 9, 0, 0)), capped());
    }

    #[test]
    fn daily_target_at_now_with_no_later_today_wraps() {
        // now Mon 09:00:00, only target 09:00. Skipped today (edge), next is tomorrow.
        let sched = DailySchedule::new(vec![540], all_days(), String::new());
        assert_eq!(sched.next_gap(&civ(Weekday::Mon, 9, 0, 0)), capped());
    }

    #[test]
    fn daily_empty_days_defaults_to_every_day() {
        let sched = DailySchedule::new(vec![780], Vec::new(), String::new());
        assert_eq!(sched.days, all_days());
    }

    #[test]
    fn daily_targets_are_sorted_and_deduped() {
        let sched = DailySchedule::new(vec![780, 540, 780, 540], all_days(), String::new());
        assert_eq!(sched.targets, vec![540, 780]);
    }

    #[test]
    fn daily_tz_is_carried() {
        let sched = DailySchedule::new(vec![540], all_days(), "America/Chicago".into());
        assert_eq!(sched.tz(), "America/Chicago");
    }

    // --- hourly ------------------------------------------------------------

    #[test]
    fn hourly_next_minute_this_hour() {
        // :15 :45, now 10:10:30 → next is 10:15 = 4m30s = 270s, over the cap → capped.
        let sched = HourlySchedule::new(vec![15, 45], None, all_days(), String::new());
        assert_eq!(sched.next_gap(&civ(Weekday::Mon, 10, 10, 30)), capped());
    }

    #[test]
    fn hourly_rolls_to_next_hour() {
        // :15 only, now 10:20 → next is 11:15 = 55m, capped. `next_in` pins the roll to
        // the *next* hour rather than any later one the capped step would also produce.
        let sched = HourlySchedule::new(vec![15], None, all_days(), String::new());
        let now = civ(Weekday::Mon, 10, 20, 0);
        assert_eq!(sched.next_gap(&now), capped());
        assert_eq!(sched.next_in(&now), Some(Duration::from_secs(55 * 60)));
    }

    #[test]
    fn hourly_window_excludes_minutes_outside_it() {
        // :15 within 08:00..20:00; now 20:10 → 20:15 is outside the window (end is
        // exclusive at 20:00=1200), so next is tomorrow 08:15. Far, capped.
        let sched = HourlySchedule::new(vec![15], Some((480, 1200)), all_days(), String::new());
        assert_eq!(sched.next_gap(&civ(Weekday::Mon, 20, 10, 0)), capped());
    }

    #[test]
    fn hourly_window_start_is_inclusive_end_exclusive() {
        // Window [08:00, 09:00). :00 → 08:00 fires (inclusive), 09:00 does not.
        let sched = HourlySchedule::new(vec![0], Some((480, 540)), all_days(), String::new());
        assert_eq!(sched.day_targets(), vec![480]); // only 08:00; 09:00 excluded
    }

    #[test]
    fn hourly_imminent_minute_returns_sub_cap_gap() {
        // :00, now 10:59:30 → 11:00 is 30s away → reaching.
        let sched = HourlySchedule::new(vec![0], None, all_days(), String::new());
        assert_eq!(sched.next_gap(&civ(Weekday::Mon, 10, 59, 30)), reaching(30));
    }

    #[test]
    fn hourly_edge_skips_the_current_minute() {
        // :00, now exactly 10:00:00 → the 10:00 fire is edge-skipped; next is 11:00.
        let sched = HourlySchedule::new(vec![0], None, all_days(), String::new());
        assert_eq!(sched.next_gap(&civ(Weekday::Mon, 10, 0, 0)), capped()); // 1h
    }

    #[test]
    fn hourly_day_filter_skips_disallowed_weekday() {
        // :15 only on Tue; now Mon 10:00 → next allowed day is Tue. Far, capped.
        let sched = HourlySchedule::new(vec![15], None, vec![Weekday::Tue], String::new());
        assert_eq!(sched.next_gap(&civ(Weekday::Mon, 10, 0, 0)), capped());
    }

    #[test]
    fn hourly_minutes_sorted_and_deduped() {
        let sched = HourlySchedule::new(vec![45, 15, 45], None, all_days(), String::new());
        assert_eq!(sched.minutes, vec![15, 45]);
    }

    #[test]
    fn hourly_tz_is_carried() {
        let sched = HourlySchedule::new(vec![15], None, all_days(), "UTC".into());
        assert_eq!(sched.tz(), "UTC");
    }

    #[test]
    fn hourly_no_window_keeps_every_hour() {
        // Without a window, every hour's :30 is a target (24 of them).
        let sched = HourlySchedule::new(vec![30], None, all_days(), String::new());
        assert_eq!(sched.day_targets().len(), 24);
    }

    // --- monthly -----------------------------------------------------------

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

    #[test]
    fn monthly_fires_on_a_configured_day() {
        // day 1/15 at 09:00; now Jan 15 08:59:30 → the 15th's 09:00 is 30s away.
        let sched = MonthlySchedule::new(vec![540], vec![1, 15], false, Vec::new(), String::new());
        assert_eq!(
            sched.next_gap(&civ_on(2026, 1, 15, 8, 59, 30)),
            reaching(30)
        );
    }

    #[test]
    fn monthly_edge_skips_target_at_now() {
        // day 15 at 09:00; now exactly Jan 15 09:00:00 → the 09:00 fire is edge-skipped,
        // next is Feb 15 (far → capped).
        let sched = MonthlySchedule::new(vec![540], vec![15], false, Vec::new(), String::new());
        assert_eq!(sched.next_gap(&civ_on(2026, 1, 15, 9, 0, 0)), capped());
    }

    #[test]
    fn monthly_picks_the_next_at_the_same_day() {
        // day 15 at 09:00/17:00; now Jan 15 16:59:30 → 09:00 is past, 17:00 is 30s away.
        let sched =
            MonthlySchedule::new(vec![540, 1020], vec![15], false, Vec::new(), String::new());
        assert_eq!(
            sched.next_gap(&civ_on(2026, 1, 15, 16, 59, 30)),
            reaching(30)
        );
    }

    #[test]
    fn monthly_rolls_into_the_next_month() {
        // day 1 at 00:00; now Jan 31 23:59:30 → no day-1 left in Jan, next is Feb 1 00:00
        // (30s away, crossing the month boundary).
        let sched = MonthlySchedule::new(vec![0], vec![1], false, Vec::new(), String::new());
        assert_eq!(
            sched.next_gap(&civ_on(2026, 1, 31, 23, 59, 30)),
            reaching(30)
        );
    }

    #[test]
    fn monthly_rolls_into_the_next_year() {
        // day 1 at 00:00; now Dec 31 23:59:30 → next is Jan 1 next year 00:00, 30s away
        // (crossing the year boundary via the serial day-number arithmetic).
        let sched = MonthlySchedule::new(vec![0], vec![1], false, Vec::new(), String::new());
        assert_eq!(
            sched.next_gap(&civ_on(2026, 12, 31, 23, 59, 30)),
            reaching(30)
        );
    }

    #[test]
    fn monthly_day_31_fires_in_a_31_day_month() {
        // day 31 at 09:00; now Jan 31 08:59:30 → the 31st exists in January, 30s away.
        let sched = MonthlySchedule::new(vec![540], vec![31], false, Vec::new(), String::new());
        assert_eq!(
            sched.next_gap(&civ_on(2026, 1, 31, 8, 59, 30)),
            reaching(30)
        );
    }

    #[test]
    fn monthly_day_31_skips_short_months() {
        // day 31 at 09:00; now Feb 28 08:59:30 (the last day of a non-leap Feb) → day 31
        // does NOT occur in Feb, so it is skipped, not clamped to the 28th: no fire today
        // (next is Mar 31, far → capped). Contrast with `monthly_last_fires_every_month`,
        // where `last` DOES fire on Feb 28.
        let sched = MonthlySchedule::new(vec![540], vec![31], false, Vec::new(), String::new());
        assert_eq!(sched.next_gap(&civ_on(2026, 2, 28, 8, 59, 30)), capped());
    }

    #[test]
    fn monthly_last_fires_every_month() {
        // `day last` at 09:00 fires on each month's real last day, whatever its length.
        let sched = MonthlySchedule::new(vec![540], Vec::new(), true, Vec::new(), String::new());
        // Non-leap February: the 28th.
        assert_eq!(
            sched.next_gap(&civ_on(2026, 2, 28, 8, 59, 30)),
            reaching(30)
        );
        // Leap February: the 29th.
        assert_eq!(
            sched.next_gap(&civ_on(2024, 2, 29, 8, 59, 30)),
            reaching(30)
        );
        // April: the 30th.
        assert_eq!(
            sched.next_gap(&civ_on(2026, 4, 30, 8, 59, 30)),
            reaching(30)
        );
        // January: the 31st.
        assert_eq!(
            sched.next_gap(&civ_on(2026, 1, 31, 8, 59, 30)),
            reaching(30)
        );
    }

    #[test]
    fn monthly_no_reachable_day_degrades_to_capped_repoll() {
        // A degenerate empty numeric set with no `last` (cannot arise from the config,
        // which requires a non-empty day set, but the search must still terminate):
        // no firing day anywhere in the horizon → a capped, non-reaching wait.
        let sched = MonthlySchedule::new(vec![540], Vec::new(), false, Vec::new(), String::new());
        assert_eq!(sched.next_gap(&civ_on(2026, 1, 15, 10, 0, 0)), capped());
    }

    #[test]
    fn monthly_at_and_days_sorted_and_deduped() {
        let sched = MonthlySchedule::new(
            vec![540, 120, 540],
            vec![15, 1, 15],
            false,
            Vec::new(),
            String::new(),
        );
        assert_eq!(sched.at, vec![120, 540]);
        assert_eq!(sched.days, vec![1, 15]);
    }

    #[test]
    fn monthly_tz_is_carried() {
        let sched = MonthlySchedule::new(
            vec![540],
            vec![1],
            false,
            Vec::new(),
            "Pacific/Auckland".into(),
        );
        assert_eq!(sched.tz(), "Pacific/Auckland");
    }

    // --- monthly ordinal weekdays (ADR-0054) -------------------------------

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

    /// A monthly schedule over ordinals alone, at 09:00.
    fn ordinal_sched(ordinals: Vec<OrdinalDay>) -> MonthlySchedule {
        MonthlySchedule::new(vec![540], Vec::new(), false, ordinals, String::new())
    }

    /// `weekday_of_first` across all seven residues: 2026 happens to start a month on
    /// each weekday — Jun(Mon) Sep(Tue) Apr(Wed) Jan(Thu) May(Fri) Aug(Sat) Feb(Sun) —
    /// and in every case `first-<that weekday>` resolves to the 1st.
    #[test]
    fn weekday_of_first_covers_every_residue() {
        let months = [
            (6, Weekday::Mon),
            (9, Weekday::Tue),
            (4, Weekday::Wed),
            (1, Weekday::Thu),
            (5, Weekday::Fri),
            (8, Weekday::Sat),
            (2, Weekday::Sun),
        ];
        for (month, weekday) in months {
            assert_eq!(
                weekday_of_first(2026, month),
                weekday.index(),
                "month {month}"
            );
            assert_eq!(
                resolve_ordinal(2026, month, od(Nth::First, weekday)),
                Some(1),
                "first-{weekday:?} of 2026-{month:02}"
            );
        }
        // Pre-epoch dates stay correct (the `rem_euclid`, not `%`, in `weekday_of_first`):
        // 1969-01-01 was a Wednesday.
        assert_eq!(weekday_of_first(1969, 1), Weekday::Wed.index());
    }

    /// Every ordinal resolved against one month. June 2026 begins on a Monday (30 days),
    /// so its Mondays are 1/8/15/22/29 — there is a fifth, and `last-mon` is it.
    #[test]
    fn resolve_ordinal_walks_a_months_weekdays() {
        let mondays = [
            (Nth::First, Some(1)),
            (Nth::Second, Some(8)),
            (Nth::Third, Some(15)),
            (Nth::Fourth, Some(22)),
            (Nth::Fifth, Some(29)),
            (Nth::Last, Some(29)),
        ];
        for (nth, expected) in mondays {
            assert_eq!(
                resolve_ordinal(2026, 6, od(nth, Weekday::Mon)),
                expected,
                "{nth:?}-mon of 2026-06"
            );
        }
    }

    /// A non-leap February starting on a Monday (Feb 2027, 28 days) has exactly four
    /// Mondays: `fifth-mon` does not exist, and `last-mon == fourth-mon`.
    #[test]
    fn resolve_ordinal_short_february_has_no_fifth_monday() {
        assert_eq!(
            resolve_ordinal(2027, 2, od(Nth::Fourth, Weekday::Mon)),
            Some(22)
        );
        assert_eq!(
            resolve_ordinal(2027, 2, od(Nth::Last, Weekday::Mon)),
            Some(22)
        );
        assert_eq!(resolve_ordinal(2027, 2, od(Nth::Fifth, Weekday::Mon)), None);
    }

    /// A fifth weekday *can* occur in a leap February: Feb 2024 begins on a Thursday and
    /// has 29 days, so its fifth Thursday is the 29th — and `last-thu` is the same day.
    #[test]
    fn resolve_ordinal_leap_february_can_hold_a_fifth() {
        assert_eq!(
            resolve_ordinal(2024, 2, od(Nth::Fifth, Weekday::Thu)),
            Some(29)
        );
        assert_eq!(
            resolve_ordinal(2024, 2, od(Nth::Last, Weekday::Thu)),
            Some(29)
        );
        // Any other weekday tops out at four occurrences that month.
        assert_eq!(resolve_ordinal(2024, 2, od(Nth::Fifth, Weekday::Fri)), None);
    }

    /// A 31-day month with five Sundays: May 2026's Sundays are 3/10/17/24/31.
    #[test]
    fn resolve_ordinal_thirty_one_day_month_with_five_sundays() {
        assert_eq!(
            resolve_ordinal(2026, 5, od(Nth::Fifth, Weekday::Sun)),
            Some(31)
        );
        assert_eq!(
            resolve_ordinal(2026, 5, od(Nth::Last, Weekday::Sun)),
            Some(31)
        );
    }

    /// `day 1 last first-mon last-fri` fires on the **union** of its tokens, sorted
    /// and de-duplicated. June 2026 begins on a Monday and has 30 days, so the 1st is
    /// *both* `day 1` and `first-mon` and appears exactly **once**; `last-fri` is the
    /// 26th and `last` the 30th. `next_gap` alone could not distinguish a doubled day,
    /// which is why the union is asserted here directly.
    #[test]
    fn monthly_fire_days_are_the_deduped_union() {
        let sched = MonthlySchedule::new(
            vec![540],
            vec![1],
            true,
            vec![od(Nth::First, Weekday::Mon), od(Nth::Last, Weekday::Fri)],
            String::new(),
        );
        assert_eq!(sched.fire_days(2026, 6), vec![1, 26, 30]);
    }

    /// The same schedule, driven through `next_gap`: it reaches each of the three union
    /// days at 09:00 and does **not** fire on a day outside the union.
    #[test]
    fn monthly_union_fires_on_each_of_its_days() {
        let sched = MonthlySchedule::new(
            vec![540],
            vec![1],
            true,
            vec![od(Nth::First, Weekday::Mon), od(Nth::Last, Weekday::Fri)],
            String::new(),
        );
        for day in [1, 26, 30] {
            assert_eq!(
                sched.next_gap(&civ_on(2026, 6, day, 8, 59, 30)),
                reaching(30),
                "2026-06-{day:02}"
            );
        }
        // The 2nd is in none of the three, so 09:00 that day is not a target.
        assert_eq!(sched.next_gap(&civ_on(2026, 6, 2, 8, 59, 30)), capped());
    }

    /// Same month, same instant, only the ordinal differs. April 2026
    /// begins on a Wednesday, so its Mondays are 6/13/20/27 — `fourth-mon` and `last-mon`
    /// both land on the 27th and fire, while `fifth-mon` has no occurrence to fire on.
    #[test]
    fn monthly_fifth_ordinal_skips_a_month_without_one() {
        assert_eq!(
            ordinal_sched(vec![od(Nth::Fourth, Weekday::Mon)])
                .next_gap(&civ_on(2026, 4, 27, 8, 59, 30)),
            reaching(30)
        );
        assert_eq!(
            ordinal_sched(vec![od(Nth::Last, Weekday::Mon)])
                .next_gap(&civ_on(2026, 4, 27, 8, 59, 30)),
            reaching(30)
        );
        assert_eq!(
            ordinal_sched(vec![od(Nth::Fifth, Weekday::Mon)])
                .next_gap(&civ_on(2026, 4, 27, 8, 59, 30)),
            capped()
        );

        // The card's `last-mon == fourth-mon` case: a non-leap Feb starting on a Monday.
        assert_eq!(
            ordinal_sched(vec![od(Nth::Fourth, Weekday::Mon)])
                .next_gap(&civ_on(2027, 2, 22, 8, 59, 30)),
            reaching(30)
        );
        assert_eq!(
            ordinal_sched(vec![od(Nth::Last, Weekday::Mon)])
                .next_gap(&civ_on(2027, 2, 22, 8, 59, 30)),
            reaching(30)
        );
        assert_eq!(
            ordinal_sched(vec![od(Nth::Fifth, Weekday::Mon)])
                .next_gap(&civ_on(2027, 2, 22, 8, 59, 30)),
            capped()
        );
    }

    /// In the months that *do* hold a fifth weekday, a
    /// `fifth-*` schedule fires on it — a leap Feb (2024-02-29) and a 31-day month with
    /// five Sundays (2026-05-31).
    #[test]
    fn monthly_fifth_ordinal_fires_in_a_month_that_has_one() {
        assert_eq!(
            ordinal_sched(vec![od(Nth::Fifth, Weekday::Thu)])
                .next_gap(&civ_on(2024, 2, 29, 8, 59, 30)),
            reaching(30)
        );
        assert_eq!(
            ordinal_sched(vec![od(Nth::Last, Weekday::Thu)])
                .next_gap(&civ_on(2024, 2, 29, 8, 59, 30)),
            reaching(30)
        );
        assert_eq!(
            ordinal_sched(vec![od(Nth::Fifth, Weekday::Sun)])
                .next_gap(&civ_on(2026, 5, 31, 8, 59, 30)),
            reaching(30)
        );
    }

    /// The `SEARCH_MONTHS` blind window, pinned as documented behaviour: a
    /// `fifth-<weekday>` whose next occurrence is the maximal 4 months out is *unreachable*
    /// for the remainder of its own fire month, because that month burns offset 0.
    /// Fifth Fridays run 2026-01-30 → 2026-05-29 (Feb/Mar/Apr have only four), so at
    /// 09:00:30 on the 30th — thirty seconds past the fire — the walk finds nothing: the
    /// countdown is absent (`next_in` `None`) and the drive loop takes the capped
    /// non-reaching re-poll. The fire is not lost: once `now` is in February the target
    /// sits at offset 3 and the countdown is back.
    #[test]
    fn monthly_fifth_ordinal_countdown_is_absent_for_the_rest_of_the_fire_month() {
        let sched = ordinal_sched(vec![od(Nth::Fifth, Weekday::Fri)]);
        // Just past the fire, and still late in the same month: nothing in the horizon.
        for now in [
            civ_on(2026, 1, 30, 9, 0, 30),
            civ_on(2026, 1, 31, 23, 59, 0),
        ] {
            assert_eq!(sched.next_in(&now), None, "{now:?}");
            assert_eq!(sched.next_gap(&now), capped(), "{now:?}");
        }
        // The month rolls over and 2026-05-29 09:00 is back in range (offset 3), so the
        // uncapped countdown returns; the drive loop still re-polls capped toward it.
        let feb = civ_on(2026, 2, 1, 0, 0, 0);
        assert_eq!(
            sched.next_in(&feb),
            Some(Duration::from_secs((117 * 24 + 9) * 3600)),
            "Feb 1 00:00 → May 29 09:00"
        );
        assert_eq!(sched.next_gap(&feb), capped());
    }

    /// An ordinal target crosses a month boundary — and a year boundary — at `00:00`,
    /// through the serial day-number arithmetic. Jul 1 2026 is a Wednesday; Jan 1 2027 is
    /// a Friday.
    #[test]
    fn monthly_ordinal_rolls_into_the_next_month_and_year() {
        let wed = MonthlySchedule::new(
            vec![0],
            Vec::new(),
            false,
            vec![od(Nth::First, Weekday::Wed)],
            String::new(),
        );
        assert_eq!(wed.next_gap(&civ_on(2026, 6, 30, 23, 59, 30)), reaching(30));

        let fri = MonthlySchedule::new(
            vec![0],
            Vec::new(),
            false,
            vec![od(Nth::First, Weekday::Fri)],
            String::new(),
        );
        assert_eq!(
            fri.next_gap(&civ_on(2026, 12, 31, 23, 59, 30)),
            reaching(30)
        );
    }

    // --- the monthly weekday class (ADR-0078) ------------------------------

    /// `first-weekday` is the month's earliest Mon–Fri day, whichever weekday the
    /// 1st falls on — Aug 2026 opens on a Saturday (⇒ the 3rd), Nov 2026 on a Sunday
    /// (⇒ the 2nd), Jun 2026 on a Monday (⇒ the 1st, where `day 1` agrees by accident).
    /// Driven through `fire_days`/`next_gap` too, so "schedules onto" is asserted and not
    /// just "resolves to": the Saturday 1st of August is **not** a firing day.
    #[test]
    fn resolve_ordinal_finds_the_first_business_day() {
        for (month, expected) in [(8, 3), (11, 2), (6, 1)] {
            assert_eq!(
                resolve_ordinal(2026, month, od_class(Nth::First)),
                Some(expected),
                "first-weekday of 2026-{month:02}"
            );
        }
        let sched = ordinal_sched(vec![od_class(Nth::First)]);
        assert_eq!(sched.fire_days(2026, 8), vec![3]);
        assert_eq!(sched.next_gap(&civ_on(2026, 8, 3, 8, 59, 30)), reaching(30));
        // The 1st is a Saturday: a `day 1` schedule would fire there, this one does not.
        assert_eq!(sched.next_gap(&civ_on(2026, 8, 1, 8, 59, 30)), capped());
    }

    /// The last business day coincides with a *different* existing token each month,
    /// which is the whole reason the class has to exist. May 2026 ends on a Sunday — the
    /// last business day is the 29th, where `day last` is the 31st and `last-fri` agrees.
    /// June 2026 ends on a Tuesday — the last business day is the 30th, where `day last`
    /// agrees and `last-fri` is the 26th. Neither existing token is right in both.
    #[test]
    fn resolve_ordinal_last_business_day_agrees_with_a_different_token_each_month() {
        // May 2026: 31 days, the 31st a Sunday.
        assert_eq!(resolve_ordinal(2026, 5, od_class(Nth::Last)), Some(29));
        assert_eq!(days_in_month(2026, 5), 31);
        assert_eq!(
            resolve_ordinal(2026, 5, od(Nth::Last, Weekday::Fri)),
            Some(29)
        );
        // June 2026: 30 days, the 30th a Tuesday.
        assert_eq!(resolve_ordinal(2026, 6, od_class(Nth::Last)), Some(30));
        assert_eq!(days_in_month(2026, 6), 30);
        assert_eq!(
            resolve_ordinal(2026, 6, od(Nth::Last, Weekday::Fri)),
            Some(26)
        );
        // And it fires on each, at the same instant a `last`/`last-fri` schedule would
        // have missed one of them.
        let sched = ordinal_sched(vec![od_class(Nth::Last)]);
        assert_eq!(
            sched.next_gap(&civ_on(2026, 5, 29, 8, 59, 30)),
            reaching(30)
        );
        assert_eq!(
            sched.next_gap(&civ_on(2026, 6, 30, 8, 59, 30)),
            reaching(30)
        );
        assert_eq!(sched.next_gap(&civ_on(2026, 5, 31, 8, 59, 30)), capped());
    }

    /// `first-` … `fifth-weekday` walk a month's business days in order — over
    /// August 2026, whose 1st is a Saturday (⇒ 3/4/5/6/7), and June 2026, whose 1st is a
    /// Monday (⇒ 1/2/3/4/5). `Nth::Last` is the month's final one in each.
    #[test]
    fn resolve_ordinal_walks_a_months_business_days() {
        let ordinals = [Nth::First, Nth::Second, Nth::Third, Nth::Fourth, Nth::Fifth];
        for (month, expected, last) in [(8, [3, 4, 5, 6, 7], 31), (6, [1, 2, 3, 4, 5], 30)] {
            let walked: Vec<Option<u8>> = ordinals
                .iter()
                .map(|&nth| resolve_ordinal(2026, month, od_class(nth)))
                .collect();
            assert_eq!(
                walked,
                expected.map(Some).to_vec(),
                "the business days of 2026-{month:02}"
            );
            assert_eq!(
                resolve_ordinal(2026, month, od_class(Nth::Last)),
                Some(last),
                "last-weekday of 2026-{month:02}"
            );
        }
    }

    /// The class **never** overshoots, unlike `fifth-mon`: the shortest possible month is
    /// 28 days = exactly four weeks = exactly 20 business days, so every ordinal resolves
    /// in every month of every year — the property the config layer's overshoot exemption
    /// rests on (ADR-0078 §5.3). Swept over four years, leap Februaries included.
    #[test]
    fn every_class_ordinal_resolves_in_every_month() {
        let ordinals = [
            Nth::First,
            Nth::Second,
            Nth::Third,
            Nth::Fourth,
            Nth::Fifth,
            Nth::Last,
        ];
        for year in 2024..=2027 {
            for month in 1..=12u8 {
                for nth in ordinals {
                    let day = resolve_ordinal(year, month, od_class(nth))
                        .unwrap_or_else(|| panic!("{nth:?}-weekday of {year}-{month:02}"));
                    assert!(
                        day <= days_in_month(year, month),
                        "{nth:?}-weekday of {year}-{month:02} is {day}"
                    );
                }
                // The fifth business day is never later than the 7th: at worst the month
                // opens on a Saturday and its business days start on the 3rd.
                assert!(
                    resolve_ordinal(year, month, od_class(Nth::Fifth)) <= Some(7),
                    "{year}-{month:02}"
                );
            }
        }
        // The tightest case in the calendar: a 28-day February holding exactly 20
        // business days, so even `fifth-weekday` and `last-weekday` land.
        assert_eq!(days_in_month(2027, 2), 28);
        assert_eq!(resolve_ordinal(2027, 2, od_class(Nth::Fifth)), Some(5));
        assert_eq!(resolve_ordinal(2027, 2, od_class(Nth::Last)), Some(26));
    }

    /// The union de-duplicates **across** the token kinds. June 2026 opens on a
    /// Monday, so `day 1 first-mon first-weekday` names the same day three ways — and
    /// `fire_days` yields it once, so the schedule fires once, not three times.
    #[test]
    fn monthly_fire_days_dedupe_a_numeric_named_and_class_day() {
        let sched = MonthlySchedule::new(
            vec![540],
            vec![1],
            false,
            vec![od(Nth::First, Weekday::Mon), od_class(Nth::First)],
            String::new(),
        );
        assert_eq!(sched.fire_days(2026, 6), vec![1]);
        assert_eq!(sched.next_gap(&civ_on(2026, 6, 1, 8, 59, 30)), reaching(30));
    }

    #[test]
    fn monthly_ordinals_sorted_and_deduped() {
        let sched = ordinal_sched(vec![
            od(Nth::Last, Weekday::Fri),
            od(Nth::First, Weekday::Mon),
            od(Nth::Last, Weekday::Fri),
        ]);
        assert_eq!(
            sched.ordinals,
            vec![od(Nth::First, Weekday::Mon), od(Nth::Last, Weekday::Fri)]
        );
    }

    // --- calendar helpers --------------------------------------------------

    #[test]
    fn days_in_month_covers_every_month_and_leap_feb() {
        let lengths: Vec<u8> = (1..=12).map(|m| days_in_month(2026, m)).collect();
        assert_eq!(
            lengths,
            vec![31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
        );
        assert_eq!(days_in_month(2024, 2), 29); // divisible by 4
        assert_eq!(days_in_month(2000, 2), 29); // divisible by 400
        assert_eq!(days_in_month(1900, 2), 28); // century, not by 400
    }

    #[test]
    fn days_from_civil_counts_consecutive_days() {
        // Consecutive civil dates differ by exactly one, across month and year rollovers.
        let jan31 = days_from_civil(2026, 1, 31);
        assert_eq!(days_from_civil(2026, 2, 1) - jan31, 1);
        let dec31 = days_from_civil(2026, 12, 31);
        assert_eq!(days_from_civil(2027, 1, 1) - dec31, 1);
        // Jan 31 → Mar 31 spans a non-leap February: 28 (Feb) + 31 (Mar) = 59 days.
        assert_eq!(days_from_civil(2026, 3, 31) - jan31, 59);
        // The epoch anchor (differences are what matter, but pin the known value).
        assert_eq!(days_from_civil(1970, 1, 1), 0);
    }

    // --- fire-instant key (the exactly-once ratchet, ADR-0016 §9) ----------

    #[test]
    fn fire_instant_lands_on_the_target_minute() {
        // A reaching wait's `fire_instant` must equal the `instant_serial` of the exact
        // target minute — including day- and month-rollovers, so the ratchet's key is
        // the true fired instant, not an off-by-a-day approximation.

        // Daily, same day: 12:59:30 → 13:00 (=780).
        let daily = DailySchedule::new(vec![780], all_days(), String::new());
        let now = civ(Weekday::Mon, 12, 59, 30);
        let next = daily.next_gap(&now);
        assert!(next.reached);
        assert_eq!(
            fire_instant(&now, &next),
            instant_serial(&civ(Weekday::Mon, 13, 0, 0))
        );

        // Daily, cross-midnight: 23:59:30 → next-day 00:00 (=0).
        let midnight = DailySchedule::new(vec![0], all_days(), String::new());
        let now = civ_on(2026, 6, 24, 23, 59, 30);
        let next = midnight.next_gap(&now);
        assert!(next.reached);
        assert_eq!(
            fire_instant(&now, &next),
            instant_serial(&civ_on(2026, 6, 25, 0, 0, 0))
        );

        // Monthly, cross-month: Jan 31 23:59:30 → Feb 1 00:00.
        let monthly = MonthlySchedule::new(vec![0], vec![1], false, Vec::new(), String::new());
        let now = civ_on(2026, 1, 31, 23, 59, 30);
        let next = monthly.next_gap(&now);
        assert!(next.reached);
        assert_eq!(
            fire_instant(&now, &next),
            instant_serial(&civ_on(2026, 2, 1, 0, 0, 0))
        );
    }

    #[test]
    fn target_instant_agrees_with_fire_instant_and_names_an_uncapped_target() {
        // `fire_instant` delegates to `target_instant`, so on a **reaching** gap the two
        // must be the same serial — asserted as parity off the shared derivation rather
        // than two hand-written expectations. The uncapped half is what the drive loop
        // actually needs: on a far target `next_gap` answers a 60s drift step, and only
        // `next_in`'s uncapped remaining names the instant the loop is really waiting for.

        // Reaching, same day: 12:59:30 → 13:00.
        let daily = DailySchedule::new(vec![780], all_days(), String::new());
        let now = civ(Weekday::Mon, 12, 59, 30);
        let next = daily.next_gap(&now);
        assert!(next.reached);
        assert_eq!(target_instant(&now, next.gap), fire_instant(&now, &next));

        // Reaching, cross-midnight: 23:59:30 → next-day 00:00.
        let midnight = DailySchedule::new(vec![0], all_days(), String::new());
        let now = civ_on(2026, 6, 24, 23, 59, 30);
        let next = midnight.next_gap(&now);
        assert!(next.reached);
        assert_eq!(target_instant(&now, next.gap), fire_instant(&now, &next));

        // Capped and cross-midnight: Mon 23:00 with a 02:00 target. The gap is a 60s
        // drift step, so `fire_instant` names a minute that is not a firing instant at
        // all; the uncapped `next_in` lands on tomorrow's 02:00.
        let overnight = DailySchedule::new(vec![120], all_days(), String::new());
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
            fire_instant(&now, &next),
            "the capped step's serial is not the true target — the reason both exist",
        );

        // Cross-month, capped: Jan 31 23:00 with a 02:00 target on the 1st.
        let monthly = MonthlySchedule::new(vec![120], vec![1], false, Vec::new(), String::new());
        let now = civ_on(2026, 1, 31, 23, 0, 0);
        let until = monthly.next_in(&now).expect("a reachable slot");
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

    #[test]
    fn advance_month_rolls_over_the_year() {
        assert_eq!(advance_month(2026, 6, 0), (2026, 6));
        assert_eq!(advance_month(2026, 11, 2), (2027, 1));
        assert_eq!(advance_month(2026, 12, 1), (2027, 1));
        assert_eq!(advance_month(2026, 1, 13), (2027, 2));
    }

    // --- the day-search degenerate guard -----------------------------------

    #[test]
    fn no_allowed_day_degrades_to_capped_repoll() {
        // An empty allowed-days slice (cannot arise from the constructor, which
        // defaults to every day, but the search must terminate regardless) yields a
        // capped, non-reaching wait, never an infinite loop.
        let now = civ(Weekday::Mon, 10, 0, 0);
        assert_eq!(
            next_gap_over_days(&now, &[], SEARCH_DAYS, |_, _| Some(0)),
            capped()
        );
    }

    #[test]
    fn gap_to_minute_boundary_zero_is_capped() {
        // A target on the current boundary re-polls (not reaching) rather than busy-loop.
        assert_eq!(gap_to_minute_boundary(0, 0), capped());
    }

    #[test]
    fn gap_to_minute_boundary_exactly_cap_reaches() {
        // Exactly MAX_WAIT (60s = 1 whole minute, 0 seconds in) reaches the target —
        // the boundary case that distinguishes a true target from a drift step.
        assert_eq!(gap_to_minute_boundary(1, 0), reaching(60));
    }

    // --- the uncapped next-fire target (ADR-0070 §1, the `Next` column seam) -------

    #[test]
    fn daily_next_in_is_the_uncapped_target_where_next_gap_only_caps() {
        // A `daily 03:00` at 22:29:00. `next_gap` is a
        // capped 60s drift step (the drive loop re-reads the clock, does not fire), while
        // `next_in` is the true 4h31m out — 16260s. The two derive *when* from the same
        // search, so a capped wait and an uncapped target never disagree about the instant.
        let sched = DailySchedule::new(vec![180], all_days(), String::new()); // 03:00
        let now = civ(Weekday::Mon, 22, 29, 0);
        assert_eq!(sched.next_gap(&now), capped());
        assert_eq!(sched.next_in(&now), Some(Duration::from_secs(16_260)));
    }

    #[test]
    fn daily_next_in_equals_next_gap_when_the_target_is_sub_cap() {
        // When the wait reaches (sub-cap), the capped `next_gap.gap` and the uncapped
        // `next_in` are the *same* remaining — the shared search guarantees agreement at
        // the boundary, not just far out. 12:59:15 → 13:00 is 45s (seconds subtracted).
        let sched = DailySchedule::new(vec![780], all_days(), String::new());
        let now = civ(Weekday::Mon, 12, 59, 15);
        let next = sched.next_gap(&now);
        assert!(next.reached);
        assert_eq!(sched.next_in(&now), Some(next.gap));
    }

    #[test]
    fn hourly_next_in_is_the_uncapped_target() {
        // :15, now 10:10:30 → the capped `next_gap` is a 60s drift step, `next_in` is the
        // true 4m30s (270s) to 10:15.
        let sched = HourlySchedule::new(vec![15], None, all_days(), String::new());
        let now = civ(Weekday::Mon, 10, 10, 30);
        assert_eq!(sched.next_gap(&now), capped());
        assert_eq!(sched.next_in(&now), Some(Duration::from_secs(270)));
    }

    #[test]
    fn monthly_next_in_is_the_uncapped_cross_month_target() {
        // day 31 at 09:00; now Feb 28 08:59:30 → day 31 skips Feb, next is Mar 31 09:00.
        // `next_gap` caps at 60s; `next_in` is the full multi-day remaining. Feb 28→Mar 31
        // is 31 days minus the 08:59:30-to-09:00 remainder within the day: assert it equals
        // the shared minute-gap, so the cross-month walk agrees with `next_minutes`.
        let sched = MonthlySchedule::new(vec![540], vec![31], false, Vec::new(), String::new());
        let now = civ_on(2026, 2, 28, 8, 59, 30);
        assert_eq!(sched.next_gap(&now), capped());
        let minutes = sched.next_minutes(&now).expect("Mar 31 is reachable");
        assert_eq!(
            sched.next_in(&now),
            Some(Duration::from_secs(minutes as u64 * 60 - 30))
        );
        // Concretely: Feb 28 → Mar 31 spans 31 days (28→28 is 0, +31 to Mar 31), at 09:00,
        // from 08:59:30 → 31*1440 + 540 - (539*... ) — pin the whole-minute count instead.
        assert_eq!(minutes, 31 * 1440 + 1); // 09:00 is one minute past 08:59
    }

    #[test]
    fn next_in_is_none_when_no_slot_is_reachable() {
        // The degenerate cases `next_gap` degrades to a capped re-poll on also yield a
        // `None` target — never a fabricated `0` (ADR-0070 §4). A monthly with an empty
        // day set and no `last`, and an empty allowed-days daily search.
        let degenerate =
            MonthlySchedule::new(vec![540], Vec::new(), false, Vec::new(), String::new());
        assert_eq!(
            degenerate.next_gap(&civ_on(2026, 1, 15, 10, 0, 0)),
            capped()
        );
        assert_eq!(degenerate.next_in(&civ_on(2026, 1, 15, 10, 0, 0)), None);

        assert_eq!(
            next_minutes_over_days(&civ(Weekday::Mon, 10, 0, 0), &[], SEARCH_DAYS, |_, _| Some(
                0
            )),
            None
        );
    }

    #[test]
    fn whole_minutes_to_duration_nets_out_the_elapsed_seconds() {
        // One whole minute with 15s already elapsed is 45s remaining; the boundary case
        // (0s elapsed) is the full minute.
        assert_eq!(whole_minutes_to_duration(1, 15), Duration::from_secs(45));
        assert_eq!(whole_minutes_to_duration(2, 0), Duration::from_secs(120));
    }

    #[test]
    fn weekday_succ_cycles_mon_to_sun() {
        assert_eq!(Weekday::Mon.succ(), Weekday::Tue);
        assert_eq!(Weekday::Sun.succ(), Weekday::Mon);
    }

    #[test]
    fn civil_time_minute_and_second_helpers() {
        let c = civ(Weekday::Wed, 13, 30, 45);
        assert_eq!(c.minutes_of_day(), 13 * 60 + 30);
        assert_eq!(c.seconds_into_minute(), 45);
    }
}
