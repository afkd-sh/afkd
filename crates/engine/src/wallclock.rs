//! The wall-clock seams: [`WallClock`], the engine's only calendar time source for the
//! schedules, which also places a schedule's civil minute in real time, and [`UnixClock`],
//! the real-time clock and the system zone's calendar `std:time` reads. Both are satisfied in
//! `afkd-system` and faked in tests, so the engine names no tz library and does no calendar
//! rendering itself.

use std::fmt;

use afkd_lang::consts::Zone;

pub use afkd_lang::consts::UNIX_SECONDS;

/// A broken-down civil date-time in some named zone, as [`WallClock`] returns it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CivilTime {
    /// Calendar year.
    pub year: i32,
    /// Month of year, `1..=12`.
    pub month: u8,
    /// Day of month, `1..=31`.
    pub day: u8,
    /// Hour of day, `0..=23`.
    pub hour: u8,
    /// Minute of hour, `0..=59`.
    pub minute: u8,
    /// Second of minute, `0..=59`.
    pub second: u8,
    /// Day of the week this civil date falls on.
    pub weekday: Weekday,
    /// The zone's offset from UTC at this reading, in seconds east.
    pub utc_offset: i32,
}

impl CivilTime {
    /// The time of day as whole minutes since midnight.
    pub(crate) fn minutes_of_day(&self) -> u32 {
        u32::from(self.hour) * 60 + u32::from(self.minute)
    }

    /// This reading's date and minute, without its second or offset.
    pub(crate) fn minute_of(&self) -> CivilMinute {
        CivilMinute {
            year: self.year,
            month: self.month,
            day: self.day,
            hour: self.hour,
            minute: self.minute,
        }
    }

    /// The seconds elapsed past the current minute boundary.
    pub(crate) fn seconds_into_minute(&self) -> u32 {
        u32::from(self.second)
    }
}

/// A date and a minute of the day in some zone, with no offset: what a schedule names
/// before a [`WallClock`] places it in time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CivilMinute {
    /// Calendar year.
    pub year: i32,
    /// Month of year, `1..=12`.
    pub month: u8,
    /// Day of month, `1..=31`.
    pub day: u8,
    /// Hour of day, `0..=23`.
    pub hour: u8,
    /// Minute of hour, `0..=59`.
    pub minute: u8,
}

/// A day of the week, Monday first as the language's `day` list orders them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Weekday {
    /// Monday.
    Mon,
    /// Tuesday.
    Tue,
    /// Wednesday.
    Wed,
    /// Thursday.
    Thu,
    /// Friday.
    Fri,
    /// Saturday.
    Sat,
    /// Sunday.
    Sun,
}

impl Weekday {
    /// Every weekday, Monday first.
    pub const ALL: [Self; 7] = [
        Self::Mon,
        Self::Tue,
        Self::Wed,
        Self::Thu,
        Self::Fri,
        Self::Sat,
        Self::Sun,
    ];

    /// This weekday's Monday-first `0..=6` ordinal.
    #[must_use]
    pub fn index(self) -> u8 {
        self as u8
    }

    /// The next weekday, Sunday wrapping to Monday.
    pub(crate) fn succ(self) -> Self {
        Self::ALL[(self as usize + 1) % 7]
    }
}

/// A fakeable wall clock: "what civil time is it in zone `tz`?", and "when does zone `tz`'s
/// clock read this minute?".
pub trait WallClock {
    /// The current civil date-time in IANA zone `tz`; an empty or unknown zone falls back to
    /// the system-local one.
    fn civil_now(&self, tz: &str) -> CivilTime;

    /// The first instant, in whole seconds since the epoch, at which zone `tz`'s clock reads
    /// `at` or later: an ordinary minute's one instant, the first of the two a fall-back
    /// repeats, and the change of offset itself for a minute a spring-forward skips. The zone
    /// is resolved as [`Self::civil_now`] resolves it.
    fn first_instant(&self, tz: &str, at: CivilMinute) -> i64;
}

/// One reading of the real-time clock for `time.now`, or a second `std:time` made: whole
/// seconds since the epoch, and the same second as RFC 3339 in the system zone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnixTime {
    /// Whole seconds since 1970-01-01T00:00:00Z.
    pub seconds: i64,
    /// [`Self::seconds`] as RFC 3339 in the system zone, its offset always numeric:
    /// `+00:00` in UTC, never `Z`.
    pub rfc3339: String,
}

/// A fakeable real-time clock, what `time.now` reads, and the system zone's calendar the
/// other `std:time` calls read. Each `seconds` a method takes lies in [`UNIX_SECONDS`].
pub trait UnixClock {
    /// The current instant.
    fn unix_now(&self) -> UnixTime;

    /// The reading of second `seconds`.
    fn at(&self, seconds: i64) -> UnixTime;

    /// Second `seconds` written by the strftime `layout`, in the system zone; a `%` that
    /// names no conversion is written as it is.
    fn format(&self, seconds: i64, layout: &str) -> String;

    /// The second `text` names when read by the strptime `layout`, in the system zone when
    /// `text` gives no offset or zone of its own.
    ///
    /// # Errors
    ///
    /// Why `text` does not match `layout`, or names no date.
    fn parse(&self, text: &str, layout: &str) -> Result<i64, String>;

    /// The first second of the system zone's date at second `seconds`.
    fn start_of_day(&self, seconds: i64) -> i64;

    /// The system zone's day of the week at second `seconds`.
    fn weekday(&self, seconds: i64) -> Weekday;
}

/// A [`UnixClock`]'s calendar as the zone a call at load reads (§14.8): `time.format`,
/// `weekday` and `parse` and the text of a time made at load compute through the clock's
/// code, so they give what a run's call gives.
#[derive(Clone, Copy)]
pub struct ClockZone<'c>(pub &'c dyn UnixClock);

impl fmt::Debug for ClockZone<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClockZone").finish_non_exhaustive()
    }
}

impl Zone for ClockZone<'_> {
    fn rfc3339(&self, seconds: i64) -> String {
        self.0.at(seconds).rfc3339
    }

    fn format(&self, seconds: i64, layout: &str) -> String {
        self.0.format(seconds, layout)
    }

    fn parse(&self, text: &str, layout: &str) -> Result<i64, String> {
        self.0.parse(text, layout)
    }

    fn weekday(&self, seconds: i64) -> u8 {
        self.0.weekday(seconds).index()
    }
}
