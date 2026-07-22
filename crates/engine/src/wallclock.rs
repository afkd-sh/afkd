//! The wall-clock seam: the engine's only **calendar** time source.
//!
//! The monotonic [`Clock`](crate::clock::Clock) stays calendar-blind — it answers
//! *how much time has passed*, never *what civil time is it*. The `daily`/`hourly`
//! triggers need the latter to compute the gap to their next firing instant, so the
//! engine gains a second, narrow seam: [`WallClock`]. Exactly like `Clock`, the
//! trait is defined here (pure engine) and satisfied in the effectful adapter crate
//! (`afkd-system`, over an IANA tz database), and faked in tests — so the schedule
//! arithmetic is unit-testable with zero real time, zone files, or sleeps.
//!
//! The seam returns a [`CivilTime`]: a plain broken-down date-time in a named zone.
//! It names no tz library; turning an IANA zone name + the OS clock into a
//! `CivilTime` is the adapter's job (ADR-0016 §5).

/// A broken-down civil (wall-clock) date-time in some named zone — the value the
/// [`WallClock`] seam returns.
///
/// This is a dumb data carrier: the adapter fills it from a real zone + clock, the
/// schedule arithmetic reads it. It holds only what `daily`/`hourly` scheduling
/// needs — the date, the time-of-day, and the weekday — and names no tz library.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CivilTime {
    /// Calendar year (e.g. `2026`).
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
    /// The time-of-day as whole minutes since midnight (`0..=1439`), the unit the
    /// schedule arithmetic compares `at` targets against.
    pub(crate) fn minutes_of_day(&self) -> u32 {
        u32::from(self.hour) * 60 + u32::from(self.minute)
    }

    /// The seconds elapsed past the current minute boundary (`0..=59`), used to
    /// align a fire onto the exact start of a target minute.
    pub(crate) fn seconds_into_minute(&self) -> u32 {
        u32::from(self.second)
    }
}

/// A day of the week. Ordered Monday-first to match the DSL `days` flag-list order
/// (`mon tue wed thu fri sat sun`).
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
    /// This weekday's Monday-first `0..=6` ordinal — the same index the DSL `days`
    /// flag-list order encodes. The `monthly` ordinal-weekday arithmetic counts
    /// residues mod 7 in this basis (ADR-0054).
    pub fn index(self) -> u8 {
        self as u8
    }

    /// The next weekday in the Mon→Sun cycle (Sun wraps to Mon). Used by the
    /// schedule arithmetic to step forward day by day looking for the next allowed
    /// `days` slot.
    pub(crate) fn succ(self) -> Weekday {
        match self {
            Weekday::Mon => Weekday::Tue,
            Weekday::Tue => Weekday::Wed,
            Weekday::Wed => Weekday::Thu,
            Weekday::Thu => Weekday::Fri,
            Weekday::Fri => Weekday::Sat,
            Weekday::Sat => Weekday::Sun,
            Weekday::Sun => Weekday::Mon,
        }
    }
}

/// A fakeable wall-clock: the engine's only **calendar** time source.
///
/// Defined here, satisfied in the adapter (`afkd-system`, over an IANA database),
/// faked in tests — the same SoC the monotonic [`Clock`](crate::clock::Clock)
/// draws. The engine never names a tz library; it only asks "what civil time is it
/// in zone `tz`?" and the adapter answers.
pub trait WallClock {
    /// The current civil date-time in IANA zone `tz` (e.g. `"Europe/Amsterdam"`).
    /// An empty or unknown zone name is the adapter's concern to resolve (it
    /// falls back to the system-local zone).
    fn civil_now(&self, tz: &str) -> CivilTime;
}
