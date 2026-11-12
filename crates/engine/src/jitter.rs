//! The runtime entropy source for jittered [`DurationSpec`] ranges, drawn here so `afkd-lang`
//! stays RNG-free. A process-global splitmix64 stream seeded from the wall clock: it only
//! needs to de-correlate concurrent timers, such as a service's `instances`, so they stop
//! running in lockstep. It is guessable, so `std:rnd` draws from the secure source behind
//! [`crate::random::Random`] instead.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use afkd_lang::DurationSpec;

/// The splitmix64 gamma, the golden-ratio odd constant.
const GAMMA: u64 = 0x9E37_79B9_7F4A_7C15;

/// The process-global generator state, seeded once from the wall clock on first use.
static STATE: OnceLock<AtomicU64> = OnceLock::new();

/// Draws a concrete [`Duration`] for one read of `spec`: a [`DurationSpec::Fixed`]
/// returns itself; a range draws a fresh uniform value in `[lo, hi]`.
#[must_use]
pub fn sample(spec: &DurationSpec) -> Duration {
    spec.sample(next_entropy())
}

/// Steps the shared stream and returns the next splitmix64 output. Concurrent callers
/// each claim a distinct state via the atomic `fetch_add`, so their outputs differ.
fn next_entropy() -> u64 {
    let state = STATE.get_or_init(|| {
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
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
