//! The log-clock seam: system-local civil time to the millisecond for stamping log lines.
//! It is separate from the [`WallClock`](crate::wallclock::WallClock), which answers per
//! zone at second precision for the schedules, because stamping is a per-line hot path
//! that wants no zone argument and no per-line zone resolution.

/// A broken-down local civil date-time to the millisecond, which
/// [`StampTime::format`] renders into a stamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StampTime {
    /// Calendar year; the stamp renders the last two digits.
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
    /// Millisecond of second, `0..=999`, truncated.
    pub millis: u16,
}

impl StampTime {
    /// Renders exactly `yymmdd hh:mm:ss.sss` into a fixed 19-byte buffer. No in-range value
    /// can widen a field, so the stamp is a stable 19-column prefix that keeps the `[name]`
    /// alignment, and it allocates nothing.
    #[must_use]
    pub fn format(&self) -> [u8; 19] {
        let mut out = [b'0'; 19];
        // The byte layout:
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
        let m = self.millis % 1000;
        out[16] = b'0' + (m / 100) as u8;
        out[17] = b'0' + (m / 10 % 10) as u8;
        out[18] = b'0' + (m % 10) as u8;
        out
    }

    /// The best-effort milliseconds from `earlier` to this stamp, saturating at `0`. A civil
    /// difference, so a DST change could skew it by an hour; only trace durations read it.
    #[must_use]
    pub fn millis_since(self, earlier: Self) -> u64 {
        (self.civil_ms() - earlier.civil_ms()).max(0) as u64
    }

    /// This stamp as milliseconds since an arbitrary fixed epoch; only differences mean
    /// anything.
    fn civil_ms(self) -> i64 {
        let days = crate::schedule::days_from_civil(self.year, self.month, self.day);
        (((days * 24 + i64::from(self.hour)) * 60 + i64::from(self.minute)) * 60
            + i64::from(self.second))
            * 1000
            + i64::from(self.millis)
    }
}

/// Writes a two-digit zero-padded decimal of `v % 100` into `out[at..at + 2]`.
fn write2(out: &mut [u8; 19], at: usize, v: u8) {
    let v = v % 100;
    out[at] = b'0' + v / 10;
    out[at + 1] = b'0' + v % 10;
}

/// A fakeable local-civil clock at millisecond precision, read once per emitted line. It
/// must never block or panic.
pub trait LogClock: Send + Sync {
    /// The current system-local civil date-time, to the millisecond. Infallible: the adapter
    /// resolves any clock failure to a best-effort value.
    fn now_local(&self) -> StampTime;
}

/// A [`LogClock`] returning a fixed sentinel instant, so the engine-only run-id seams can
/// carry a clock without depending on `afkd-system`. Production always injects the real
/// clock, so the instant is immaterial.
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

    /// The stamp is always 19 bytes, every field keeping its leading zeros
    /// and the millisecond field padded to exactly three digits.
    #[test]
    fn formats_the_fixed_width_stamp() {
        let t = |year, month, day, hour, minute, second, millis| StampTime {
            year,
            month,
            day,
            hour,
            minute,
            second,
            millis,
        };
        let rows = [
            (t(2026, 6, 26, 17, 42, 9, 123), b"260626 17:42:09.123"),
            (t(2009, 3, 5, 9, 5, 3, 4), b"090305 09:05:03.004"),
            (t(2026, 1, 1, 0, 0, 0, 0), b"260101 00:00:00.000"),
            (t(2026, 1, 1, 0, 0, 0, 70), b"260101 00:00:00.070"),
            (t(2026, 1, 1, 0, 0, 0, 700), b"260101 00:00:00.700"),
        ];
        for (time, expected) in rows {
            assert_eq!(
                &time.format(),
                expected,
                "{}",
                String::from_utf8_lossy(expected)
            );
        }
    }
}
