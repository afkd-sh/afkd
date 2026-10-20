//! The real [`WallClock`] adapter: civil time over the OS clock and an IANA tz
//! database (ADR-0016 §5/§7).
//!
//! This and [`logclock`](crate::logclock) are the **only two** places in the system
//! that name a timezone library. The
//! engine defines the [`WallClock`] port and the `daily`/`hourly` schedule
//! arithmetic; this adapter answers the one question the engine cannot — "what civil
//! date-time is it in IANA zone `tz`?" — by reading the real clock
//! ([`jiff::Timestamp::now`]) and projecting it into the named zone
//! ([`jiff::tz::TimeZone`]).
//!
//! The chosen library is **jiff**, with its default features: on Unix it reads the
//! host's IANA database (`/usr/share/zoneinfo`), and it bundles a copy only on Windows
//! and wasm (`tzdb-bundle-platform`). It honours `TZ`/system-local when the config
//! names no zone. The same database lists the names a `timezone` setting is judged
//! against at load ([`zone_names`]), so a loaded config names no zone it does not know;
//! an empty or unknown name still falls back to the system-local zone, as the
//! defensive default (a host with no database judges no name at load).
//!
//! The pure projection (a [`jiff::Timestamp`] + a resolved [`jiff::tz::TimeZone`] →
//! a [`CivilTime`]) is factored out so it is unit-tested against a fixed instant and
//! a fixed zone, with no dependence on the real wall clock.
//!
//! The instant *source* is likewise a seam: [`now_instant`] normally reads the real
//! clock, but honours the [`FAKE_NOW_ENV`] override (see its doc) so an e2e test can
//! pin the binary's civil "now" without real wall time passing.
//!
//! The same adapter is the engine's [`UnixClock`]: `time.now`'s wall reading (lang-v2
//! §14.8), the instant's whole seconds and its RFC 3339 text in the system zone
//! (`TZ`, else the host's), rendered here so the engine renders no date. The override
//! pins that reading too.

use jiff::tz::TimeZone;
use jiff::Timestamp;

use afkd_engine::wallclock::{CivilTime, UnixClock, UnixTime, WallClock, Weekday};

/// The environment variable that overrides the wall-clock instant. This is a
/// **test affordance**, not a user-facing feature: it exists solely so the
/// `daily`/`hourly` end-to-end tests (`crates/cli/tests/e2e_run.rs`) can pin the
/// spawned binary's civil "now" at/just-before a scheduled boundary, making a
/// scheduled run deterministic and fast without waiting real wall-clock hours.
///
/// It stays an ordinary env read (never `#[cfg(test)]`) so the normally-built
/// binary the e2e harness spawns honours it — the precedent is the binary already
/// reading `AFKD_HOME`/`NO_COLOR`. A missing/empty/unparseable value falls back to
/// the real clock (fail-safe: an errant value never panics the running binary).
const FAKE_NOW_ENV: &str = "AFKD_FAKE_NOW";

/// A [`WallClock`] reading the real OS clock and resolving zones against jiff's
/// IANA database.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemWallClock;

impl SystemWallClock {
    /// The real system wall clock.
    pub fn new() -> Self {
        Self
    }
}

impl WallClock for SystemWallClock {
    fn civil_now(&self, tz: &str) -> CivilTime {
        civil_at(now_instant(), &resolve_zone(tz))
    }
}

impl UnixClock for SystemWallClock {
    fn unix_now(&self) -> UnixTime {
        unix_at(now_instant(), &TimeZone::system())
    }
}

/// The instant source for [`SystemWallClock`] — the **thin impure shell** around
/// the pure [`fake_now`] decision. Reads the [`FAKE_NOW_ENV`] override and, when it
/// carries a valid instant, returns that; otherwise reads the real clock. The read
/// happens per `civil_now` call (once per drive-loop wake — negligible), keeping
/// the adapter a stateless ZST.
fn now_instant() -> Timestamp {
    fake_now(std::env::var(FAKE_NOW_ENV).ok().as_deref()).unwrap_or_else(Timestamp::now)
}

