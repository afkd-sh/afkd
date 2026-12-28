//! The real [`WallClock`] and [`UnixClock`] adapter over `jiff`, one of the two places
//! afkd names a timezone library. On Unix jiff reads the host's IANA database, which also
//! lists the names a `timezone` setting is judged against at load; an empty or unknown
//! name falls back to the system-local zone. `std:time`'s calendar is jiff's strftime and
//! strptime in the system zone. A schedule's civil minute is placed at the first instant the
//! zone's clock reads it, or the change of offset that skips it. The pure projections are
//! tested against a fixed instant and fixed zones, and [`FAKE_NOW_ENV`] lets an e2e test pin
//! the binary's "now".

use jiff::fmt::strtime::{BrokenDownTime, Config, PosixCustom};
use jiff::tz::{AmbiguousOffset, TimeZone};
use jiff::Timestamp;

use afkd_engine::wallclock::{
    CivilMinute, CivilTime, UnixClock, UnixTime, WallClock, Weekday, UNIX_SECONDS,
};

/// The environment variable that overrides the wall-clock instant: a test affordance so
/// an e2e test can pin a spawned binary's "now" at a scheduled boundary. An ordinary env
/// read rather than `#[cfg(test)]`, since the harness spawns the normal binary; an
/// unparseable value falls back to the real clock.
const FAKE_NOW_ENV: &str = "AFKD_FAKE_NOW";

/// A [`WallClock`] reading the real OS clock and resolving zones against jiff's
/// IANA database.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemWallClock;

impl WallClock for SystemWallClock {
    fn civil_now(&self, tz: &str) -> CivilTime {
        civil_at(now_instant(), &resolve_zone(tz))
    }

    fn first_instant(&self, tz: &str, at: CivilMinute) -> i64 {
        first_instant_in(at, &resolve_zone(tz))
    }
}

impl UnixClock for SystemWallClock {
    fn unix_now(&self) -> UnixTime {
        unix_at(now_instant(), &TimeZone::system())
    }

    fn at(&self, seconds: i64) -> UnixTime {
        unix_at(timestamp(seconds), &TimeZone::system())
    }

    fn format(&self, seconds: i64, layout: &str) -> String {
        format_at(timestamp(seconds), layout, &TimeZone::system())
    }

    fn parse(&self, text: &str, layout: &str) -> Result<i64, String> {
        parse_in(text, layout, &TimeZone::system())
    }

    fn start_of_day(&self, seconds: i64) -> i64 {
        start_of_day_in(timestamp(seconds), &TimeZone::system())
    }

    fn weekday(&self, seconds: i64) -> Weekday {
        let zoned = timestamp(seconds).to_zoned(TimeZone::system());
        weekday_of(zoned.weekday())
    }
}

/// A [`UnixClock`] whose calendar is one fixed zone, in place of the system's: what a
/// conformance case with a `// zone:` line loads and runs in, so its output is the same on
/// every machine. The clock itself is the real one, as [`SystemWallClock`]'s.
#[cfg(any(test, feature = "testutil"))]
#[derive(Debug, Clone)]
pub struct FixedZoneClock {
    zone: TimeZone,
}

#[cfg(any(test, feature = "testutil"))]
impl FixedZoneClock {
    /// A clock in the zone the POSIX `TZ` rule `rule` names, `IST-5:30` or
    /// `CET-1CEST,M3.5.0,M10.5.0/3`, which needs no zone database; failing that, the IANA
    /// zone it names, `Europe/Oslo`.
    ///
    /// # Errors
    ///
    /// Why `rule` is neither a POSIX rule nor an IANA zone name.
    pub fn posix(rule: &str) -> Result<Self, String> {
        let zone = TimeZone::posix(rule)
            .or_else(|_| TimeZone::get(rule))
            .map_err(|err| format!("`{rule}` is neither a POSIX TZ rule nor a zone name: {err}"))?;
        Ok(Self { zone })
    }
}

#[cfg(any(test, feature = "testutil"))]
impl UnixClock for FixedZoneClock {
    fn unix_now(&self) -> UnixTime {
        unix_at(now_instant(), &self.zone)
    }

    fn at(&self, seconds: i64) -> UnixTime {
        unix_at(timestamp(seconds), &self.zone)
    }

