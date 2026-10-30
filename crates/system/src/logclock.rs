//! The real [`LogClock`] adapter: system-local civil time to the millisecond over the OS
//! clock and jiff, the zone resolved once at construction so a per-line read does no
//! zone-database lookup.

use jiff::tz::TimeZone;
use jiff::Timestamp;

use afkd_engine::logclock::{LogClock, StampTime};

/// A [`LogClock`] reading the real OS clock in the system-local zone.
#[derive(Debug, Clone)]
pub struct SystemLogClock {
    /// The system-local zone, resolved once.
    zone: TimeZone,
}

impl SystemLogClock {
    /// Resolves the system-local zone once and caches it.
    #[must_use]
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

/// Projects a [`Timestamp`] into `zone` as a [`StampTime`], sub-seconds truncated to
/// whole milliseconds.
fn parts_at(now: Timestamp, zone: &TimeZone) -> StampTime {
    let z = now.to_zoned(zone.clone());
    StampTime {
        year: i32::from(z.year()),
        month: z.month() as u8,
        day: z.day() as u8,
        hour: z.hour() as u8,
        minute: z.minute() as u8,
        second: z.second() as u8,
        millis: (z.subsec_nanosecond() / 1_000_000) as u16,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parses an RFC-3339 instant for the projection tests.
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
