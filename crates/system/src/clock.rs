//! The real [`Clock`] adapter: a thin delegation to the [`StopToken`]'s interruptible
//! wait.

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
