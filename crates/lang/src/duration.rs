//! A duration value that may be fixed or a `<dur>~<dur>` range sampled per read, so
//! repeating timers stop running in lockstep. Pure: the randomness lives in the engine,
//! so `validate` stays deterministic.

use std::time::Duration;

use crate::lexer::duration_ms;

/// A duration operand: either a fixed [`Duration`] or a `[lo, hi]` range sampled
/// per read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DurationSpec {
    /// A plain `3m`: [`Self::sample`] always returns this duration.
    Fixed(Duration),
    /// A `2m~3m` range: [`Self::sample`] draws uniformly in `[lo, hi]` inclusive.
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
    /// Draws a concrete duration for one read. A [`Self::Fixed`] returns itself; a
    /// [`Self::Range`] maps `entropy` uniformly onto `[lo, hi]` inclusive. The
    /// `as_millis() as u64` truncation is safe because [`parse_duration`] reads a
    /// duration literal, which is at most `i64::MAX` milliseconds.
    #[must_use]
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

    /// Whether the bounds are valid: a range needs `lo < hi`. Checked here rather than at
    /// parse, so a bad range still parses and the reader can name its key and line.
    pub(crate) fn bounds_ok(&self) -> bool {
        match self {
            Self::Fixed(_) => true,
            Self::Range { lo, hi } => lo < hi,
        }
    }
}

/// Parses one duration, `30m` or `500ms`, as the language's own lexer reads a duration
/// literal ([`duration_ms`]): the text the lowering writes a duration value as. Anything
/// that is not exactly one literal, or one too large for `i64` milliseconds, is `None`.
pub(crate) fn parse_duration(s: &str) -> Option<Duration> {
    duration_ms(s)
        .and_then(|ms| u64::try_from(ms).ok())
        .map(Duration::from_millis)
}

/// Parses a duration value: a glued `<dur>~<dur>` range, else a plain `<dur>`. Lenient on
/// ordering, which [`DurationSpec::bounds_ok`] judges.
pub(crate) fn parse_duration_spec(s: &str) -> Option<DurationSpec> {
    match s.split_once('~') {
        Some((lo, hi)) => Some(DurationSpec::Range {
            lo: parse_duration(lo)?,
            hi: parse_duration(hi)?,
        }),
        None => Some(DurationSpec::Fixed(parse_duration(s)?)),
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::Value;

    #[test]
    fn parse_duration_spec_reads_a_fixed_duration_or_a_glued_range() {
        let range = |lo, hi| {
            Some(DurationSpec::Range {
                lo: Duration::from_secs(lo),
                hi: Duration::from_secs(hi),
            })
        };
        let rows = [
            ("3m", Some(DurationSpec::Fixed(Duration::from_secs(180)))),
            ("2m~3m", range(120, 180)),
            // Ordering is a `bounds_ok` concern, not a parse concern.
            ("3m~2m", range(180, 120)),
            ("2m~3x", None),
            ("xx~3m", None),
            ("2m~~3m", None),
            ("2m~3m~4m", None),
            ("2m..3m", None),
            ("5mss", None),
        ];
        for (text, expected) in rows {
            assert_eq!(parse_duration_spec(text), expected, "{text:?}");
        }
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

    /// The lowering writes a duration value as `Value::Duration(ms).to_string()` and a
    /// settings reader reads it back with [`parse_duration`]: both ends of that trip
    /// agree on every value, sub-second, wide and at the `i64` edge.
    #[test]
    fn a_lowered_duration_reads_back_as_itself() {
        for ms in [
            0,
            1,
            999,
            1_500,
            90 * 60_000,
            36 * 3_600_000,
            7 * 86_400_000 + 1,
            i64::MAX,
        ] {
            let text = Value::Duration(ms).to_string();
            assert_eq!(
                parse_duration(&text),
                Some(Duration::from_millis(ms.unsigned_abs())),
                "{ms}ms written as `{text}`"
            );
        }
    }

    /// The reader is the language's literal grammar, so every literal a config may
    /// write reads, and nothing past one literal does. `ms` is checked before a bare
    /// `m`, so `500ms` is not read as minutes; a value whose `× 60` or `× 3600` would
    /// overflow is `None` rather than a panic or a wrapped duration, while a large
    /// representable one still reads.
    #[test]
    fn the_literal_grammar_is_the_language_s() {
        let rows = [
            ("1h30m", Some(Duration::from_mins(90))),
            ("1d", Some(Duration::from_hours(24))),
            ("1_000ms", Some(Duration::from_secs(1))),
            ("500ms", Some(Duration::from_millis(500))),
            ("0ms", Some(Duration::from_millis(0))),
            ("1500ms", Some(Duration::from_millis(1500))),
            ("1000000h", Some(Duration::from_hours(1_000_000))),
            ("", None),
            ("5", None),
            ("m", None),
            ("-5m", None),
            ("30m1h", None),
            ("1h 30m", None),
            ("5m5m", None),
            ("1m~3m", None),
            ("日本", None),
            ("5ｍ", None),
            ("5us", None),
            ("5mss", None),
            ("10000000000000000h", None),
            ("400000000000000000m", None),
        ];
        for (text, expected) in rows {
            assert_eq!(parse_duration(text), expected, "{text:?}");
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: crate::DEFAULT_PROPTEST_CASES, max_shrink_iters: 2000, ..ProptestConfig::default() })]

        /// The trip of [`a_lowered_duration_reads_back_as_itself`] over arbitrary values.
        #[test]
        fn every_lowered_duration_reads_back(ms in 0..=i64::MAX / 2) {
            let text = Value::Duration(ms).to_string();
            prop_assert_eq!(parse_duration(&text), Some(Duration::from_millis(ms.unsigned_abs())));
        }

        /// A well-formed `N{unit}` duration parses to the expected number of seconds.
        /// `n` is bounded so `n * 3600` cannot overflow.
        #[test]
        fn wellformed_duration_roundtrips(
            n in 0u64..1_000_000,
            unit in prop_oneof![Just('s'), Just('m'), Just('h')]
        ) {
            let text = format!("{n}{unit}");
            let expected = match unit {
                's' => n,
                'm' => n * 60,
                'h' => n * 3600,
                _ => unreachable!(),
            };
            prop_assert_eq!(parse_duration(&text), Some(Duration::from_secs(expected)));
        }

        /// Duration parsing never panics on small arbitrary input (length ≤ 8 keeps
        /// any numeric portion far below an overflowing multiply).
        #[test]
        fn duration_parse_never_panics(
            text in prop::string::string_regex("[0-9smhx]{0,8}").expect("valid regex")
        ) {
            let _ = parse_duration(&text);
        }
    }
}