    fn format(&self, seconds: i64, layout: &str) -> String {
        format_at(timestamp(seconds), layout, &self.zone)
    }

    fn parse(&self, text: &str, layout: &str) -> Result<i64, String> {
        parse_in(text, layout, &self.zone)
    }

    fn start_of_day(&self, seconds: i64) -> i64 {
        start_of_day_in(timestamp(seconds), &self.zone)
    }

    fn weekday(&self, seconds: i64) -> Weekday {
        weekday_of(timestamp(seconds).to_zoned(self.zone.clone()).weekday())
    }
}

/// The instant source: the [`FAKE_NOW_ENV`] override when it holds a valid instant, else
/// the real clock.
fn now_instant() -> Timestamp {
    fake_now(std::env::var(FAKE_NOW_ENV).ok().as_deref()).unwrap_or_else(Timestamp::now)
}

/// The pure core of the override: a valid RFC 3339 instant, or `None` for the real clock.
fn fake_now(value: Option<&str>) -> Option<Timestamp> {
    value?.parse().ok()
}

/// Every zone name the database knows, sorted; empty on a host with no database.
#[must_use]
pub fn zone_names() -> Vec<String> {
    let mut names: Vec<String> = jiff::tz::db()
        .available()
        .map(|name| name.as_str().to_owned())
        .collect();
    names.sort();
    names
}

/// The minute `epoch_ms` falls in, in UTC: `2026-11-15 07:28 UTC`. An instant outside jiff's
/// range is written as its nearest end.
#[must_use]
pub fn utc_minute(epoch_ms: u64) -> String {
    let at = i64::try_from(epoch_ms)
        .ok()
        .and_then(|ms| Timestamp::from_millisecond(ms).ok())
        .unwrap_or(Timestamp::MAX);
    format_at(at, "%Y-%m-%d %H:%M UTC", &TimeZone::UTC)
}

/// Resolves an IANA zone name, falling back to the system-local zone for an empty or
/// unknown one: better to run in local time than to fail on a missing zone file.
fn resolve_zone(tz: &str) -> TimeZone {
    if tz.is_empty() {
        return TimeZone::system();
    }
    TimeZone::get(tz).unwrap_or_else(|_| TimeZone::system())
}

/// Projects a [`Timestamp`] into a zone as the engine's [`CivilTime`].
fn civil_at(now: Timestamp, zone: &TimeZone) -> CivilTime {
    let z = now.to_zoned(zone.clone());
    CivilTime {
        year: i32::from(z.year()),
        month: z.month() as u8,
        day: z.day() as u8,
        hour: z.hour() as u8,
        minute: z.minute() as u8,
        second: z.second() as u8,
        weekday: weekday_of(z.weekday()),
        utc_offset: z.offset().seconds(),
    }
}

/// The first second at which `zone`'s clock reads `at` or later: an ordinary minute's one
/// instant, the first of the two a fall-back repeats, and the change of offset itself for a
/// minute a spring-forward skips. A minute jiff cannot place, which no schedule names, is
/// the end of [`UNIX_SECONDS`]: never, so a trigger waits on in capped steps rather than run
/// at a minute it cannot place.
fn first_instant_in(at: CivilMinute, zone: &TimeZone) -> i64 {
    place(at, zone).map_or(*UNIX_SECONDS.end(), Timestamp::as_second)
}

/// [`first_instant_in`]'s placement, or `None` for a minute jiff cannot hold.
fn place(at: CivilMinute, zone: &TimeZone) -> Option<Timestamp> {
    let local = jiff::civil::DateTime::new(
        i16::try_from(at.year).ok()?,
        at.month as i8,
        at.day as i8,
        at.hour as i8,
        at.minute as i8,
        0,
        0,
    )
    .ok()?;
    let ambiguous = zone.to_ambiguous_timestamp(local);
    match ambiguous.offset() {
        // The clock jumps over the minute. Read under the offset after the jump it falls
        // before the change, so the change is the first transition after that reading.
        AmbiguousOffset::Gap { .. } => {
            let under_after = ambiguous.earlier().ok()?;
            match zone.following(under_after).next() {
                Some(change) => Some(change.timestamp()),
                None => ambiguous.later().ok(),
            }
        }
        // The one instant, or the first of the two a fall-back repeats.
        AmbiguousOffset::Unambiguous { .. } | AmbiguousOffset::Fold { .. } => {
            ambiguous.earlier().ok()
        }
    }
}

