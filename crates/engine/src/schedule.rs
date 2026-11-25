//! Pure schedule arithmetic for the wall-clock triggers (`daily`/`hourly`/`monthly`):
//! given the configured settings and the current [`CivilTime`], how long until the next
//! run instant (ADR-0048). It touches no real time, so it is tested with a fake clock.
//!
//! The search walks civil targets but measures each wait from the target's real instant,
//! as the wall clock places it, so a wait across a change of offset is as long as the clock
//! really takes. That placement decides DST: a target a spring-forward skips runs at the
//! change, the day's first real minute after it, and one a fall-back repeats runs only on
//! its first occurrence.

use std::time::Duration;

use crate::wallclock::{CivilMinute, CivilTime, Weekday};

/// The bound on a single wait the wall-clock triggers issue: over a longer gap the loop
/// wakes at this cadence and recomputes, so clock drift cannot accumulate past one
/// recheck. It cannot notice a target the host slept across; the drive loop's `pending`
/// target does that, via [`target_instant`].
pub(crate) const MAX_WAIT: Duration = Duration::from_secs(60);

/// The result of a next-run computation: how long to wait, and whether that wait reaches
/// the target or is only a capped drift-recheck step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NextRun {
    /// How long to wait before the next clock read (capped at [`MAX_WAIT`]).
    pub gap: Duration,
    /// Whether waiting `gap` lands exactly on a run instant rather than a recheck step.
    pub reached: bool,
}

/// The days the schedule search scans before waiting one capped step: a week plus one for
/// the same-day wrap, so a config allowing no day degrades to a bounded re-poll.
const SEARCH_DAYS: u32 = 8;

/// The months the `monthly` search walks from `now`'s own month. A `Fifth_<Weekday>` may
/// next occur at offset 4, one past this horizon: then `next_in` is `None` until `now`
/// rolls into the next month, so only the uncapped countdown is briefly absent and the
/// run still happens on time.
const SEARCH_MONTHS: u32 = 4;

/// A validated `daily` schedule: one or more times of day, on allowed weekdays, in a zone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DailySchedule {
    /// Target times of day as minutes since midnight, sorted and de-duplicated; non-empty.
    targets: Vec<u32>,
    /// Allowed weekdays; a target only runs on a day in this set.
    days: Vec<Weekday>,
    /// The IANA zone name passed to `civil_now` (empty ⇒ system-local).
    tz: String,
}

/// A validated `hourly` schedule: one or more minutes past each hour, optionally within
/// an active window, on allowed weekdays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HourlySchedule {
    /// Target minutes past the hour, sorted and de-duplicated; non-empty.
    minutes: Vec<u8>,
    /// Optional active window `[start, end)` in minutes since midnight; `None` is all day.
    window: Option<(u32, u32)>,
    /// Allowed weekdays.
    days: Vec<Weekday>,
    /// The IANA zone name passed to `civil_now` (empty ⇒ system-local).
    tz: String,
}

