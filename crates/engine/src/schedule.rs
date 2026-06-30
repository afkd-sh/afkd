//! Pure schedule arithmetic for the wall-clock triggers (`daily`/`hourly`) and the
//! shared no-overlap fire helper — all engine-side, all fakeable (ADR-0016 §2/§4/§5).
//!
//! The arithmetic answers one question: given the configured `at`/`days`/`between`
//! settings and the current [`CivilTime`] (from the [`WallClock`] seam), how long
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

/// A minute is cheap (one extra `civil_now` per minute of idle) yet keeps fire time
/// accurate to within the cadence.
pub const MAX_WAIT: Duration = Duration::from_secs(60);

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
pub struct NextFire {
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
    pub fn next_gap(&self, now: &CivilTime) -> NextFire {
        next_gap_over_days(now, &self.days, SEARCH_DAYS, |day_minutes, same_day| {
            self.targets
                .iter()
                .copied()
                .find(|&t| if same_day { t > day_minutes } else { true })
        })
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
    pub fn next_gap(&self, now: &CivilTime) -> NextFire {
        next_gap_over_days(now, &self.days, SEARCH_DAYS, |day_minutes, same_day| {
            self.day_targets()
                .into_iter()
                .find(|&t| if same_day { t > day_minutes } else { true })
        })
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
                let whole_minutes = target_abs.saturating_sub(now_abs);
                return gap_to_minute_boundary(whole_minutes, now.seconds_into_minute());
            }
        }
        weekday = weekday.succ();
    }
    // No slot inside the horizon (e.g. a degenerate empty-day set): wait one capped
    // step and re-evaluate rather than spin or block forever — never reaching.
    NextFire {
        gap: MAX_WAIT,
        reached: false,
    }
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
        // reaching (the loop will re-poll toward it).
        let sched = DailySchedule::new(vec![540, 810, 1020], all_days(), String::new());
        assert_eq!(sched.next_gap(&civ(Weekday::Mon, 10, 0, 0)), capped());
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
        // Only Tue allowed; now Mon 23:59:30, target 00:01 (=1). Next allowed day is
        // Tue (offset 1). The real gap is >1 day, so capped & not reaching.
        let sched = DailySchedule::new(vec![1], vec![Weekday::Tue], String::new());
        assert_eq!(sched.next_gap(&civ(Weekday::Mon, 23, 59, 30)), capped());
    }

    #[test]
    fn daily_no_target_left_today_uses_tomorrow() {
        // 09:00 only; now Mon 10:00 → no target left today, wraps to Tue 09:00.
        let sched = DailySchedule::new(vec![540], all_days(), String::new());
        assert_eq!(sched.next_gap(&civ(Weekday::Mon, 10, 0, 0)), capped()); // ~23h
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
        let sched = DailySchedule::new(vec![540], all_days(), "Europe/Amsterdam".into());
        assert_eq!(sched.tz(), "Europe/Amsterdam");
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
        // :15 only, now 10:20 → next is 11:15 = 55m, capped.
        let sched = HourlySchedule::new(vec![15], None, all_days(), String::new());
        assert_eq!(sched.next_gap(&civ(Weekday::Mon, 10, 20, 0)), capped());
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