/// An instant as `time.now`'s wall reading in `zone`. Sub-seconds are dropped, never
/// rounded, so the text and the seconds name one second; the offset is always numeric.
fn unix_at(now: Timestamp, zone: &TimeZone) -> UnixTime {
    UnixTime {
        seconds: now.as_second(),
        rfc3339: now
            .to_zoned(zone.clone())
            .strftime("%Y-%m-%dT%H:%M:%S%:z")
            .to_string(),
    }
}

/// Second `seconds` as a [`Timestamp`]. The engine passes only seconds in jiff's range, as
/// `UNIX_SECONDS` names it; one outside is held at the nearer end.
fn timestamp(seconds: i64) -> Timestamp {
    Timestamp::from_second(seconds).unwrap_or(if seconds < 0 {
        Timestamp::MIN
    } else {
        Timestamp::MAX
    })
}

/// An instant written by the strftime `layout` in `zone`. `%c`, `%x`, `%X` and `%r` are the
/// POSIX locale's, as `date` writes them, and a conversion jiff does not know, or cannot
/// write, is written as it is.
fn format_at(at: Timestamp, layout: &str, zone: &TimeZone) -> String {
    let zoned = at.to_zoned(zone.clone());
    let config = Config::new().custom(PosixCustom::new()).lenient(true);
    let mut text = String::new();
    // Lenient formatting fails only on a failed write, and a `String` takes every one.
    let _ = BrokenDownTime::from(&zoned).format_with_config(&config, layout, &mut text);
    text
}

/// The second `text` names when read by the strptime `layout`, its sub-seconds dropped. The
/// place in time is a `%s` or an offset the text gives, else a `%Q` zone it gives, else the
/// date and time of day in `zone`: a local time a change of offset skips moves on by the
/// gap, and one it repeats is the earlier. A time of day left out is midnight.
fn parse_in(text: &str, layout: &str, zone: &TimeZone) -> Result<i64, String> {
    let parsed = BrokenDownTime::parse(layout, text).map_err(|err| err.to_string())?;
    let at = if parsed.timestamp().is_some() || parsed.offset().is_some() {
        parsed.to_timestamp()
    } else if parsed.iana_time_zone().is_some() {
        parsed.to_zoned().map(|zoned| zoned.timestamp())
    } else {
        parsed
            .to_datetime()
            .and_then(|local| zone.to_ambiguous_timestamp(local).compatible())
    };
    at.map(Timestamp::as_second).map_err(|err| err.to_string())
}

/// The first second of `at`'s date in `zone`: its midnight, or the first second after a
/// change of offset that skips midnight. The one day whose start lies before jiff's range,
/// the first, starts at `at` itself.
fn start_of_day_in(at: Timestamp, zone: &TimeZone) -> i64 {
    at.to_zoned(zone.clone())
        .start_of_day()
        .map_or(at.as_second(), |day| day.timestamp().as_second())
}

/// Maps jiff's Monday-first weekday to the engine's [`Weekday`].
fn weekday_of(w: jiff::civil::Weekday) -> Weekday {
    match w.to_monday_zero_offset() {
        0 => Weekday::Mon,
        1 => Weekday::Tue,
        2 => Weekday::Wed,
        3 => Weekday::Thu,
        4 => Weekday::Fri,
        5 => Weekday::Sat,
        // jiff's offset is total over 0..=6, so 6 is Sunday.
        _ => Weekday::Sun,
    }
}

#[cfg(test)]
mod tests {
    use afkd_engine::testutil::{FakeWallClock, ZoneShift};

    use super::*;

    /// Parses an RFC-3339 instant for the projection tests.
    fn ts(s: &str) -> Timestamp {
        s.parse().expect("a valid timestamp")
    }

