//! The wall-clock seams: [`WallClock`], the engine's only calendar time source for the
//! schedules, and [`UnixClock`], the instant `time.now` reads. Both are satisfied in
//! `afkd-system` and faked in tests, so the engine names no tz library and does no
//! calendar rendering itself.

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
}

impl CivilTime {
    /// The time of day as whole minutes since midnight.
    pub(crate) fn minutes_of_day(&self) -> u32 {
        u32::from(self.hour) * 60 + u32::from(self.minute)
    }

    /// The seconds elapsed past the current minute boundary.
    pub(crate) fn seconds_into_minute(&self) -> u32 {
        u32::from(self.second)
    }
}

/// A day of the week, Monday first as the DSL's `day` list orders them.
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
    pub const ALL: [Weekday; 7] = [
        Weekday::Mon,
        Weekday::Tue,
        Weekday::Wed,
        Weekday::Thu,
        Weekday::Fri,
        Weekday::Sat,
        Weekday::Sun,
    ];

    /// This weekday's Monday-first `0..=6` ordinal.
    pub fn index(self) -> u8 {
        self as u8
    }

    /// The next weekday, Sunday wrapping to Monday.
    pub(crate) fn succ(self) -> Weekday {
        Self::ALL[(self as usize + 1) % 7]
    }
}

/// A fakeable wall clock: "what civil time is it in zone `tz`?".
pub trait WallClock {
    /// The current civil date-time in IANA zone `tz`; an empty or unknown zone falls back to
    /// the system-local one.
    fn civil_now(&self, tz: &str) -> CivilTime;
}

/// One reading of the real-time clock for `time.now`: whole seconds since the epoch, and
/// the same second as RFC 3339 in the system zone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnixTime {
    /// Whole seconds since 1970-01-01T00:00:00Z.
    pub seconds: i64,
    /// [`Self::seconds`] as RFC 3339 in the system zone, its offset always numeric:
    /// `+00:00` in UTC, never `Z`.
    pub rfc3339: String,
}

/// A fakeable real-time clock, what `time.now` reads.
pub trait UnixClock {
    /// The current instant.
    fn unix_now(&self) -> UnixTime;
}
