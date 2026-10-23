//! The real [`LogClock`] adapter: system-local civil time to the millisecond over
//! the OS clock and jiff's bundled IANA database.
//!
//! This is the log-line stamping counterpart of [`SystemWallClock`](crate::wallclock).
//! The engine defines the [`LogClock`] port; this adapter answers "what is the
//! system-local civil time *now*, to the millisecond?" by reading the real clock
//! ([`jiff::Timestamp::now`]) and projecting it into the system zone.
//!
//! The system [`TimeZone`] is resolved **once at construction** and cached, so each
//! per-line read is a cheap clock read + projection with **no per-line zone-database
//! resolution** — the hot-path constraint the stamp feature requires.
//!
//! The pure projection (a [`jiff::Timestamp`] + a resolved [`TimeZone`] → a
//! [`StampTime`]) is factored out so it is unit-tested against a fixed instant and a
//! fixed zone, with no dependence on the real wall clock.

use jiff::tz::TimeZone;
use jiff::Timestamp;

use afkd_engine::logclock::{LogClock, StampTime};

/// A [`LogClock`] reading the real OS clock and projecting into the system-local
/// zone (resolved once at construction).
#[derive(Debug, Clone)]
pub struct SystemLogClock {
    /// The system-local zone, resolved once so each `now_local` is a cheap read with
    /// no per-line zone-database lookup.
    zone: TimeZone,
}

impl SystemLogClock {
    /// Resolve the system-local zone once and cache it.
    pub fn new() -> Self {
        Self {
            zone: TimeZone::system(),
        }
    }
}

impl Default for SystemLogClock {
    fn default() -> Self {
        Self::new()
    }
}

impl LogClock for SystemLogClock {
    fn now_local(&self) -> StampTime {
        parts_at(Timestamp::now(), &self.zone)
    }
}

/// Project a [`Timestamp`] into `zone` as the engine's [`StampTime`] — the pure
/// half, unit-testable with a fixed instant and zone (no real clock). The
/// sub-second part is truncated to whole milliseconds.
fn parts_at(now: Timestamp, zone: &TimeZone) -> StampTime {
    let z = now.to_zoned(zone.clone());
    StampTime {
        year: i32::from(z.year()),
        month: z.month() as u8,
        day: z.day() as u8,
        hour: z.hour() as u8,
        minute: z.minute() as u8,
        second: z.second() as u8,
        // Truncate nanoseconds to whole milliseconds (`123_456_789ns` ⇒ `123`).
        millis: (z.subsec_nanosecond() / 1_000_000) as u16,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parse an RFC-3339 instant for the projection tests.
    fn ts(s: &str) -> Timestamp {
        s.parse().expect("a valid timestamp")
    }

    #[test]
    fn parts_at_projects_to_local_time_by_the_millisecond() {
        let stamp = |year, month, day, hour, minute, second, millis| StampTime {
            year,
            month,
            day,
            hour,
            minute,
            second,
            millis,
        };
        // (instant, zone, the stamp). The projection is LOCAL civil time — New York is
        // -04:00 in June — and the sub-second part is truncated to whole milliseconds,
        // exactly at the boundary.
        let cases = [
            (
                "2026-06-24T12:00:00.123456789Z",
                "America/New_York",
                stamp(2026, 6, 24, 8, 0, 0, 123),
            ),
            (
                "2026-06-24T00:00:00.123000000Z",
                "UTC",
                stamp(2026, 6, 24, 0, 0, 0, 123),
            ),
            (
                "2026-06-24T00:00:00.000999999Z",
                "UTC",
                stamp(2026, 6, 24, 0, 0, 0, 0),
            ),
        ];
        for (instant, zone, expected) in cases {
            let zone = TimeZone::get(zone).expect("zone in the tz database");
            assert_eq!(parts_at(ts(instant), &zone), expected, "{instant}");
        }
    }
}
