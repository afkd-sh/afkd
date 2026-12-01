//! The cores of the std functions that compute from their arguments alone (reference §14), shared
//! by a call at load ([`crate::consts::call_at_load`]) and the engine's run, so the two give one
//! answer. The csv codec is [`crate::csv`]'s, the json writing is [`crate::json`]'s and the
//! `re` calls are [`crate::re`]'s.

use std::ops::Range;

pub mod glob;
pub mod hash;
pub mod math;
pub mod num;
pub mod path;
pub mod str;

/// The longest text a std call reads: `json.decode` (§14.10), a csv decoder (§14.16) and an
/// http response body (§14.17): 16 MiB.
pub const MAX_TEXT: usize = 16 * 1024 * 1024;

/// The items `slice` takes of a list or string of `len` items (§14.1): from `from` up to
/// `to`, or to the end when `to` is `None`. Each is clamped into `0..=len`, so a negative
/// index counts as 0 and one past the end as the end; a `to` at or below `from` takes
/// nothing.
#[must_use]
pub fn clamp_range(len: usize, from: i64, to: Option<i64>) -> Range<usize> {
    let clamp = |at: i64| usize::try_from(at.max(0)).map_or(len, |at| at.min(len));
    let start = clamp(from);
    start..to.map_or(len, clamp).max(start)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_range_keeps_every_index_inside_the_items() {
        assert_eq!(clamp_range(5, 1, Some(3)), 1..3);
        assert_eq!(clamp_range(5, 2, None), 2..5);
        assert_eq!(clamp_range(5, 3, Some(99)), 3..5);
        assert_eq!(clamp_range(5, 7, None), 5..5);
        assert_eq!(clamp_range(5, 7, Some(9)), 5..5);
        assert_eq!(clamp_range(5, 4, Some(2)), 4..4);
        assert_eq!(clamp_range(5, -3, Some(2)), 0..2);
        assert_eq!(clamp_range(5, 0, Some(-1)), 0..0);
        assert_eq!(clamp_range(5, i64::MIN, Some(i64::MAX)), 0..5);
        assert_eq!(clamp_range(0, 0, None), 0..0);
        assert_eq!(clamp_range(0, 2, Some(4)), 0..0);
    }
}
