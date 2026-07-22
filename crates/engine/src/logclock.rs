//! The log-clock seam: the engine's **civil-time-to-the-millisecond** source for
//! stamping log lines.
//!
//! The [`WallClock`](crate::wallclock::WallClock) seam answers *what civil time is
//! it in zone `tz`?* at second precision, keyed by an IANA zone name, for the
//! `daily`/`hourly` schedule arithmetic. Stamping every emitted log line is a
//! different concern: it wants the **system-local** civil time *now*, to the
//! millisecond, on a per-line hot path — with no zone-name argument and no
//! per-line zone-database resolution. So the engine gains a third, narrow seam:
//! [`LogClock`].
//!
//! Exactly like [`Clock`](crate::clock::Clock) and `WallClock`, the trait is defined
//! here (pure engine — it names no clock or tz library) and satisfied in the
//! effectful adapter crate (`afkd-system`, over jiff with the system zone resolved
//! once), and faked in tests — so the stamp format and the stamping decorator are
//! unit-testable with zero real time.
//!
//! The seam returns a [`StampTime`]: a dumb broken-down local civil date-time. The
//! read is **cheap and best-effort** — the adapter guarantees it never panics, so a
//! log line is never faulted by reading the clock.

/// A broken-down local civil date-time, to the millisecond — the value the
/// [`LogClock`] seam returns and [`StampTime::format`] renders into a stamp.
///
/// A dumb data carrier (the sibling of [`CivilTime`](crate::wallclock::CivilTime),
/// but carrying `millis` for the stamp and dropping the weekday/zone-name coupling
/// the schedule arithmetic needs): the adapter fills it from the real clock + the
/// system zone, [`format`](Self::format) renders it. It names no tz library.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StampTime {
    /// Calendar year (e.g. `2026`). The stamp renders the last two digits.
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
    /// Millisecond of second, `0..=999` (the sub-second part truncated to ms).
    pub millis: u16,
}

impl StampTime {
    /// Render exactly `yymmdd hh:mm:ss.sss` into a fixed 19-byte buffer:
    /// `yy` is the year mod 100, every field zero-padded to its fixed width
    /// (`.sss` is the millisecond padded to exactly three digits). The width is
    /// fixed by construction — no in-range value can widen it — so the stamp is a
    /// stable 19-column prefix that preserves the existing `[name]` alignment.
    ///
    /// Returning `[u8; 19]` keeps the stamp allocation-free; the stamping decorator
    /// does one additional line-buffer allocation, of the same order as the existing
    /// line assembly.
    pub fn format(&self) -> [u8; 19] {
        let mut out = [b'0'; 19];
        // Two-digit fields are written by their tens/units digit so the buffer is
        // filled by construction (no value can widen a field). The byte layout is:
        //   0 1   2 3   4 5   6   7 8   9   10 11  12  13 14  15  16 17 18
        //   y y   m m   d d   ' ' h h   ':' m  m   ':' s  s   '.' m  m  m
        let yy = (self.year.rem_euclid(100)) as u8;
        write2(&mut out, 0, yy);
        write2(&mut out, 2, self.month);
        write2(&mut out, 4, self.day);
        out[6] = b' ';
        write2(&mut out, 7, self.hour);
        out[9] = b':';
        write2(&mut out, 10, self.minute);
        out[12] = b':';
        write2(&mut out, 13, self.second);
        out[15] = b'.';
        // Millis padded to exactly three digits (`7` ⇒ `007`, `70` ⇒ `070`).
        let m = self.millis % 1000;
        out[16] = b'0' + (m / 100) as u8;
        out[17] = b'0' + (m / 10 % 10) as u8;
        out[18] = b'0' + (m % 10) as u8;
        out
    }

    /// The filesystem-safe `yymmdd` date component of a run name (ADR-0050 §5):
    /// `yy` is the year mod 100, month and day each zero-padded to two digits, with
    /// no colons or spaces (distinct from [`format`](Self::format), which is for log
    /// stamps). Six ASCII digits.
    pub(crate) fn date6(&self) -> String {
        format!(
            "{:02}{:02}{:02}",
            self.year.rem_euclid(100),
            self.month,
            self.day
        )
    }

    /// The filesystem-safe `hhmmss` time component of a run name (ADR-0050 §5): each
    /// of hour/minute/second zero-padded to two digits, no colons or spaces. Six
    /// ASCII digits.
    pub(crate) fn time6(&self) -> String {
        format!("{:02}{:02}{:02}", self.hour, self.minute, self.second)
    }

