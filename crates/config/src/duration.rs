//! A duration *value* that may be a fixed duration or a `<dur>..<dur>` range
//! sampled per read (ADR — jittered intervals).
//!
//! A plain `3m` is a [`DurationSpec::Fixed`]; `2m..3m` is a
//! [`DurationSpec::Range`] whose [`DurationSpec::sample`] draws a fresh
//! `Duration` in `[lo, hi]` each time it is read, so repeating timers stop
//! running in lockstep. Both ends use the existing duration grammar
//! ([`crate::cursor::parse_duration`]).
//!
//! This module is **pure**: parsing is total, `sample` is a deterministic
//! `u64 → Duration` map, and bounds checking is a predicate — the randomness
//! source lives in the consuming crate (`afkd-engine`), never here, so
//! `validate` stays deterministic.

use std::time::Duration;

use crate::cursor::parse_duration;

/// A duration operand: either a fixed [`Duration`] or a `[lo, hi]` range sampled
/// per read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DurationSpec {
    /// A plain `3m`: [`Self::sample`] always returns this duration.
    Fixed(Duration),
    /// A `2m..3m` range: [`Self::sample`] draws uniformly in `[lo, hi]` inclusive.
    Range {
        /// The low bound (`2m`), the smallest value [`Self::sample`] can return.
        lo: Duration,
        /// The high bound (`3m`), the largest value [`Self::sample`] can return.
        hi: Duration,
    },
}

/// A zero fixed duration, mirroring `Duration::default()` so a struct holding a
/// [`DurationSpec`] can still derive `Default` (the field is always overwritten by
/// the reader before use).
impl Default for DurationSpec {
    fn default() -> Self {
        Self::Fixed(Duration::ZERO)
    }
}

impl DurationSpec {
    /// Draw a concrete duration for one read. A [`Self::Fixed`] returns itself; a
    /// [`Self::Range`] maps `entropy` uniformly onto `[lo, hi]` inclusive. The
    /// `as_millis() as u64` truncation is safe because [`parse_duration`]'s
    /// `checked_mul` keeps every parseable duration well within `u64` millis.
    pub fn sample(&self, entropy: u64) -> Duration {
        match self {
            Self::Fixed(d) => *d,
            Self::Range { lo, hi } => {
                let lo_ms = lo.as_millis() as u64;
                let hi_ms = hi.as_millis() as u64;
                // Inclusive both ends: `span + 1` distinct values. Modulo bias is
                // negligible for timer jitter (documented in `engine::jitter`).
                let span = hi_ms.saturating_sub(lo_ms);
                Duration::from_millis(lo_ms + entropy % (span + 1))
            }
        }
    }

    /// Whether the bounds are valid: a [`Self::Fixed`] always is; a [`Self::Range`]
    /// requires `lo < hi` (an equal or inverted range is a config error). Ordering
    /// is checked here, not in [`parse_duration_spec`], so a bad range still parses
    /// as a `Range` and the reader can name the key/line.
    pub(crate) fn bounds_ok(&self) -> bool {
        match self {
            Self::Fixed(_) => true,
            Self::Range { lo, hi } => lo < hi,
        }
    }
}

/// Parse a duration value: a glued `<dur>..<dur>` range, else a plain `<dur>`.
///
/// Both ends of a range are parsed by [`parse_duration`]; either side unparseable
/// (including a stray third `.` as in `2m...3m`) yields `None`, exactly as a plain
/// duration typo does. Parsing is **lenient on ordering** — `3m..2m` parses to a
/// `Range` and is rejected later by [`DurationSpec::bounds_ok`], so the reader can
/// attach the key/line to the diagnostic.
pub(crate) fn parse_duration_spec(s: &str) -> Option<DurationSpec> {
    match s.split_once("..") {
        Some((lo, hi)) => Some(DurationSpec::Range {
            lo: parse_duration(lo)?,
            hi: parse_duration(hi)?,
        }),
        None => Some(DurationSpec::Fixed(parse_duration(s)?)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_plain_duration_as_fixed() {
        assert_eq!(
            parse_duration_spec("3m"),
            Some(DurationSpec::Fixed(Duration::from_secs(180)))
        );
    }

    #[test]
    fn parses_a_range() {
        assert_eq!(
            parse_duration_spec("2m..3m"),
            Some(DurationSpec::Range {
                lo: Duration::from_secs(120),
                hi: Duration::from_secs(180),
            })
        );
    }

    #[test]
    fn an_inverted_range_still_parses() {
        // Ordering is a `bounds_ok` concern, not a parse concern.
        assert_eq!(
            parse_duration_spec("3m..2m"),
            Some(DurationSpec::Range {
                lo: Duration::from_secs(180),
                hi: Duration::from_secs(120),
            })
        );
    }

    #[test]
    fn a_bad_end_is_none() {
        assert_eq!(parse_duration_spec("2m..3x"), None);
        assert_eq!(parse_duration_spec("xx..3m"), None);
    }

    #[test]
    fn a_third_dot_is_none() {
        assert_eq!(parse_duration_spec("2m...3m"), None);
    }

    #[test]
    fn a_plain_typo_is_none() {
        assert_eq!(parse_duration_spec("5mss"), None);
    }

    #[test]
    fn fixed_samples_itself() {
        let spec = DurationSpec::Fixed(Duration::from_secs(180));
        assert_eq!(spec.sample(0), Duration::from_secs(180));
        assert_eq!(spec.sample(u64::MAX), Duration::from_secs(180));
    }

    #[test]
    fn range_sample_hits_both_ends() {
        let spec = DurationSpec::Range {
            lo: Duration::from_secs(120),
            hi: Duration::from_secs(180),
        };
        // entropy 0 ⇒ lo; entropy == span ⇒ hi (inclusive).
        assert_eq!(spec.sample(0), Duration::from_secs(120));
        assert_eq!(spec.sample(60_000), Duration::from_secs(180));
    }

    #[test]
    fn range_sample_stays_in_bounds() {
        let lo = Duration::from_secs(120);
        let hi = Duration::from_secs(180);
        let spec = DurationSpec::Range { lo, hi };
        for entropy in [1, 42, 59_999, u64::MAX, u64::MAX / 2] {
            let got = spec.sample(entropy);
            assert!((lo..=hi).contains(&got), "sample({entropy}) = {got:?}");
        }
    }

    #[test]
    fn bounds_ok_predicate() {
        assert!(DurationSpec::Fixed(Duration::from_secs(1)).bounds_ok());
        assert!(DurationSpec::Range {
            lo: Duration::from_secs(120),
            hi: Duration::from_secs(180),
        }
        .bounds_ok());
        // lo == hi and lo > hi both fail.
        assert!(!DurationSpec::Range {
            lo: Duration::from_secs(120),
            hi: Duration::from_secs(120),
        }
        .bounds_ok());
        assert!(!DurationSpec::Range {
            lo: Duration::from_secs(180),
            hi: Duration::from_secs(120),
        }
        .bounds_ok());
    }
}
