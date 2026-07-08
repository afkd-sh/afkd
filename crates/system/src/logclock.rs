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

    /// The projection yields **local** civil time, with the millisecond
    /// truncated from the sub-second part — proved against a fixed instant.
    #[test]
    fn projects_local_time_to_the_millisecond() {
        // 2026-06-24T12:00:00.123456789Z is 14:00:00.123 in Amsterdam (CEST, +02:00).
        let zone = TimeZone::get("Europe/Amsterdam").expect("zone in the bundled db");
        let t = parts_at(ts("2026-06-24T12:00:00.123456789Z"), &zone);
        assert_eq!(t.year, 2026);
        assert_eq!(t.month, 6);
        assert_eq!(t.day, 24);
        assert_eq!(t.hour, 14); // +02:00 summer offset (local time)
        assert_eq!(t.minute, 0);
        assert_eq!(t.second, 0);
        assert_eq!(t.millis, 123); // 123_456_789ns truncated to whole ms
    }

    /// Millisecond truncation is exact at the boundaries.
    #[test]
    fn truncates_subsecond_to_milliseconds() {
        let zone = TimeZone::get("UTC").expect("UTC");
        assert_eq!(
            parts_at(ts("2026-06-24T00:00:00.123000000Z"), &zone).millis,
            123
        );
        assert_eq!(
            parts_at(ts("2026-06-24T00:00:00.007000000Z"), &zone).millis,
            7
        );
        assert_eq!(
            parts_at(ts("2026-06-24T00:00:00.000999999Z"), &zone).millis,
            0
        );
        assert_eq!(parts_at(ts("2026-06-24T00:00:00Z"), &zone).millis, 0);
    }

    /// A UTC fixed instant projects unshifted (a control for the local-shift test).
    #[test]
    fn utc_zone_keeps_the_instant_unshifted() {
        let zone = TimeZone::get("UTC").expect("UTC");
        let t = parts_at(ts("2026-06-24T09:30:45.500Z"), &zone);
        assert_eq!(t.hour, 9);
        assert_eq!(t.minute, 30);
        assert_eq!(t.second, 45);
        assert_eq!(t.millis, 500);
    }

    /// The `Default` impl builds a functioning clock, indistinguishable from
    /// `new()`: a read yields a plausible current stamp (covers the `Default` body,
    /// the derive-equivalent public constructor).
    #[test]
    fn default_builds_a_functioning_clock() {
        let t = SystemLogClock::default().now_local();
        assert!(t.year >= 2024);
        assert!(t.month >= 1 && t.month <= 12);
        assert!(t.day >= 1 && t.day <= 31);
        assert!(t.hour <= 23);
        assert!(t.minute <= 59);
        assert!(t.second <= 59);
        assert!(t.millis <= 999);
    }

    /// Smoke-test the real path: a read fills plausible fields and does not panic
    /// (mirrors `SystemWallClock`'s real-clock smoke test).
    #[test]
    fn now_local_reads_the_real_clock() {
        let t = SystemLogClock::new().now_local();
        assert!(t.year >= 2024);
        assert!(t.month >= 1 && t.month <= 12);
        assert!(t.day >= 1 && t.day <= 31);
        assert!(t.hour <= 23);
        assert!(t.minute <= 59);
        assert!(t.second <= 59);
        assert!(t.millis <= 999);
    }
}
