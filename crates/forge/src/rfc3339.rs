//! Dependency-free RFC-3339 / ISO-8601 decoding: the timestamp reader the plugin
//! trigger decodes a comment's `at` with.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Parse an RFC-3339 / ISO-8601 timestamp into a [`SystemTime`], dependency-free.
///
/// Handles the forms an upstream emits: `2026-06-27T12:34:56Z`, a numeric offset
/// `…+02:00`/`…-05:00`, and fractional seconds `…12:34:56.789Z`. Returns `None`
/// for anything it cannot read, so a malformed timestamp degrades to a default
/// rather than panicking. Only times at or after the Unix epoch are represented.
pub fn parse_rfc3339(s: &str) -> Option<SystemTime> {
    // Split date and time on the `T` (tolerate a space separator too).
    let (date, rest) = s.split_once('T').or_else(|| s.split_once(' '))?;
    let mut d = date.splitn(3, '-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: i64 = d.next()?.parse().ok()?;
    let day: i64 = d.next()?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }

    // The time runs up to the timezone designator (`Z`, `+`, or `-`). A bare time
    // with no designator is read as UTC.
    let (time, offset_secs) = split_offset(rest)?;
    let mut t = time.splitn(3, ':');
    let hour: i64 = t.next()?.parse().ok()?;
    let minute: i64 = t.next()?.parse().ok()?;
    let sec_field = t.next().unwrap_or("0");
    // Drop any fractional part — second granularity is all the watermark needs.
    let second: i64 = sec_field.split('.').next()?.parse().ok()?;
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }

    let days = days_from_civil(year, month, day);
    let total = days * 86_400 + hour * 3_600 + minute * 60 + second - offset_secs;
    if total < 0 {
        return None;
    }
    Some(UNIX_EPOCH + Duration::from_secs(total as u64))
}

/// Split a time string from its trailing timezone designator, returning the bare
/// `HH:MM:SS[.fff]` and the offset in seconds (positive east of UTC). A `Z` or an
/// absent designator is zero offset.
fn split_offset(time_and_tz: &str) -> Option<(&str, i64)> {
    if let Some(stripped) = time_and_tz
        .strip_suffix('Z')
        .or_else(|| time_and_tz.strip_suffix('z'))
    {
        return Some((stripped, 0));
    }
    // Scan from the seconds onward for a `+`/`-` introducing the offset (the
    // date's hyphens are already consumed, so any `-` here is the tz sign).
    for (i, c) in time_and_tz.char_indices() {
        if (c == '+' || c == '-') && i > 0 {
            let (time, tz) = time_and_tz.split_at(i);
            let sign = if c == '+' { 1 } else { -1 };
            let body = &tz[1..];
            let (h, m) = body.split_once(':').unwrap_or((body, "0"));
            let h: i64 = h.parse().ok()?;
            let m: i64 = m.parse().ok()?;
            return Some((time, sign * (h * 3_600 + m * 60)));
        }
    }
    Some((time_and_tz, 0))
}

/// Days since 1970-01-01 for a civil `(year, month, day)` (Howard Hinnant's
/// `days_from_civil`, exact for the proleptic Gregorian calendar).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    //! The decoder's forms, offsets and malformed inputs.

    use super::*;

    #[test]
    fn parse_rfc3339_per_stamp() {
        // 2021-01-01T00:00:00Z = 1609459200: every accepted row names that instant.
        let z = Some(UNIX_EPOCH + Duration::from_secs(1_609_459_200));
        let cases = [
            ("2021-01-01T00:00:00Z", z),
            // 02:00+02:00 == 00:00Z.
            ("2021-01-01T02:00:00+02:00", z),
            ("2020-12-31T19:00:00-05:00", z),
            // Fractional seconds are accepted and truncated to the second.
            ("2021-01-01T00:00:00.123456Z", z),
            // No designator reads as UTC.
            ("2021-01-01T00:00:00", z),
            ("not a date", None),
            ("2021-13-01T00:00:00Z", None),
            ("2021-01-01T24:00:00Z", None),
            ("2021-01-01T00:60:00Z", None),
            // Only times at or after the epoch are represented, offset applied.
            ("1969-12-31T23:00:00Z", None),
            ("1970-01-01T00:00:00+01:00", None),
        ];
        for (stamp, expected) in cases {
            assert_eq!(parse_rfc3339(stamp), expected, "{stamp}");
        }
    }
}