/// A validated wall-clock schedule, the one a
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
    #[must_use]
    pub fn tz(&self) -> &str {
        match self {
            Self::Daily(s) => &s.tz,
            Self::Hourly(s) => &s.tz,
            Self::Monthly(s) => &s.tz,
        }
    }

    /// The gap from `now` to the next run instant, strictly after `now`'s minute since the
    /// loop already ran that one. `place` puts a civil minute in real time, as
    /// [`first_instant`](crate::wallclock::WallClock::first_instant) does in this schedule's
    /// zone. Capped at [`MAX_WAIT`], and a capped re-poll when no slot is found in the
    /// horizon, so the loop never spins or blocks forever.
    pub(crate) fn next_gap(&self, now: &CivilTime, place: &dyn Fn(CivilMinute) -> i64) -> NextRun {
        match self.next_instant(now, place) {
            Some(at) => gap_to(seconds_until(now, at)),
            None => NextRun {
                gap: MAX_WAIT,
                reached: false,
            },
        }
    }

    /// The uncapped remaining to the next run instant, the countdown the dashboard shows, or
    /// `None` when no slot is reachable. Shares [`Self::next_instant`] with `next_gap`, so
    /// the two never disagree about when.
    pub(crate) fn next_in(
        &self,
        now: &CivilTime,
        place: &dyn Fn(CivilMinute) -> i64,
    ) -> Option<Duration> {
        self.next_instant(now, place)
            .map(|at| Duration::from_secs(seconds_until(now, at)))
    }

    /// The seconds since the epoch of the soonest run strictly after the start of `now`'s
    /// minute, or `None`.
    fn next_instant(&self, now: &CivilTime, place: &dyn Fn(CivilMinute) -> i64) -> Option<i64> {
        match self {
            Self::Daily(s) => {
                next_instant_over_days(now, &s.days, SEARCH_DAYS, place, |m, same_day| {
                    s.candidates(m, same_day)
                })
            }
            Self::Hourly(s) => {
                next_instant_over_days(now, &s.days, SEARCH_DAYS, place, |m, same_day| {
                    s.candidates(m, same_day)
                })
            }
            Self::Monthly(s) => s.next_instant(now, place),
        }
    }
}

impl DailySchedule {
    /// Builds a daily schedule from target minutes-of-day, allowed days and a zone; empty
    /// `days` means every day.
    #[must_use]
    pub fn new(targets: Vec<u32>, days: Vec<Weekday>, tz: String) -> Self {
        let targets = sorted_unique(targets);
        let days = if days.is_empty() {
            Weekday::ALL.to_vec()
        } else {
            days
        };
        Self { targets, days, tz }
    }

    /// The run minutes-of-day on a candidate day, ascending: those strictly after the current
    /// minute on the same day, every target on a later day.
    fn candidates(&self, day_minutes: u32, same_day: bool) -> Vec<u32> {
        self.targets
            .iter()
            .copied()
            .filter(|&t| !same_day || t > day_minutes)
            .collect()
    }
}

impl HourlySchedule {
    /// Builds an hourly schedule from minutes past the hour, an optional window, allowed days
    /// and a zone; empty `days` means every day.
    #[must_use]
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

    /// The run minutes-of-day on a candidate day, ascending, as [`DailySchedule`]'s.
    fn candidates(&self, day_minutes: u32, same_day: bool) -> Vec<u32> {
        let mut targets = self.day_targets();
        targets.retain(|&t| !same_day || t > day_minutes);
        targets
    }

    /// Every run minute-of-day: each `at` minute in every hour, kept if inside the window.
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

    /// Whether a minute-of-day is inside the half-open window; always true with none set.
    fn in_window(&self, minute_of_day: u32) -> bool {
        match self.window {
            None => true,
            Some((start, end)) => minute_of_day >= start && minute_of_day < end,
        }
    }
}

/// Which occurrence of a weekday within a month an [`OrdinalDay`] selects.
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
    /// The 5th such weekday, which a named weekday lacks in some months; 20 business days
    /// fit even a 28-day month, so over [`DayTarget::Business`] it always exists.
    Fifth,
    /// The final such weekday, whichever occurrence that is. Always exists.
    Last,
}

/// Which days an [`OrdinalDay`]'s occurrences are counted over: one named weekday or the
/// Mon–Fri business days.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DayTarget {
    /// One weekday: `First_Mon` counts Mondays.
    Named(Weekday),
    /// The Mon–Fri class: `First_Weekday` counts business days.
    Business,
}

/// An ordinal weekday target, "the first Monday" or "the first business day", resolved
/// per month by [`resolve_ordinal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct OrdinalDay {
    /// Which occurrence within the month.
    pub nth: Nth,
    /// The days the occurrence is counted over.
    pub target: DayTarget,
}