/// The **pure core** of the instant override (mirrors the
/// `select_confiner`/`decide_confiner` split in `app/src/confinement.rs`): map the
/// raw [`FAKE_NOW_ENV`] value to an optional pinned instant. `None`/empty/unparseable
/// ⇒ `None` (use the real clock); a valid RFC-3339 instant ⇒ `Some(ts)` (jiff's
/// [`Timestamp`]`: FromStr`, exactly the form the `ts(..)` test helper parses). Kept
/// pure — it reads no process env itself — so it is unit-testable without ever
/// touching a process-global variable.
fn fake_now(value: Option<&str>) -> Option<Timestamp> {
    value?.parse().ok()
}

/// Every zone name the database [`resolve_zone`] reads knows, sorted — the names a
/// `timezone` setting is judged against at load. Empty on a host with no database.
pub fn zone_names() -> Vec<String> {
    let mut names: Vec<String> = jiff::tz::db()
        .available()
        .map(|name| name.as_str().to_string())
        .collect();
    names.sort();
    names
}

/// Resolve an IANA zone name to a [`TimeZone`], falling back to the system-local
/// zone for an empty name (the DSL default) or an unknown name (a zone the
/// database does not carry — better to run in local time than to panic at a missing
/// zone file). This is the sole tz-library use; the engine/config name no zone API.
fn resolve_zone(tz: &str) -> TimeZone {
    if tz.is_empty() {
        return TimeZone::system();
    }
    TimeZone::get(tz).unwrap_or_else(|_| TimeZone::system())
}

/// Project a [`Timestamp`] into a zone as the engine's [`CivilTime`] — the pure
/// half, unit-testable with a fixed instant and zone (no real clock).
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
    }
}

/// An instant as `time.now`'s wall reading in `zone` — the pure half of
/// [`UnixClock::unix_now`]. Sub-seconds are dropped, never rounded, so the text and
/// the seconds name the same second; the offset is always numeric, `+00:00` in UTC.
fn unix_at(now: Timestamp, zone: &TimeZone) -> UnixTime {
    UnixTime {
        seconds: now.as_second(),
        rfc3339: now
            .to_zoned(zone.clone())
            .strftime("%Y-%m-%dT%H:%M:%S%:z")
            .to_string(),
    }
}