    #[test]
    fn civil_at_projects_per_zone() {
        let civil = |year, month, day, hour, minute, second, weekday, utc_offset| CivilTime {
            year,
            month,
            day,
            hour,
            minute,
            second,
            weekday,
            utc_offset,
        };
        let new_york = TimeZone::get("America/New_York").expect("zone in the tz database");
        let utc = TimeZone::get("UTC").expect("UTC");
        let mut cases = vec![
            // New York is EDT (-04:00) in June and EST (-05:00) in January.
            (
                "2026-06-24T12:00:00Z".to_owned(),
                new_york.clone(),
                civil(2026, 6, 24, 8, 0, 0, Weekday::Wed, -14_400),
            ),
            (
                "2026-01-15T12:00:00Z".to_owned(),
                new_york,
                civil(2026, 1, 15, 7, 0, 0, Weekday::Thu, -18_000),
            ),
            (
                "2026-06-24T09:30:45Z".to_owned(),
                utc.clone(),
                civil(2026, 6, 24, 9, 30, 45, Weekday::Wed, 0),
            ),
            // A real IANA name resolves to that zone, not the system fallback.
            (
                "2026-06-24T08:00:00Z".to_owned(),
                resolve_zone("UTC"),
                civil(2026, 6, 24, 8, 0, 0, Weekday::Wed, 0),
            ),
        ];
        // Seven consecutive days from Monday 2026-06-22 cover every weekday arm.
        let week = [
            Weekday::Mon,
            Weekday::Tue,
            Weekday::Wed,
            Weekday::Thu,
            Weekday::Fri,
            Weekday::Sat,
            Weekday::Sun,
        ];
        for (day, weekday) in (22..).zip(week) {
            cases.push((
                format!("2026-06-{day}T00:00:00Z"),
                utc.clone(),
                civil(2026, 6, day, 0, 0, 0, weekday, 0),
            ));
        }
        for (instant, zone, expected) in cases {
            assert_eq!(civil_at(ts(&instant), &zone), expected, "{instant}");
        }
    }

    #[test]
    fn an_empty_or_unknown_zone_resolves_to_the_system_zone() {
        // Both fallback arms land on `TimeZone::system()` — the empty name (the language's
        // default) and a name the bundled database does not carry. Proved by
        // projecting one fixed instant through each and through the system zone
        // itself: identical civil times, whatever zone this host happens to run in.
        let instant = ts("2026-06-24T12:00:00Z");
        let local = civil_at(instant, &TimeZone::system());
        assert_eq!(civil_at(instant, &resolve_zone("")), local);
        assert_eq!(civil_at(instant, &resolve_zone("Not/AZone")), local);
    }

    #[test]
    fn utc_minute_writes_the_minute_in_utc_whatever_the_zone() {
        // 2026-11-15T07:28:59.999Z, the last millisecond of its minute.
        assert_eq!(utc_minute(1_794_727_739_999), "2026-11-15 07:28 UTC");
        assert_eq!(utc_minute(0), "1970-01-01 00:00 UTC");
        assert_eq!(
            utc_minute(u64::MAX),
            "9999-12-30 22:00 UTC",
            "jiff's last instant"
        );
    }

    #[test]
    fn zone_names_lists_the_database_sorted() {
        let names = zone_names();
        for zone in ["Asia/Tokyo", "Europe/Oslo", "UTC"] {
            assert!(names.iter().any(|name| name == zone), "{zone} is listed");
        }
        assert!(names.is_sorted(), "zone names are sorted");
    }

    #[test]
    fn fake_now_per_value() {
        // The override decision is pure: any value that is not a valid instant means
        // "use the real clock" (`None`), so an errant env var never steers or panics
        // the running binary; a valid RFC-3339 instant is pinned.
        let cases = [
            (None, None),
            (Some(""), None),
            (Some("not-a-timestamp"), None),
            // A date, not an instant.
            (Some("2026-06-24"), None),
            (
                Some("2026-06-24T12:59:59Z"),
                Some(ts("2026-06-24T12:59:59Z")),
            ),
        ];
        for (value, expected) in cases {
            assert_eq!(fake_now(value), expected, "{value:?}");
        }
    }

    /// A zone `secs` east of UTC, which needs no tz database.
    fn east(secs: i32) -> TimeZone {
        TimeZone::fixed(jiff::tz::Offset::from_seconds(secs).expect("an offset"))
    }

