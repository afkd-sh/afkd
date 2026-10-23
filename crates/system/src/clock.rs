//! The real [`Clock`] adapter: an interruptible wait built on the engine's
//! [`StopToken`].
//!
//! The stop token already provides a `Condvar`-backed interruptible wait, so the
//! real clock is a thin delegation — flipping a service's token wakes its
//! pending interval wait at once during a graceful shutdown.

use std::time::{Duration, Instant};

use afkd_engine::clock::{Clock, WaitOutcome};
use afkd_engine::sync::StopToken;

/// A [`Clock`] reading the real monotonic clock and waiting on the stop token.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn wait(&self, dur: Duration, stop: &StopToken) -> WaitOutcome {
        stop.wait_timeout(dur)
    }
}
