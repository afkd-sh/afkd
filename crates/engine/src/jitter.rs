//! The runtime entropy source for [`DurationSpec`] ranges (jittered intervals).
//!
//! A [`DurationSpec::sample`] is a pure `u64 → Duration` map; this module owns the
//! one place a concrete `u64` is drawn, so `afkd-config` and `validate` stay free
//! of any RNG. Every consumer that turns a range into a wait — the built-in
//! interval trigger and the vendor poll loops — routes through [`sample`], so
//! repeating timers de-correlate: three `instances` of a service are threads in
//! one process drawing from one shared stepped stream, so each gets a distinct
//! draw and they stop firing in lockstep.
//!
//! The generator is a non-cryptographic splitmix64 stepped by a process-global
//! [`AtomicU64`], seeded once from the wall clock. It only needs to decorrelate
//! concurrent timers; the small modulo bias in [`DurationSpec::sample`] is
//! irrelevant at that job.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use afkd_config::DurationSpec;

/// The splitmix64 gamma (the golden-ratio odd constant): every `fetch_add` steps
/// the shared state by a full period, so successive draws don't collide.
const GAMMA: u64 = 0x9E37_79B9_7F4A_7C15;

/// The process-global generator state, seeded once from the wall clock on first use.
static STATE: OnceLock<AtomicU64> = OnceLock::new();

/// Draw a concrete [`Duration`] for one read of `spec`: a [`DurationSpec::Fixed`]
/// returns itself; a range draws a fresh uniform value in `[lo, hi]`.
pub fn sample(spec: &DurationSpec) -> Duration {
    spec.sample(next_entropy())
}

/// Step the shared stream and return the next splitmix64 output. Concurrent callers
/// each claim a distinct state via the atomic `fetch_add`, so their outputs differ.
fn next_entropy() -> u64 {
    let state = STATE.get_or_init(|| {
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        AtomicU64::new(seed)
    });
    let z = state
        .fetch_add(GAMMA, Ordering::Relaxed)
        .wrapping_add(GAMMA);
    mix(z)
}

/// The splitmix64 finalizer: avalanche a stepped state word into a well-distributed
/// output.
fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fixed_spec_samples_itself() {
        let spec = DurationSpec::Fixed(Duration::from_secs(180));
        assert_eq!(sample(&spec), Duration::from_secs(180));
    }

    #[test]
    fn a_range_sample_stays_in_bounds_and_varies() {
        let lo = Duration::from_secs(120);
        let hi = Duration::from_secs(180);
        let spec = DurationSpec::Range { lo, hi };
        let draws: Vec<Duration> = (0..64).map(|_| sample(&spec)).collect();
        for d in &draws {
            assert!((lo..=hi).contains(d), "out of bounds: {d:?}");
        }
        // Over 64 draws from a 60 001-value range, all-equal is effectively
        // impossible; assert the stream actually decorrelates.
        let distinct = draws.iter().collect::<std::collections::HashSet<_>>().len();
        assert!(distinct > 1, "stream did not vary: {draws:?}");
    }
}