    #[test]
    fn a_reading_is_its_second_and_rfc3339_in_the_zone() {
        let cest = TimeZone::posix("CET-1CEST,M3.5.0,M10.5.0/3").expect("a POSIX rule");
        for (instant, zone, seconds, text) in [
            (
                "2026-10-09T13:16:00Z",
                east(2 * 3600),
                1_791_551_760,
                "2026-10-09T15:16:00+02:00",
            ),
            (
                "2026-10-09T13:16:00Z",
                TimeZone::UTC,
                1_791_551_760,
                "2026-10-09T13:16:00+00:00",
            ),
            (
                "2026-10-09T13:16:00Z",
                east(-(3 * 3600 + 1800)),
                1_791_551_760,
                "2026-10-09T09:46:00-03:30",
            ),
            (
                "2026-10-09T13:16:00Z",
                east(5 * 3600 + 2700),
                1_791_551_760,
                "2026-10-09T19:01:00+05:45",
            ),
            // One rule, two offsets: summer time, then the winter after it.
            (
                "2026-07-01T10:00:00Z",
                cest.clone(),
                1_782_900_000,
                "2026-07-01T12:00:00+02:00",
            ),
            (
                "2026-12-01T10:00:00Z",
                cest,
                1_796_119_200,
                "2026-12-01T11:00:00+01:00",
            ),
            // The offset carries the date over the year's end, and onto a leap day.
            (
                "2026-12-31T23:30:00Z",
                east(2 * 3600),
                1_798_759_800,
                "2027-01-01T01:30:00+02:00",
            ),
            (
                "2028-02-28T23:00:00Z",
                east(3600),
                1_835_391_600,
                "2028-02-29T00:00:00+01:00",
            ),
            // Sub-seconds are dropped from both, never rounded up.
            (
                "2026-10-09T13:16:00.999Z",
                east(2 * 3600),
                1_791_551_760,
                "2026-10-09T15:16:00+02:00",
            ),
        ] {
            let reading = unix_at(ts(instant), &zone);
            assert_eq!(
                reading,
                UnixTime {
                    seconds,
                    rfc3339: text.into()
                },
                "{instant}"
            );
        }
    }

    #[test]
    fn unix_now_reads_the_real_clock() {
        let reading = SystemWallClock.unix_now();
        let real = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("after the epoch")
            .as_secs();
        let real = i64::try_from(real).expect("in range");
        assert!((reading.seconds - real).abs() <= 2, "{reading:?} vs {real}");
        let back: Timestamp = reading.rfc3339.parse().expect("RFC 3339 with an offset");
        assert_eq!(back.as_second(), reading.seconds, "{reading:?}");
        assert_eq!(reading.rfc3339.len(), 25, "{reading:?}");
    }

    /// The POSIX rule of central Europe: CET, and CEST from the last Sunday of March to the
    /// last Sunday of October.
    fn cest() -> TimeZone {
        TimeZone::posix("CET-1CEST,M3.5.0,M10.5.0/3").expect("a POSIX rule")
    }

    /// Santiago's POSIX rule, whose summer time starts at midnight, so its first day has no
    /// 00:00.
    fn santiago() -> TimeZone {
        TimeZone::posix("<-04>4<-03>,M9.1.6/24,M4.1.6/24").expect("a POSIX rule")
    }

    #[test]
    fn format_writes_strftime_in_the_zone() {
        let at = ts("2026-10-09T13:16:05Z");
        for (instant, layout, zone, text) in [
            (at, "%Y-%m-%d %H:%M", cest(), "2026-10-09 15:16"),
            (at, "%y%m%d_%H%M", cest(), "261009_1516"),
            (at, "%A %-d %B", cest(), "Friday 9 October"),
            (at, "%u %j %s", cest(), "5 282 1791551765"),
            (at, "%z %:z %Z", cest(), "+0200 +02:00 CEST"),
            (at, "%z %:z %Z", TimeZone::UTC, "+0000 +00:00 UTC"),
            (at, "%z %Z", east(-(3 * 3600 + 1800)), "-0330 -03:30"),
            (
                at,
                "%e %a %b %p %I %F %T",
                cest(),
                " 9 Fri Oct PM 03 2026-10-09 15:16:05",
            ),
            // The POSIX locale's forms, as `date` writes them.
            (at, "%c", cest(), "Fri Oct  9 15:16:05 2026"),
            (
                at,
                "%x %X %r",
                TimeZone::UTC,
                "10/09/26 13:16:05 01:16:05 PM",
            ),
            (at, "100%%", cest(), "100%"),
            (at, "%d — 日本 ✓", cest(), "09 — 日本 ✓"),
            (at, "", cest(), ""),
            // A conversion jiff does not know is written as it is, a trailing `%` too.
            (at, "%Y %Ö %+ %", cest(), "2026 %Ö %+ %"),
            // One rule, two offsets: summer time, then the winter after it.
            (ts("2026-07-01T10:00:00Z"), "%H:%M %Z", cest(), "12:00 CEST"),
            (ts("2026-12-01T10:00:00Z"), "%H:%M %Z", cest(), "11:00 CET"),
            // The offset carries the date over the year's end.
            (
                ts("2026-12-31T23:30:00Z"),
                "%F %H:%M",
                east(2 * 3600),
                "2027-01-01 01:30",
            ),
            (
                ts("1969-12-31T23:59:59Z"),
                "%F %T %s",
                TimeZone::UTC,
                "1969-12-31 23:59:59 -1",
            ),
            // Both ends of the range, the far one in the zone furthest west.
            (
                Timestamp::MIN,
                "%F %T",
                TimeZone::UTC,
                "-9999-01-02 01:59:59",
            ),
            (
                Timestamp::MAX,
                "%F %T",
                east(-(25 * 3600 + 59 * 60 + 59)),
                "9999-12-29 20:00:01",
            ),
        ] {
            assert_eq!(
                format_at(instant, layout, &zone),
                text,
                "{instant} {layout:?}"
            );
        }
    }