/// Map jiff's [`jiff::civil::Weekday`] (via its Monday-zero offset) to the engine's
/// [`Weekday`]. The offset is `0..=6` Mon→Sun, the same order the engine uses.
fn weekday_of(w: jiff::civil::Weekday) -> Weekday {
    match w.to_monday_zero_offset() {
        0 => Weekday::Mon,
        1 => Weekday::Tue,
        2 => Weekday::Wed,
        3 => Weekday::Thu,
        4 => Weekday::Fri,
        5 => Weekday::Sat,
        // jiff's offset is total over 0..=6; 6 is the only remaining value (Sun).
        _ => Weekday::Sun,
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
    fn projects_an_instant_into_a_named_zone() {
        // 2026-06-24T12:00:00Z is 08:00 in New York (EDT, -04:00) on a Wednesday.
        let zone = TimeZone::get("America/New_York").expect("zone in the tz database");
        let civil = civil_at(ts("2026-06-24T12:00:00Z"), &zone);
        assert_eq!(civil.year, 2026);
        assert_eq!(civil.month, 6);
        assert_eq!(civil.day, 24);
        assert_eq!(civil.hour, 8); // -04:00 summer offset
        assert_eq!(civil.minute, 0);
        assert_eq!(civil.second, 0);
        assert_eq!(civil.weekday, Weekday::Wed);
    }

    #[test]
    fn utc_zone_keeps_the_instant_unshifted() {
        let zone = TimeZone::get("UTC").expect("UTC");
        let civil = civil_at(ts("2026-06-24T09:30:45Z"), &zone);
        assert_eq!(civil.hour, 9);
        assert_eq!(civil.minute, 30);
        assert_eq!(civil.second, 45);
    }

    #[test]
    fn winter_offset_differs_from_summer_for_the_same_zone() {
        // In January New York is EST (-05:00), so 12:00Z is 07:00 local.
        let zone = TimeZone::get("America/New_York").expect("zone");
        let civil = civil_at(ts("2026-01-15T12:00:00Z"), &zone);
        assert_eq!(civil.hour, 7);
    }

    #[test]
    fn each_weekday_maps_through() {
        // Seven consecutive UTC days from a known Monday cover every weekday arm.
        let zone = TimeZone::get("UTC").expect("UTC");
        let expected = [
            Weekday::Mon,
            Weekday::Tue,
            Weekday::Wed,
            Weekday::Thu,
            Weekday::Fri,
            Weekday::Sat,
            Weekday::Sun,
        ];
        // 2026-06-22 is a Monday.
        for (i, want) in expected.iter().enumerate() {
            let day = 22 + i;
            let civil = civil_at(ts(&format!("2026-06-{day:02}T00:00:00Z")), &zone);
            assert_eq!(&civil.weekday, want, "day {day}");
        }
    }

    #[test]
    fn an_empty_or_unknown_zone_resolves_to_the_system_zone() {
        // Both fallback arms land on `TimeZone::system()` — the empty name (the DSL
        // default) and a name the bundled database does not carry. Proved by
        // projecting one fixed instant through each and through the system zone
        // itself: identical civil times, whatever zone this host happens to run in.
        let instant = ts("2026-06-24T12:00:00Z");
        let local = civil_at(instant, &TimeZone::system());
        assert_eq!(civil_at(instant, &resolve_zone("")), local);
        assert_eq!(civil_at(instant, &resolve_zone("Not/AZone")), local);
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
    fn every_listed_zone_resolves_without_the_fallback() {
        // The load judges `timezone` against `zone_names`, so a name it lets through must
        // reach a real zone here, never the system-local fallback.
        for name in zone_names() {
            assert!(TimeZone::get(&name).is_ok(), "{name} resolves");
        }
        // jiff matches names ignoring ASCII case, as the load's check does.
        assert!(TimeZone::get("asia/tokyo").is_ok());
        assert!(TimeZone::get("Europe/Olso").is_err());
    }

    #[test]
    fn known_zone_resolves_to_itself() {
        // A real IANA name resolves to that zone (proved by the offset projection).
        let zone = resolve_zone("UTC");
        let civil = civil_at(ts("2026-06-24T08:00:00Z"), &zone);
        assert_eq!(civil.hour, 8);
    }

    #[test]
    fn fake_now_ignores_absent_empty_and_malformed_values() {
        // The override decision is pure: any value that is not a valid instant means
        // "use the real clock" (`None`), so an errant env var never steers or panics
        // the running binary.
        assert_eq!(fake_now(None), None);
        assert_eq!(fake_now(Some("")), None);
        assert_eq!(fake_now(Some("not-a-timestamp")), None);
        assert_eq!(fake_now(Some("2026-06-24")), None); // a date, not an instant
    }

    #[test]
    fn fake_now_parses_a_valid_rfc3339_instant_and_projects() {
        // A valid RFC-3339 instant is pinned, and projecting it via `civil_at` yields
        // the expected civil time — the exact path the e2e override drives.
        let pinned = fake_now(Some("2026-06-24T12:59:59Z")).expect("a valid instant");
        let zone = TimeZone::get("UTC").expect("UTC");
        let civil = civil_at(pinned, &zone);
        assert_eq!(civil.year, 2026);
        assert_eq!(civil.month, 6);
        assert_eq!(civil.day, 24);
        assert_eq!(civil.hour, 12);
        assert_eq!(civil.minute, 59);
        assert_eq!(civil.second, 59);
        assert_eq!(civil.weekday, Weekday::Wed);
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
        let reading = SystemWallClock::new().unix_now();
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

    #[test]
    fn civil_now_reads_the_real_clock_in_utc() {
        // Smoke-test the real path: a UTC read yields a plausible civil time (the
        // adapter does not panic and fills every field).
        let civil = SystemWallClock::new().civil_now("UTC");
        assert!(civil.year >= 2024);
        assert!(civil.month >= 1 && civil.month <= 12);
        assert!(civil.day >= 1 && civil.day <= 31);
        assert!(civil.hour <= 23);
        assert!(civil.minute <= 59);
        assert!(civil.second <= 59);
    }
}