/// A validated `monthly` schedule: times of day on days-of-month, `Last`, and ordinal
/// weekdays, whose union is each month's run set, in a zone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonthlySchedule {
    /// Target times of day in minutes since midnight, sorted and de-duplicated; non-empty.
    at: Vec<u32>,
    /// Numeric target days-of-month, sorted and de-duplicated; empty with only
    /// `last`/`ordinals`.
    days: Vec<u8>,
    /// Whether to also run on each month's real last day (`day Last`).
    last: bool,
    /// Ordinal-weekday targets, sorted/de-duplicated. Resolved per month.
    ordinals: Vec<OrdinalDay>,
    /// The IANA zone name passed to `civil_now` (empty ⇒ system-local).
    tz: String,
}

impl MonthlySchedule {
    /// Builds a monthly schedule; `at`, `days` and `ordinals` are sorted and de-duplicated
    /// so the search is monotonic.
    #[must_use]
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

    /// The seconds since the epoch of the soonest run strictly after the start of `now`'s
    /// minute, walking month by month, or `None` within [`SEARCH_MONTHS`]. A month lacking a
    /// configured day is skipped, never clamped.
    fn next_instant(&self, now: &CivilTime, place: &dyn Fn(CivilMinute) -> i64) -> Option<i64> {
        let after = minute_start(now);
        let now_serial = days_from_civil(now.year, now.month, now.day);
        let now_minutes = i64::from(now.minutes_of_day());
        for offset in 0..SEARCH_MONTHS {
            let (year, month) = advance_month(now.year, now.month, offset);
            for day in self.run_days(year, month) {
                let target_serial = days_from_civil(year, month, day);
                for &at in &self.at {
                    // Days and `at` both ascend, and so do their instants, so the first one
                    // after now's minute is the soonest. A civil minute at or before now's
                    // places at or before it, so only a later one is placed.
                    let gap = (target_serial - now_serial) * 1440 + i64::from(at) - now_minutes;
                    if gap > 0 {
                        let instant = place(civil_minute((year, month, day), at));
                        if instant > after {
                            return Some(instant);
                        }
                    }
                }
            }
        }
        None
    }

    /// The union of this schedule's run days in `(year, month)`, ascending and de-duplicated.
    /// A day that does not occur contributes nothing, so `day 31` skips February; a day named
    /// twice runs once.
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

/// The Monday-first weekday index of the 1st of `(year, month)`; the epoch was a
/// Thursday.
fn weekday_of_first(year: i32, month: u8) -> u8 {
    (days_from_civil(year, month, 1) + 3).rem_euclid(7) as u8
}

/// The day-of-month an [`OrdinalDay`] resolves to in `(year, month)`, or `None` for a
/// named weekday's missing fifth. The month's matching days are walked once, which covers
/// the business-day class that no single-residue closed form can express.
fn resolve_ordinal(year: i32, month: u8, od: OrdinalDay) -> Option<u8> {
    let dim = days_in_month(year, month);
    let first_wd = weekday_of_first(year, month);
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
        // The range is double-ended, so the last match is found walking back from the end.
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
        2 if is_leap_year(year) => 29,
        2 => 28,
        // April, June, September and November, since month is validated 1..=12.
        _ => 30,
    }
}

/// The proleptic-Gregorian leap-year rule: divisible by 4, except centuries not
/// divisible by 400.
fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

/// A serial day number for a proleptic-Gregorian date (Howard Hinnant's
/// `days_from_civil`); only differences are used, so the 1970 epoch is immaterial.
pub(crate) fn days_from_civil(year: i32, month: u8, day: u8) -> i64 {
    let month = i64::from(month);
    let day = i64::from(day);
    // Shift the year so March is the first month (leap day lands at the year's end).
    let y = i64::from(year) - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400; // year of era, [0, 399]
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // day of era, [0, 146096]
    era * 146_097 + doe - 719_468
}