    #[test]
    fn parse_reads_strptime_in_the_zone() {
        for (text, layout, zone, at) in [
            // An offset or `%s` in the text places it, whatever the zone.
            (
                "2026-10-30 18:05 +01:00",
                "%Y-%m-%d %H:%M %:z",
                east(9 * 3600),
                "2026-10-30T17:05:00Z",
            ),
            ("1793379900", "%s", east(9 * 3600), "2026-10-30T17:05:00Z"),
            ("-1", "%s", cest(), "1969-12-31T23:59:59Z"),
            // So does a zone it names.
            (
                "2026-07-01 12:00 Europe/Oslo",
                "%F %H:%M %Q",
                TimeZone::UTC,
                "2026-07-01T10:00:00Z",
            ),
            // Else it is local: summer, then winter under one rule.
            (
                "2026-07-01 12:00",
                "%F %H:%M",
                cest(),
                "2026-07-01T10:00:00Z",
            ),
            (
                "2026-12-01 12:00",
                "%F %H:%M",
                cest(),
                "2026-12-01T11:00:00Z",
            ),
            (
                "Friday 9 October 2026",
                "%A %-d %B %Y",
                cest(),
                "2026-10-08T22:00:00Z",
            ),
            // A skipped local time moves on by the gap, to 03:30 +02:00; a repeated one is
            // the earlier, +02:00.
            (
                "2026-03-29 02:30",
                "%F %H:%M",
                cest(),
                "2026-03-29T01:30:00Z",
            ),
            (
                "2026-10-25 02:30",
                "%F %H:%M",
                cest(),
                "2026-10-25T00:30:00Z",
            ),
            // A date alone is its midnight; sub-seconds are dropped.
            ("2026-10-30", "%F", cest(), "2026-10-29T23:00:00Z"),
            (
                "2026-10-30 18:05:07.987",
                "%F %T%.f",
                TimeZone::UTC,
                "2026-10-30T18:05:07Z",
            ),
            (
                "30.10.26 日本",
                "%d.%m.%y 日本",
                TimeZone::UTC,
                "2026-10-30T00:00:00Z",
            ),
        ] {
            assert_eq!(
                parse_in(text, layout, &zone),
                Ok(ts(at).as_second()),
                "{text:?} as {layout:?}"
            );
        }
    }