    /// The `mmm` millisecond component inserted after `hhmmss` under the run-name
    /// conflict rule (ADR-0050 §5): the millisecond padded to exactly three digits.
    pub(crate) fn millis3(&self) -> String {
        format!("{:03}", self.millis % 1000)
    }
}

/// Write a two-digit zero-padded decimal of `v % 100` into `out[at..at + 2]`.
fn write2(out: &mut [u8; 19], at: usize, v: u8) {
    let v = v % 100;
    out[at] = b'0' + v / 10;
    out[at + 1] = b'0' + v % 10;
}

/// A fakeable local-civil clock at millisecond precision: the source the log-line
/// stamping decorator reads once per emitted line.
///
/// Defined here (pure engine, names no clock/tz library), satisfied in the adapter
/// (`afkd-system`, over jiff with the system zone resolved once), faked in tests —
/// the same SoC the [`Clock`](crate::clock::Clock) and
/// [`WallClock`](crate::wallclock::WallClock) seams draw.
///
/// `Send + Sync` so one shared `Arc` fans out across every service thread, the same
/// as [`LogSink`](crate::log::LogSink). The read is **cheap and best-effort**: it
/// must never block or panic — it is called on every emitted log line.
pub trait LogClock: Send + Sync {
    /// The current system-local civil date-time, to the millisecond. Infallible:
    /// the adapter resolves any clock/zone failure to a best-effort value rather
    /// than panicking, so a log line is never faulted by reading the clock.
    fn now_local(&self) -> StampTime;
}

/// A default [`LogClock`] returning a fixed sentinel instant. It exists so the
/// engine-only run-name seams (the vendor triggers) can carry a naming clock field
/// without depending on the system clock adapter (`afkd-system`, which owns the real
/// [`SystemLogClock`]). Production always injects the real clock at the composition
/// root; this default is only the never-injected fallback, so its exact instant is
/// immaterial (a run name minted against it is still well-formed).
#[derive(Debug, Default, Clone, Copy)]
pub struct EpochLogClock;

impl LogClock for EpochLogClock {
    fn now_local(&self) -> StampTime {
        StampTime {
            year: 1970,
            month: 1,
            day: 1,
            hour: 0,
            minute: 0,
            second: 0,
            millis: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The canonical stamp renders byte-exactly at fixed width.
    #[test]
    fn formats_the_canonical_stamp() {
        let t = StampTime {
            year: 2026,
            month: 6,
            day: 26,
            hour: 17,
            minute: 42,
            second: 9,
            millis: 123,
        };
        assert_eq!(&t.format(), b"260626 17:42:09.123");
    }

    /// The millisecond field is padded to exactly three digits.
    #[test]
    fn millisecond_field_is_three_digits() {
        let base = StampTime {
            year: 2026,
            month: 1,
            day: 1,
            hour: 0,
            minute: 0,
            second: 0,
            millis: 0,
        };
        assert_eq!(&base.format()[15..], b".000");
        assert_eq!(&StampTime { millis: 7, ..base }.format()[15..], b".007");
        assert_eq!(&StampTime { millis: 70, ..base }.format()[15..], b".070");
        assert_eq!(
            &StampTime {
                millis: 700,
                ..base
            }
            .format()[15..],
            b".700"
        );
    }

    /// Every field keeps its leading zeros and the result is always 19 bytes.
    #[test]
    fn fixed_width_with_leading_zeros() {
        let t = StampTime {
            year: 2009,
            month: 3,
            day: 5,
            hour: 9,
            minute: 5,
            second: 3,
            millis: 4,
        };
        assert_eq!(&t.format(), b"090305 09:05:03.004");
        assert_eq!(t.format().len(), 19);
    }

    /// The run-name components render fixed-width with no colons or spaces (ADR-0050
    /// §5), distinct from the colon-bearing log stamp.
    #[test]
    fn run_name_components_are_filesystem_safe() {
        let t = StampTime {
            year: 2026,
            month: 7,
            day: 8,
            hour: 9,
            minute: 5,
            second: 3,
            millis: 42,
        };
        assert_eq!(t.date6(), "260708");
        assert_eq!(t.time6(), "090503");
        assert_eq!(t.millis3(), "042");
        // No colon or space anywhere — safe as a path component.
        for part in [t.date6(), t.time6(), t.millis3()] {
            assert!(!part.contains(':') && !part.contains(' '));
        }
    }
}