/// The proleptic-Gregorian date of serial day `z`, the inverse of [`days_from_civil`]
/// (Howard Hinnant's `civil_from_days`).
fn civil_from_days(z: i64) -> (i32, u8, u8) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // day of era, [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // year of era, [0, 399]
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // day of the March-first year
    let mp = (5 * doy + 2) / 153; // month from March, [0, 11]
    let day = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u8;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year as i32, month, day)
}

/// The seconds since the epoch at which a UTC clock reads minute `at`: the minute's own
/// count, before any zone places it.
pub(crate) fn utc_seconds(at: CivilMinute) -> i64 {
    days_from_civil(at.year, at.month, at.day) * 86_400
        + i64::from(at.hour) * 3600
        + i64::from(at.minute) * 60
}

/// The seconds since the epoch of reading `now`, through the offset it was read under.
pub(crate) fn unix_seconds(now: &CivilTime) -> i64 {
    utc_seconds(now.minute_of()) + i64::from(now.second) - i64::from(now.utc_offset)
}

/// The real minute a reading falls in, counted from the epoch: the key the drive loop's
/// last-run ratchet compares to suppress a rerun after a backward wall-clock jump. A change
/// of offset does not move it, so it rises across a fall-back too.
pub(crate) fn instant_serial(t: &CivilTime) -> i64 {
    unix_seconds(t).div_euclid(60)
}

/// The [`instant_serial`] a reaching wait lands on, derived from the gap rather than
/// assuming one minute. Meaningful only when `next.reached`.
pub(crate) fn run_instant(now: &CivilTime, next: &NextRun) -> i64 {
    target_instant(now, next.gap)
}

/// The [`instant_serial`] a gap of `until` from `now` lands on; shared with
/// [`run_instant`] so the capped and uncapped keys cannot drift apart.
pub(crate) fn target_instant(now: &CivilTime, until: Duration) -> i64 {
    (unix_seconds(now) + until.as_secs() as i64).div_euclid(60)
}

/// The seconds since the epoch of the first allowed-day slot within `horizon` days strictly
/// after the start of `now`'s minute, or `None`. `candidates(day_minutes, same_day)` lists a
/// day's run minutes, ascending; the same-day ones are strictly after `now`'s. A candidate
/// `place` puts at or before now's minute, one a fall-back repeats whose first reading has
/// passed, is skipped.
fn next_instant_over_days(
    now: &CivilTime,
    days: &[Weekday],
    horizon: u32,
    place: &dyn Fn(CivilMinute) -> i64,
    candidates: impl Fn(u32, bool) -> Vec<u32>,
) -> Option<i64> {
    let after = minute_start(now);
    let today = days_from_civil(now.year, now.month, now.day);
    let now_minutes = now.minutes_of_day();
    let mut weekday = now.weekday;
    for offset in 0..horizon {
        if days.contains(&weekday) {
            let date = civil_from_days(today + i64::from(offset));
            // Ascending minutes place at ascending instants, so the first after now's minute
            // is the soonest.
            let soonest = candidates(now_minutes, offset == 0)
                .into_iter()
                .map(|target| place(civil_minute(date, target)))
                .find(|&instant| instant > after);
            if soonest.is_some() {
                return soonest;
            }
        }
        weekday = weekday.succ();
    }
    None
}

/// Minute-of-day `minute_of_day` on `(year, month, day)`.
fn civil_minute((year, month, day): (i32, u8, u8), minute_of_day: u32) -> CivilMinute {
    CivilMinute {
        year,
        month,
        day,
        hour: (minute_of_day / 60) as u8,
        minute: (minute_of_day % 60) as u8,
    }
}

/// The seconds since the epoch at which `now`'s minute began.
fn minute_start(now: &CivilTime) -> i64 {
    unix_seconds(now) - i64::from(now.seconds_into_minute())
}