    #[test]
    fn parse_says_why_a_text_names_no_second() {
        for (text, layout, reason) in [
            (
                "2026-13-01",
                "%F",
                "strptime parsing failed: %F failed: %m failed: failed to parse month number: \
                 parameter 'month' is not in the required range of 1..=12",
            ),
            (
                "12:30",
                "%H:%M",
                "date required to parse datetime: year required to parse date",
            ),
            (
                "12:30 +01:00",
                "%H:%M %:z",
                "datetime required to parse timestamp: date required to parse datetime: year \
                 required to parse date",
            ),
            (
                "2026-10-30 extra",
                "%F",
                "strptime expects to consume the entire input, but ` extra` remains unparsed",
            ),
            (
                "Tuesday 2026-11-02",
                "%A %F",
                "date required to parse datetime: parsed weekday `Tuesday` does not match \
                 weekday `Monday` from parsed date",
            ),
            (
                "2026-02-30",
                "%F",
                "date required to parse datetime: invalid date: parameter 'day' for `2026-02` \
                 is invalid, must be in range `1..=28`",
            ),
            (
                "2026-07-01 Not/AZone",
                "%F %Q",
                "failed to find time zone `Not/AZone` in time zone database",
            ),
            (
                "2026",
                "%Y %",
                "strptime parsing failed: invalid format string, expected byte after `%`, but \
                 found end of format string",
            ),
            (
                "",
                "%F",
                "strptime parsing failed: expected non-empty input for directive `%F`, but \
                 found end of input",
            ),
        ] {
            assert_eq!(
                parse_in(text, layout, &cest()),
                Err(reason.to_owned()),
                "{text:?} as {layout:?}"
            );
        }
    }

    #[test]
    fn start_of_day_is_the_first_second_of_the_date() {
        for (instant, zone, start) in [
            ("2026-10-09T13:16:05Z", cest(), "2026-10-08T22:00:00Z"),
            (
                "2026-10-09T13:16:05Z",
                TimeZone::UTC,
                "2026-10-09T00:00:00Z",
            ),
            // Midnight itself, and a second before the epoch.
            ("1969-12-31T23:00:00Z", cest(), "1969-12-31T23:00:00Z"),
            ("1969-12-31T22:59:59Z", cest(), "1969-12-30T23:00:00Z"),
            // The fall-back day is 25 hours long and starts at 00:00 +02:00.
            ("2026-10-25T22:30:00Z", cest(), "2026-10-24T22:00:00Z"),
            // Santiago's summer time skips midnight, so the day starts at 01:00 -03:00.
            ("2026-09-06T05:00:00Z", santiago(), "2026-09-06T04:00:00Z"),
            ("2026-09-06T03:30:00Z", santiago(), "2026-09-05T04:00:00Z"),
        ] {
            assert_eq!(
                start_of_day_in(ts(instant), &zone),
                ts(start).as_second(),
                "{instant}"
            );
        }
        // The first day of the range starts before it, so its start is its first second.
        let min = Timestamp::MIN;
        assert_eq!(start_of_day_in(min, &east(-3600)), min.as_second());
    }

    /// A minute on `(year, month, day)` at `hour:minute`.
    fn minute((year, month, day): (i32, u8, u8), (hour, minute): (u8, u8)) -> CivilMinute {
        CivilMinute {
            year,
            month,
            day,
            hour,
            minute,
        }
    }

    #[test]
    fn first_instant_places_a_minute_at_its_first_real_instant() {
        let spring = (2027, 3, 28);
        let fall = (2026, 10, 25);
        for (at, zone, instant) in [
            (minute(spring, (1, 59)), cest(), "2027-03-28T00:59:00Z"),
            // The clock jumps from 02:00 to 03:00 at 01:00 UTC: a skipped minute is the change.
            (minute(spring, (2, 0)), cest(), "2027-03-28T01:00:00Z"),
            (minute(spring, (2, 30)), cest(), "2027-03-28T01:00:00Z"),
            (minute(spring, (3, 0)), cest(), "2027-03-28T01:00:00Z"),
            // The clock reads 02:00 to 03:00 twice: a repeated minute is its first reading.
            (minute(fall, (2, 30)), cest(), "2026-10-25T00:30:00Z"),
            (minute(fall, (3, 0)), cest(), "2026-10-25T02:00:00Z"),
            // Santiago's summer time skips midnight.
            (
                minute((2026, 9, 6), (0, 0)),
                santiago(),
                "2026-09-06T04:00:00Z",
            ),
            (
                minute((2026, 6, 24), (13, 0)),
                TimeZone::UTC,
                "2026-06-24T13:00:00Z",
            ),
            (
                minute((2026, 6, 24), (13, 0)),
                east(5 * 3600 + 2700),
                "2026-06-24T07:15:00Z",
            ),
        ] {
            assert_eq!(
                first_instant_in(at, &zone),
                ts(instant).as_second(),
                "{at:?}"
            );
        }
        // A minute jiff cannot hold is never.
        assert_eq!(
            first_instant_in(minute((10_000, 1, 1), (0, 0)), &TimeZone::UTC),
            *UNIX_SECONDS.end()
        );
        assert_eq!(
            SystemWallClock.first_instant("UTC", minute((2026, 6, 24), (13, 0))),
            ts("2026-06-24T13:00:00Z").as_second()
        );
    }

