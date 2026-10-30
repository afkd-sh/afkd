//! A memory size as a sandbox's `memory` and `swap` write it (§10.1): systemd's
//! `MemoryMax=` notation, a whole number with an optional `K`, `M`, `G` or `T`, counted
//! in 1024s, so `"8G"` is 8 GiB and bare digits are bytes.
//!
//! The language owns the grammar because the schema checks the value; the sandbox meet,
//! the cgroup writer and every surface that prints a ceiling reuse it.

/// The suffixes, each 1024 times the one before it.
const UNITS: [(char, u64); 4] = [
    ('K', 1 << 10),
    ('M', 1 << 20),
    ('G', 1 << 30),
    ('T', 1 << 40),
];

/// The bytes `text` names, or `None` when it is not `^[0-9]+[KMGT]?$` or overflows a
/// `u64`.
#[must_use]
pub fn parse_size(text: &str) -> Option<u64> {
    let last = text.chars().last()?;
    let (digits, scale) = match UNITS.iter().find(|(unit, _)| *unit == last) {
        Some((_, scale)) => (&text[..text.len() - 1], *scale),
        None => (text, 1),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok()?.checked_mul(scale)
}

/// `bytes` in the largest unit not above it: whole where it is a whole number of that
/// unit (`"64M"`, `"8G"`), else to one decimal (`"15.6G"`); bytes below `1K` as digits.
#[must_use]
pub fn format_size(bytes: u64) -> String {
    match UNITS.iter().rev().find(|(_, scale)| bytes >= *scale) {
        Some((unit, scale)) if bytes.is_multiple_of(*scale) => format!("{}{unit}", bytes / scale),
        Some((unit, scale)) => format!("{:.1}{unit}", bytes as f64 / *scale as f64),
        None => bytes.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_parse_in_1024s() {
        let cases: [(&str, Option<u64>); 16] = [
            ("8G", Some(8 << 30)),
            ("512M", Some(512 << 20)),
            ("1T", Some(1 << 40)),
            ("64K", Some(64 << 10)),
            ("300", Some(300)),
            ("0", Some(0)),
            ("007M", Some(7 << 20)),
            // Lowercase, spaces, fractions, signs and other units are not sizes.
            ("8g", None),
            ("8 G", None),
            ("8GB", None),
            ("1.5G", None),
            ("-1G", None),
            ("G", None),
            ("", None),
            ("８G", None),
            // Past a u64, in the digits or once scaled.
            ("16777216T", None),
        ];
        for (text, bytes) in cases {
            assert_eq!(parse_size(text), bytes, "{text:?}");
        }
        assert_eq!(parse_size("18446744073709551615"), Some(u64::MAX));
        assert_eq!(parse_size("18446744073709551616"), None);
    }

    #[test]
    fn sizes_format_to_their_largest_unit() {
        let cases: [(u64, &str); 10] = [
            (0, "0"),
            (300, "300"),
            (1024, "1K"),
            (64 << 20, "64M"),
            (8 << 30, "8G"),
            (3 << 40, "3T"),
            (1536, "1.5K"),
            // Half a 31.2 GiB machine, as the default ceiling reads it: a whole number
            // of K, as `/proc/meminfo` counts, but shown in G.
            (16_749_877_248, "15.6G"),
            (1536 << 20, "1.5G"),
            (u64::MAX, "16777216.0T"),
        ];
        for (bytes, text) in cases {
            assert_eq!(format_size(bytes), text, "{bytes}");
        }
        // A whole-unit size reads back as itself.
        for text in ["64M", "8G", "1T", "300", "1K"] {
            assert_eq!(format_size(parse_size(text).unwrap()), text);
        }
    }
}