/// The whole seconds from reading `now` to instant `at`; none once `at` has passed.
fn seconds_until(now: &CivilTime, at: i64) -> u64 {
    u64::try_from(at - unix_seconds(now)).unwrap_or(0)
}

/// Turns the seconds remaining to a run instant into a [`NextRun`]: reaching when it fits
/// inside [`MAX_WAIT`], else a capped recheck. A zero remaining is a capped re-poll, so the
/// loop never busy-loops or double-runs.
fn gap_to(remaining: u64) -> NextRun {
    let cap = MAX_WAIT.as_secs();
    if remaining == 0 || remaining > cap {
        // At the boundary (re-poll, do not run), or still far (one capped step).
        NextRun {
            gap: MAX_WAIT,
            reached: false,
        }
    } else {
        NextRun {
            gap: Duration::from_secs(remaining),
            reached: true,
        }
    }
}

/// Sorts and de-duplicates a target list, keeping the schedule search monotonic.
fn sorted_unique<T: Ord>(mut v: Vec<T>) -> Vec<T> {
    v.sort_unstable();
    v.dedup();
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{FakeWallClock, ZoneShift};
    use crate::wallclock::{WallClock, Weekday};

    /// Builds a UTC `CivilTime` for tests at a given weekday + h:m:s (the date is fixed and
    /// the weekday walked on its own, and in UTC no gap depends on the date).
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
            utc_offset: 0,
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

    /// Shorthand for an ordinal target over the Mon–Fri class (`First_Weekday`).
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
                (
                    sched.next_gap(&now, &utc_seconds),
                    sched.next_in(&now, &utc_seconds)
                ),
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
            // The decisive case: `daily 03:00` at 22:29 is a 60s drift step to the loop and 4h31m
            // to the column.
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
                "the union: day 1 and First_Mon",
                union(),
                civ_on(2026, 6, 1, 8, 59, 30),
                reaching(30),
                Some(30),
            ),
            (
                "the union: Last_Fri",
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
                "Fourth_Mon",
                monthly(&[540], &[], false, &[od(Fourth, Mon)]),
                civ_on(2026, 4, 27, 8, 59, 30),
                reaching(30),
                Some(30),
            ),
            (
                "Last_Mon",
                monthly(&[540], &[], false, &[od(Last, Mon)]),
                civ_on(2026, 4, 27, 8, 59, 30),
                reaching(30),
                Some(30),
            ),
            (
                "no Fifth_Mon in April",
                monthly(&[540], &[], false, &[od(Fifth, Mon)]),
                civ_on(2026, 4, 27, 8, 59, 30),
                capped(),
                Some(63 * DAY + 30),
            ),
            // A non-leap February starting on a Monday: `Last_Mon == Fourth_Mon`.
            (
                "Last_Mon is Fourth_Mon",
                monthly(&[540], &[], false, &[od(Last, Mon)]),
                civ_on(2027, 2, 22, 8, 59, 30),
                reaching(30),
                Some(30),
            ),
            (
                "no Fifth_Mon in February",
                monthly(&[540], &[], false, &[od(Fifth, Mon)]),
                civ_on(2027, 2, 22, 8, 59, 30),
                capped(),
                Some(35 * DAY + 30),
            ),
            (
                "Fifth_Thu in a leap February",
                monthly(&[540], &[], false, &[od(Fifth, Thu)]),
                civ_on(2024, 2, 29, 8, 59, 30),
                reaching(30),
                Some(30),
            ),
            (
                "Fifth_Sun in a 31-day May",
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
                "Fifth_Fri, just past the run",
                monthly(&[540], &[], false, &[od(Fifth, Fri)]),
                civ_on(2026, 1, 30, 9, 0, 30),
                capped(),
                None,
            ),
            (
                "Fifth_Fri, late in the run month",
                monthly(&[540], &[], false, &[od(Fifth, Fri)]),
                civ_on(2026, 1, 31, 23, 59, 0),
                capped(),
                None,
            ),
            (
                "Fifth_Fri, back in range",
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
            // Aug 2026 opens on a Saturday: `First_Weekday` is the 3rd, not the 1st.
            (
                "First_Weekday",
                monthly(&[540], &[], false, &[od_class(First)]),
                civ_on(2026, 8, 3, 8, 59, 30),
                reaching(30),
                Some(30),
            ),
            (
                "First_Weekday skips a Saturday 1st",
                monthly(&[540], &[], false, &[od_class(First)]),
                civ_on(2026, 8, 1, 8, 59, 30),
                capped(),
                Some(2 * DAY + 30),
            ),
            // May 2026 ends on a Sunday, June 2026 on a Tuesday.
            (
                "Last_Weekday, May",
                monthly(&[540], &[], false, &[od_class(Last)]),
                civ_on(2026, 5, 29, 8, 59, 30),
                reaching(30),
                Some(30),
            ),
            (
                "Last_Weekday, June",
                monthly(&[540], &[], false, &[od_class(Last)]),
                civ_on(2026, 6, 30, 8, 59, 30),
                reaching(30),
                Some(30),
            ),
            (
                "Last_Weekday skips a Sunday 31st",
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
            let next = sched.next_gap(&now, &utc_seconds);
            assert!(next.reached, "{now:?}");
            assert_eq!(run_instant(&now, &next), instant_serial(&target), "{now:?}");
            assert_eq!(target_instant(&now, next.gap), run_instant(&now, &next));
        }

        // Capped and cross-midnight: Mon 23:00 with a 02:00 target. The gap is a 60s
        // drift step, so `run_instant` names a minute that is not a run instant at
        // all; the uncapped `next_in` lands on tomorrow's 02:00.
        let overnight = daily(&[120], &Weekday::ALL);
        let now = civ_on(2026, 6, 22, 23, 0, 0);
        let next = overnight.next_gap(&now, &utc_seconds);
        assert!(!next.reached, "the 3h target is a capped drift step");
        let until = overnight
            .next_in(&now, &utc_seconds)
            .expect("a reachable slot");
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
            .next_in(&now, &utc_seconds)
            .expect("a reachable slot");
        assert_eq!(
            target_instant(&now, until),
            instant_serial(&civ_on(2026, 2, 1, 2, 0, 0)),
        );

        // A partial minute already elapsed still lands on the target minute boundary.
        let now = civ_on(2026, 6, 22, 23, 0, 47);
        let until = overnight
            .next_in(&now, &utc_seconds)
            .expect("a reachable slot");
        assert_eq!(
            target_instant(&now, until),
            instant_serial(&civ_on(2026, 6, 23, 2, 0, 0)),
        );
    }

    /// A reading on `(year, month, day)`, a Sunday, at `hour:minute:second` under
    /// `utc_offset` seconds east of UTC.
    fn sunday(
        (year, month, day): (i32, u8, u8),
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
            weekday: Weekday::Sun,
            utc_offset,
        }
    }

    /// Central Europe's change of offset at 01:00 UTC on `date`, from `before` to `after`
    /// seconds east.
    fn shift_on((year, month, day): (i32, u8, u8), before: i32, after: i32) -> ZoneShift {
        ZoneShift {
            at: days_from_civil(year, month, day) * 86_400 + 3600,
            before,
            after,
        }
    }

    /// Every wait is measured to the target's real instant, as the zone places it: across a
    /// spring-forward the clock reaches 03:00 an hour sooner than the civil minutes say, and a
    /// minute it skips runs at the change, as does the hour it skips; across a fall-back 03:00
    /// is an hour further, and a repeated minute whose first reading has passed waits for the
    /// next day's.
    #[test]
    fn next_in_measures_real_seconds_across_a_change_of_offset() {
        let all = Weekday::ALL;
        let spring = (2027, 3, 28);
        let fall = (2026, 10, 25);
        let rows = [
            (
                "spring-forward, daily 03:00",
                daily(&[180], &all),
                sunday(spring, (1, 59, 30), 3600),
                shift_on(spring, 3600, 7200),
                reaching(30),
                30,
            ),
            (
                "spring-forward, daily 02:30",
                daily(&[150], &all),
                sunday(spring, (1, 59, 30), 3600),
                shift_on(spring, 3600, 7200),
                reaching(30),
                30,
            ),
            (
                "spring-forward, hourly :00",
                hourly(&[0], None, &all),
                sunday(spring, (1, 59, 30), 3600),
                shift_on(spring, 3600, 7200),
                reaching(30),
                30,
            ),
            (
                "spring-forward, monthly day 28 at 03:00",
                monthly(&[180], &[28], false, &[]),
                sunday(spring, (1, 59, 30), 3600),
                shift_on(spring, 3600, 7200),
                reaching(30),
                30,
            ),
            (
                "fall-back, daily 03:00",
                daily(&[180], &all),
                sunday(fall, (2, 59, 30), 7200),
                shift_on(fall, 7200, 3600),
                capped(),
                3630,
            ),
            (
                "fall-back, daily 02:30 from the second 02:29:30",
                daily(&[150], &all),
                sunday(fall, (2, 29, 30), 3600),
                shift_on(fall, 7200, 3600),
                capped(),
                86_430,
            ),
        ];
        for (label, sched, now, shift, gap, next_in) in rows {
            let wall = FakeWallClock::new([now]).with_shift(shift);
            let place = |at| wall.first_instant("", at);
            assert_eq!(
                (sched.next_gap(&now, &place), sched.next_in(&now, &place)),
                (gap, Some(Duration::from_secs(next_in))),
                "{label}"
            );
        }
    }

    /// `civil_from_days` inverts `days_from_civil` on every day of a span that holds leap
    /// days, a century that is not a leap year and one that is, and dates before the epoch.
    #[test]
    fn civil_from_days_inverts_days_from_civil() {
        let first = days_from_civil(1899, 12, 1);
        let last = days_from_civil(2101, 3, 1);
        let mut expected = (1899, 12, 1);
        for serial in first..=last {
            assert_eq!(civil_from_days(serial), expected, "serial {serial}");
            let (year, month, day) = expected;
            expected = if day < days_in_month(year, month) {
                (year, month, day + 1)
            } else if month < 12 {
                (year, month + 1, 1)
            } else {
                (year + 1, 1, 1)
            };
        }
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(days_from_civil(-4, 2, 29)), (-4, 2, 29));
    }

    #[test]
    fn instant_serial_is_strictly_monotonic_across_day_month_and_a_fall_back() {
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
        // The clock falls back from 02:59 CEST to 02:00 CET, and the serial still rises by one.
        let fall = (2026, 10, 25);
        assert_eq!(
            instant_serial(&sunday(fall, (2, 0, 0), 3600))
                - instant_serial(&sunday(fall, (2, 59, 0), 7200)),
            1
        );
    }

    /// The boundary cases of the cap: a target on the current boundary re-polls (not
    /// reaching) rather than busy-loop, and exactly `MAX_WAIT` (one whole minute, 0s in)
    /// reaches, the case that tells a true target from a drift step. A search with no
    /// allowed day (which the constructors never build, but which must terminate) finds
    /// no slot: a capped re-poll and no target, never a fabricated `0` (ADR-0070 §4).
    #[test]
    fn next_in_is_the_uncapped_target_next_gap_caps() {
        assert_eq!(gap_to(0), capped());
        assert_eq!(gap_to(60), reaching(60));
        assert_eq!(
            next_instant_over_days(
                &civ(Weekday::Mon, 10, 0, 0),
                &[],
                SEARCH_DAYS,
                &utc_seconds,
                |_, _| vec![0]
            ),
            None
        );
    }
}