    /// The engine's trigger tests script a [`FakeWallClock`] with one change of offset;
    /// over every minute of the two hours around each change it places minutes as the real
    /// rule of central Europe does.
    #[test]
    fn the_fake_zone_places_minutes_as_the_real_rule() {
        let change_at = |date: &str| ts(date).as_second();
        for (date, before, after, change) in [
            ((2027, 3, 28), 3600, 7200, change_at("2027-03-28T01:00:00Z")),
            (
                (2026, 10, 25),
                7200,
                3600,
                change_at("2026-10-25T01:00:00Z"),
            ),
        ] {
            let fake = FakeWallClock::new([]).with_shift(ZoneShift {
                at: change,
                before,
                after,
            });
            for hour in 1..=3 {
                for m in 0..60 {
                    let at = minute(date, (hour, m));
                    assert_eq!(
                        first_instant_in(at, &cest()),
                        fake.first_instant("", at),
                        "{at:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn unix_seconds_is_jiffs_range() {
        assert_eq!(
            UNIX_SECONDS,
            Timestamp::MIN.as_second()..=Timestamp::MAX.as_second()
        );
        assert_eq!(timestamp(*UNIX_SECONDS.start() - 1), Timestamp::MIN);
        assert_eq!(timestamp(*UNIX_SECONDS.end() + 1), Timestamp::MAX);
    }

    #[test]
    fn the_calendar_reads_the_system_zone() {
        let zone = TimeZone::system();
        let clock = SystemWallClock;
        let at = ts("2026-11-01T12:00:00Z");
        assert_eq!(clock.at(at.as_second()), unix_at(at, &zone));
        assert_eq!(
            clock.format(at.as_second(), "%F %T %:z"),
            format_at(at, "%F %T %:z", &zone)
        );
        assert_eq!(
            clock.start_of_day(at.as_second()),
            start_of_day_in(at, &zone)
        );
        assert_eq!(clock.weekday(at.as_second()), civil_at(at, &zone).weekday);
        assert_eq!(
            clock.parse("2026-11-01", "%F"),
            parse_in("2026-11-01", "%F", &zone)
        );
        // One instant, a Sunday in UTC and a Monday at +14:00.
        assert_eq!(
            weekday_of(at.to_zoned(TimeZone::UTC).weekday()),
            Weekday::Sun
        );
        assert_eq!(
            weekday_of(at.to_zoned(east(14 * 3600)).weekday()),
            Weekday::Mon
        );
    }

    #[test]
    fn a_fixed_zone_clock_reads_its_posix_rule_whatever_the_machine() {
        let clock = FixedZoneClock::posix("IST-5:30").expect("a POSIX rule");
        assert_eq!(
            clock.at(0),
            UnixTime {
                seconds: 0,
                rfc3339: "1970-01-01T05:30:00+05:30".to_owned(),
            }
        );
        assert_eq!(clock.format(0, "%H:%M %Z — 日本"), "05:30 IST — 日本");
        // One second before the epoch is a Wednesday in UTC and a Thursday five and a half
        // hours east.
        assert_eq!(clock.weekday(-1), Weekday::Thu);
        assert_eq!(clock.weekday(0), Weekday::Thu);
        assert_eq!(clock.start_of_day(0), -19_800);
        // A text with no offset is read in the zone; one with an offset is read as it says.
        assert_eq!(clock.parse("1970-01-01 05:30", "%F %H:%M"), Ok(0));
        assert_eq!(clock.parse("1970-01-01 00:00 +0000", "%F %H:%M %z"), Ok(0));
        assert!(clock.parse("31.02.2026", "%d.%m.%Y").is_err());
        // The clock is the real one, read in that zone.
        assert!(clock.unix_now().rfc3339.ends_with("+05:30"));
    }

    #[test]
    fn a_fixed_zone_clock_without_a_zone_says_so() {
        let err = FixedZoneClock::posix("not a zone — 日本").expect_err("no such zone");
        assert!(
            err.starts_with("`not a zone — 日本` is neither a POSIX TZ rule"),
            "{err}"
        );
    }
}
