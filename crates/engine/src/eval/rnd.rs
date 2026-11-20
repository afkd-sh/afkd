//! `std:rnd`'s draws (reference §14.20), each over the random words or bytes its caller reads
//! off the [`Random`](crate::random::Random) seam, so no draw is ever seeded. None hands back
//! an error: each failure is a fault, returned here as its reason, which the caller prefixes
//! with the function's name.

use std::fmt::Write as _;

use afkd_lang::stdcore::math::finite;
use afkd_lang::Float;

/// The bytes of a version 4 UUID.
pub(super) const UUID_BYTES: usize = 16;

/// A whole number from `from` up to but not including `to`, each one as likely: words of
/// `next` that would favour the low numbers are drawn again, as OpenBSD's
/// `arc4random_uniform` does.
///
/// # Errors
///
/// A `to` at or below `from`, whose range holds no number, or the reason `next` failed.
pub(super) fn int(
    from: i64,
    to: i64,
    mut next: impl FnMut() -> Result<u64, String>,
) -> Result<i64, String> {
    if to <= from {
        return Err(format!("to {to} is not above from {from}"));
    }
    let span = to.abs_diff(from);
    // 2^64 mod span: the words below it would make the low numbers likelier.
    let floor = span.wrapping_neg() % span;
    loop {
        let word = next()?;
        if word >= floor {
            return Ok(from.wrapping_add_unsigned(word % span));
        }
    }
}

/// A number from `0.0` up to but not including `1.0`: the top 53 bits of `word`, the
/// precision of a double, as a multiple of 2^-53.
///
/// # Errors
///
/// None in practice: every multiple of 2^-53 below 1 is a finite float.
pub(super) fn float(word: u64) -> Result<Float, String> {
    finite((word >> 11) as f64 / (1u64 << 53) as f64)
}

/// The version 4 UUID of `bytes` (RFC 9562 §5.4), lowercase and hyphenated: its version
/// nibble set to `4` and its variant bits to `10`, the other 122 bits as drawn.
pub(super) fn uuid_v4(mut bytes: [u8; UUID_BYTES]) -> String {
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut text = String::with_capacity(36);
    for (i, byte) in bytes.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            text.push('-');
        }
        let _ = write!(text, "{byte:02x}");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A source that gives `words` in order, then fails.
    fn words(words: &[u64]) -> impl FnMut() -> Result<u64, String> + '_ {
        let mut left = words.iter();
        move || {
            left.next()
                .copied()
                .ok_or_else(|| "no more words".to_owned())
        }
    }

    #[test]
    fn int_maps_a_word_into_its_half_open_range() {
        // A span of 7 rejects the words below 2^64 mod 7, which is 2.
        assert_eq!(int(-3, 4, words(&[2])), Ok(-1));
        assert_eq!(int(-3, 4, words(&[6])), Ok(3));
        assert_eq!(int(-3, 4, words(&[7])), Ok(-3));
        assert_eq!(int(10, 13, words(&[u64::MAX])), Ok(10));
        assert_eq!(int(10, 13, words(&[u64::MAX - 1])), Ok(12));
        assert_eq!(int(7, 8, words(&[u64::MAX])), Ok(7));
    }

    #[test]
    fn int_draws_again_below_its_floor_so_no_number_is_likelier() {
        // 2^64 mod 3 is 1, so the word 0 would make `from` likelier and is drawn again.
        assert_eq!(int(0, 3, words(&[0, 5])), Ok(2));
        assert_eq!(int(0, 3, words(&[0])), Err("no more words".to_owned()));
        // A span that divides 2^64 rejects nothing.
        assert_eq!(int(0, 4, words(&[0])), Ok(0));
    }

    #[test]
    fn int_spans_the_whole_int_range() {
        assert_eq!(int(i64::MIN, i64::MAX, words(&[1])), Ok(i64::MIN + 1));
        assert_eq!(
            int(i64::MIN, i64::MAX, words(&[u64::MAX - 1])),
            Ok(i64::MAX - 1)
        );
        assert_eq!(
            int(i64::MAX - 1, i64::MAX, words(&[u64::MAX])),
            Ok(i64::MAX - 1)
        );
    }

    #[test]
    fn int_of_an_empty_range_fails_without_drawing() {
        assert_eq!(
            int(5, 5, words(&[])),
            Err("to 5 is not above from 5".to_owned())
        );
        assert_eq!(
            int(2, -1, words(&[])),
            Err("to -1 is not above from 2".to_owned())
        );
    }

    #[test]
    fn float_stays_below_one() {
        assert_eq!(float(0).map(Float::get), Ok(0.0));
        assert_eq!(float(u64::MAX).map(Float::get), Ok(1.0 - 2f64.powi(-53)));
        assert_eq!(float(1 << 63).map(Float::get), Ok(0.5));
        // The 11 bits a double cannot hold are dropped, not rounded up to 1.0.
        assert_eq!(float((1 << 11) - 1).map(Float::get), Ok(0.0));
    }

    #[test]
    fn uuid_v4_sets_its_version_and_variant_and_keeps_the_rest() {
        assert_eq!(
            uuid_v4([0; UUID_BYTES]),
            "00000000-0000-4000-8000-000000000000"
        );
        assert_eq!(
            uuid_v4([0xff; UUID_BYTES]),
            "ffffffff-ffff-4fff-bfff-ffffffffffff"
        );
        assert_eq!(
            uuid_v4([
                0x9b, 0x2c, 0x4f, 0x1e, 0x3a, 0x7d, 0xac, 0x58, 0x4e, 0x21, 0x6f, 0x0d, 0x4b, 0x7a,
                0x1c, 0x93
            ]),
            "9b2c4f1e-3a7d-4c58-8e21-6f0d4b7a1c93"
        );
    }
}
