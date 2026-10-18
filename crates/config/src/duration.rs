//! A duration *value* that may be a fixed duration or a `<dur>..<dur>` range
//! sampled per read (ADR — jittered intervals).
//!
//! A plain `3m` is a [`DurationSpec::Fixed`]; `2m..3m` is a
//! [`DurationSpec::Range`] whose [`DurationSpec::sample`] draws a fresh
//! `Duration` in `[lo, hi]` each time it is read, so repeating timers stop
//! running in lockstep. Both ends use the plain duration grammar
//! ([`parse_duration`]).
//!
//! This module is **pure**: parsing is total, `sample` is a deterministic
//! `u64 → Duration` map, and bounds checking is a predicate — the randomness
//! source lives in the consuming crate (`afkd-engine`), never here, so
//! `validate` stays deterministic.

use std::time::Duration;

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
/// Parse a duration like `1s`, `10m`, `1h`.
pub(crate) fn parse_duration(s: &str) -> Option<Duration> {
    let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit())?);
    let n: u64 = num.parse().ok()?;
    // `ms` is the only sub-second unit (the `fswatch` debounce, ADR-0016 §3 `500ms`);
    // `s`/`m`/`h` stay whole-second. Checked before `m` so `ms` is not read as `m`.
    // `checked_mul` keeps an absurd-but-parseable count (e.g. `10000000000000000h`) from
    // overflowing the second total — an un-representable duration reads as invalid
    // (`None`), never a debug panic or a silently-wrapped tiny duration in release.
    Some(match unit {
        "ms" => Duration::from_millis(n),
        "s" => Duration::from_secs(n),
        "m" => Duration::from_secs(n.checked_mul(60)?),
        "h" => Duration::from_secs(n.checked_mul(3600)?),
        _ => return None,
    })
}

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
    use proptest::prelude::*;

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

    /// The `ms` (millisecond) suffix the `fswatch` debounce needs (ADR-0016 §3
    /// `500ms`) parses to a sub-second [`Duration`]; the whole-second `s`/`m`/`h`
    /// units are unaffected (no existing config uses `ms`), and a bare `m` still
    /// reads as minutes (the `ms` arm is checked first so it is not swallowed).
    #[test]
    fn ms_suffix_parses_to_milliseconds() {
        assert_eq!(parse_duration("500ms"), Some(Duration::from_millis(500)));
        assert_eq!(parse_duration("0ms"), Some(Duration::from_millis(0)));
        assert_eq!(parse_duration("1500ms"), Some(Duration::from_millis(1500)));
        // The whole-second units stay whole-second, and a bare `m` is still minutes.
        assert_eq!(parse_duration("1s"), Some(Duration::from_secs(1)));
        assert_eq!(parse_duration("2m"), Some(Duration::from_secs(120)));
        assert_eq!(parse_duration("1h"), Some(Duration::from_secs(3600)));
        // A malformed sub-second unit (not `ms`) is still rejected.
        assert_eq!(parse_duration("5mss"), None);
        assert_eq!(parse_duration("5us"), None);
    }

    #[test]
    fn out_of_range_duration_is_rejected_not_overflowed() {
        // A value that parses as a `u64` but whose `× 60` / `× 3600` would overflow must
        // read as an invalid (out-of-range) duration — `None` — rather than panicking
        // (debug) or silently wrapping to a tiny duration (release). `1e16 h × 3600`
        // exceeds `u64::MAX`, as does `4e17 m × 60`.
        assert_eq!(parse_duration("10000000000000000h"), None);
        assert_eq!(parse_duration("400000000000000000m"), None);
        // A representable large duration still parses (no false rejection).
        assert_eq!(
            parse_duration("1000000h"),
            Some(Duration::from_secs(3_600_000_000))
        );
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: crate::DEFAULT_PROPTEST_CASES, max_shrink_iters: 2000, ..ProptestConfig::default() })]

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
